//! The services a run syncs to, cleans up or backs up: the configured destinations, which
//! of them a run takes, and their clients, behind the `BookmarkStore` and `BackupSource`
//! ports.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use log::{debug, info};
use url::Url;

use crate::backup::{BackupDump, BackupSource};
use crate::bookmark::{
    AddError, AddOutcome, Bookmark, BookmarkStore, TooLongToSend, UpdateOutcome,
};
use crate::config::{Config, PinboardAccount, PinboardDefaults};
use crate::pinboard::{PinboardClient, RATE_LIMIT};
use crate::secrets::{SecretSetting, SecretSpec};
use crate::settings::DestinationTiers;
use crate::source::SourceError;

/// `--pinboard-token`, as the command being run has it.
#[derive(Clone, Copy)]
pub enum TokenFlag<'a> {
    /// The command takes the flag, whose value this is when it was given.
    Taken(Option<&'a str>),
    /// It doesn't, so a missing token's error leaves the flag out.
    NotTaken,
}

/// A destination a run can write to: a `[[pinboard]]` entry, or the implicit one whose
/// token a flag gives when the config has no entry.
#[derive(Clone, Copy)]
pub struct Destination<'a> {
    entry: Option<&'a PinboardAccount>,
    defaults: &'a PinboardDefaults,
}

impl<'a> Destination<'a> {
    /// The config key of the entries, and the name of one that has none of its own.
    const KIND: &'static str = "pinboard";

    /// Every configured destination, else the implicit one.
    pub fn all(config: &'a Config) -> Vec<Self> {
        let defaults = &config.defaults.pinboard;
        if config.pinboard.is_empty() {
            return vec![Self {
                entry: None,
                defaults,
            }];
        }
        config
            .pinboard
            .iter()
            .map(|entry| Self {
                entry: Some(entry),
                defaults,
            })
            .collect()
    }

    /// The destination `name`, or every one. With several selected, refuses `token_flag`,
    /// which would send every one's bookmarks to one account, and two entries for one
    /// account, where the second's writes would undo the first's.
    pub fn select(
        config: &'a Config,
        name: Option<&str>,
        token_flag: Option<&str>,
    ) -> Result<Vec<Self>> {
        let mut selected = Self::all(config);
        if let Some(name) = name {
            selected.retain(|destination| destination.name() == name);
            if config.linkding.iter().any(|entry| entry.name() == name) {
                bail!(
                    "'{name}' is a `[[linkding]]` entry, which only `backup linkding` and \
                     `doctor` use so far"
                );
            }
            if selected.is_empty() {
                bail!("no destination named '{name}' configured");
            }
        }
        if selected.len() > 1 {
            if token_flag.is_some_and(|token| SecretSpec::PINBOARD_TOKEN.accepts(token)) {
                bail!(
                    "--pinboard-token is one account's token, and there are {} `[[pinboard]]` \
                     entries; name the one it is for, with `--destination NAME` or `backup \
                     pinboard NAME`",
                    selected.len()
                );
            }
            Self::check_accounts_differ(&selected)?;
        }
        Ok(selected)
    }

    /// Error if two of `selected` hold tokens (`user:TOKEN`) of one user.
    fn check_accounts_differ(selected: &[Self]) -> Result<()> {
        let mut first_of_user = HashMap::new();
        for destination in selected {
            let Some(token) = SecretSpec::PINBOARD_TOKEN.peek(destination.token_setting()) else {
                continue;
            };
            let user = token.split(':').next().unwrap_or_default().to_owned();
            if let Some(first) = first_of_user.insert(user, destination.label()) {
                bail!(
                    "{first} and {} have tokens for the same Pinboard account, so each would \
                     overwrite the other's bookmarks; give each entry its own account",
                    destination.label()
                );
            }
        }
        Ok(())
    }

    /// What `--destination` takes.
    pub fn name(&self) -> &'a str {
        self.entry
            .and_then(|entry| entry.name.as_deref())
            .unwrap_or(Self::KIND)
    }

    /// The label in logs: `pinboard[main]`, or `pinboard` with no name.
    pub fn label(&self) -> String {
        self.entry
            .and_then(|entry| entry.name.as_deref())
            .map_or_else(
                || Self::KIND.to_owned(),
                |name| format!("{}[{name}]", Self::KIND),
            )
    }

    /// The backup file name stem: `pinboard-main`, or `pinboard` with no name.
    pub fn backup_stem(&self) -> String {
        self.entry
            .and_then(|entry| entry.name.as_deref())
            .map_or_else(
                || Self::KIND.to_owned(),
                |name| format!("{}-{}", Self::KIND, crate::backup::slug(Some(name))),
            )
    }

    /// The settings it brings to the ladder of each source writing to it.
    pub fn tiers(&self) -> DestinationTiers {
        DestinationTiers {
            kind: Self::KIND,
            overrides: self.entry.map(|entry| entry.overrides).unwrap_or_default(),
            entry: self
                .entry
                .map(PinboardAccount::settings)
                .unwrap_or_default(),
            defaults: self.defaults.settings(),
        }
    }

    fn token_setting(&self) -> SecretSetting<'a> {
        self.entry
            .map(PinboardAccount::token_setting)
            .unwrap_or_default()
    }

    /// Its client, at the configured write pacing; no token is an error.
    pub fn client(&self, flag: TokenFlag) -> Result<DestinationClient> {
        let setting = self.token_setting();
        let spec = SecretSpec::PINBOARD_TOKEN;
        let token = match flag {
            TokenFlag::Taken(value) => spec.require(value.map(str::to_owned), setting)?,
            TokenFlag::NotTaken => spec
                .resolve(None, setting)
                .ok_or_else(|| anyhow!(spec.missing_without_flag(setting)))?,
        };
        Ok(DestinationClient::Pinboard(PinboardClient::new(
            token.value,
            self.rate_limit(),
        )?))
    }

    fn rate_limit(&self) -> Duration {
        self.entry
            .and_then(|entry| entry.rate_limit_secs)
            .or(self.defaults.rate_limit_secs)
            .map_or(RATE_LIMIT, Duration::from_secs)
    }

    /// Its client and bookmarks, read once for the whole run: `posts/all` is Pinboard's
    /// most rate-limited call.
    pub async fn open(&self, flag: TokenFlag<'_>) -> Result<OpenDestination> {
        let label = self.label();
        let client = self.client(flag)?;
        debug!("{label}: fetching existing bookmarks");
        let bookmarks = client.all().await.context("listing Pinboard bookmarks")?;
        info!("{label}: {} existing bookmark(s)", bookmarks.len());
        Ok(OpenDestination {
            label,
            tiers: self.tiers(),
            client,
            bookmarks,
        })
    }
}

/// A destination whose bookmarks have been read.
pub struct OpenDestination {
    pub label: String,
    pub tiers: DestinationTiers,
    pub client: DestinationClient,
    pub bookmarks: Vec<Bookmark>,
}

/// A destination's client.
pub enum DestinationClient {
    Pinboard(PinboardClient),
}

impl DestinationClient {
    /// Every bookmark the destination holds.
    pub async fn all(&self) -> Result<Vec<Bookmark>> {
        match self {
            Self::Pinboard(c) => c.all().await,
        }
    }
}

impl BackupSource for DestinationClient {
    async fn dump(&self) -> Result<BackupDump, SourceError> {
        match self {
            Self::Pinboard(c) => c.dump().await,
        }
    }
}

impl BookmarkStore for DestinationClient {
    async fn add(&self, b: &Bookmark) -> Result<AddOutcome, AddError> {
        match self {
            Self::Pinboard(c) => c.add(b).await,
        }
    }

    async fn update(&self, b: &Bookmark) -> Result<UpdateOutcome> {
        match self {
            Self::Pinboard(c) => c.update(b).await,
        }
    }

    async fn delete(&self, url: &Url) -> Result<()> {
        match self {
            Self::Pinboard(c) => c.delete(url).await,
        }
    }

    fn fit(&self, b: Bookmark) -> Bookmark {
        match self {
            Self::Pinboard(c) => c.fit(b),
        }
    }

    fn kept_of_cut<'n>(&self, note: &'n str) -> Option<&'n str> {
        match self {
            Self::Pinboard(c) => c.kept_of_cut(note),
        }
    }

    fn can_write(&self, b: &Bookmark) -> Result<(), TooLongToSend> {
        match self {
            Self::Pinboard(c) => c.can_write(b),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::FakeSecretEnv;

    const TWO: &str = "[defaults.pinboard]\nrate_limit_secs = 7\n\
                       [[pinboard]]\ntoken = \"a:x\"\n\
                       [[pinboard]]\nname = \"Second One\"\ntoken = \"b:x\"\nrate_limit_secs = 9\n";

    fn names(selected: Result<Vec<Destination>>) -> Vec<String> {
        selected
            .unwrap()
            .iter()
            .map(|d| d.name().to_owned())
            .collect()
    }

    #[test]
    fn a_run_takes_every_destination_unless_one_is_named() {
        let config = Config::parse(TWO).unwrap();
        let select = |name| names(Destination::select(&config, name, None));
        assert_eq!(select(None), ["pinboard", "Second One"]);
        assert_eq!(select(Some("pinboard")), ["pinboard"]);
        assert_eq!(select(Some("Second One")), ["Second One"]);
        let error = Destination::select(&config, Some("third"), None)
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "no destination named 'third' configured");
    }

    #[test]
    fn with_no_entry_there_is_one_implicit_destination() {
        let config = Config::default();
        assert_eq!(
            names(Destination::select(&config, None, Some("u:t"))),
            ["pinboard"]
        );
        assert_eq!(
            names(Destination::select(&config, Some("pinboard"), None)),
            ["pinboard"]
        );
        let implicit = Destination::all(&config)[0];
        assert_eq!(implicit.label(), "pinboard");
        assert_eq!(implicit.backup_stem(), "pinboard");
    }

    /// It would send every entry's bookmarks to one account.
    #[test]
    fn a_token_flag_for_several_destinations_is_refused() {
        let config = Config::parse(TWO).unwrap();
        let select = |name| Destination::select(&config, name, Some("u:SECRET"));
        let error = select(None).err().expect("refused").to_string();
        assert!(
            error.starts_with("--pinboard-token is one account's token, and there are 2"),
            "{error}"
        );
        assert!(!error.contains("SECRET"), "{error}");
        assert_eq!(names(select(Some("pinboard"))), ["pinboard"]);
        assert_eq!(
            names(Destination::select(&config, None, Some(" "))).len(),
            2
        );
    }

    #[test]
    fn two_entries_for_one_account_are_refused() {
        let dir = crate::test_support::scratch_dir("one-account-twice");
        let file = dir.path().join("token");
        std::fs::write(&file, "alice:SECRET2\n").unwrap();
        let _env = FakeSecretEnv::set(&[("SECOND_TOKEN", "alice:SECRET3")]);
        let second = [
            "token = \"alice:SECRET\"".to_owned(),
            "token_env = \"SECOND_TOKEN\"".to_owned(),
            format!("token_file = \"{}\"", file.display()),
        ];
        for second in second {
            let config = Config::parse(&format!(
                "[[pinboard]]\ntoken = \"alice:SECRET\"\n[[pinboard]]\nname = \"b\"\n{second}\n"
            ))
            .unwrap();
            let error = Destination::select(&config, None, None)
                .err()
                .expect("refused");
            let error = error.to_string();
            assert!(
                error.starts_with(
                    "pinboard and pinboard[b] have tokens for the same Pinboard account"
                ),
                "{error}"
            );
            assert!(
                !error.contains("SECRET") && !error.contains("alice"),
                "{error}"
            );
            assert_eq!(names(Destination::select(&config, Some("b"), None)), ["b"]);
        }
    }

    /// The check for that reads a token ahead of its use, and a pipe gives its own only once.
    #[cfg(unix)]
    #[test]
    fn a_token_from_a_pipe_is_left_for_the_client_to_read() {
        let dir = crate::test_support::scratch_dir("token-pipe");
        let pipe = dir.path().join("token");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let config = Config::parse(&format!(
            "[[pinboard]]\ntoken = \"alice:x\"\n\
             [[pinboard]]\nname = \"b\"\ntoken_file = \"{}\"\n",
            pipe.display()
        ))
        .unwrap();
        // Read by the check, it would be refused as the first entry's account.
        std::thread::spawn(move || std::fs::write(pipe, "alice:x"));

        assert_eq!(names(Destination::select(&config, None, None)).len(), 2);
    }

    #[test]
    fn names_make_the_label_and_the_backup_stem() {
        let config = Config::parse(TWO).unwrap();
        let all = Destination::all(&config);
        let named: Vec<_> = all.iter().map(|d| (d.label(), d.backup_stem())).collect();
        let expected = [
            ("pinboard", "pinboard"),
            ("pinboard[Second One]", "pinboard-second-one"),
        ];
        assert_eq!(
            named,
            expected.map(|(label, stem)| (label.to_owned(), stem.to_owned()))
        );
    }

    #[test]
    fn the_write_pause_falls_from_the_entry_to_the_defaults_to_three_seconds() {
        let pauses = |text, token_flag| {
            let config = Config::parse(text).unwrap();
            let pause = |destination: &Destination| {
                let DestinationClient::Pinboard(client) =
                    destination.client(TokenFlag::Taken(token_flag)).unwrap();
                client.rate_limit().as_secs()
            };
            Destination::all(&config)
                .iter()
                .map(pause)
                .collect::<Vec<_>>()
        };
        assert_eq!(pauses(TWO, None), [7, 9]);
        assert_eq!(pauses("", Some("u:t")), [3]);
    }

    #[test]
    fn a_missing_token_names_every_setting_it_can_come_from() {
        let config = Config::default();
        let missing = |flag| {
            let client = Destination::all(&config)[0].client(flag);
            client.err().expect("no token").to_string()
        };
        assert_eq!(
            missing(TokenFlag::Taken(None)),
            "missing Pinboard token (set --pinboard-token, or a `[[pinboard]]` entry's `token`, \
             `token_env` or `token_file`)"
        );
        assert_eq!(
            missing(TokenFlag::NotTaken),
            "missing Pinboard token (set a `[[pinboard]]` entry's `token`, `token_env` or \
             `token_file`)"
        );
    }
}

#[cfg(test)]
mod net_tests {
    use super::*;
    use crate::test_support::stored_at;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Every forward reaches the Pinboard client, whose own tests cover what each does.
    #[tokio::test]
    async fn pinboard_calls_reach_the_client() {
        let server = MockServer::start().await;
        let posts = r#"[{"href":"https://example.com/","description":"t","extended":"","time":"2024-01-01T00:00:00Z","shared":"yes","toread":"no","tags":""}]"#;
        for (endpoint, body, calls) in [
            ("/posts/all", posts, 2),
            ("/posts/add", r#"{"result_code":"done"}"#, 2),
            ("/posts/delete", r#"{"result_code":"done"}"#, 1),
        ] {
            Mock::given(method("GET"))
                .and(path(endpoint))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .expect(calls)
                .mount(&server)
                .await;
        }
        let destination = DestinationClient::Pinboard(
            PinboardClient::with_base_url("user:tok".into(), server.uri()).unwrap(),
        );
        let stored = stored_at("https://example.com/");

        assert_eq!(destination.all().await.unwrap().len(), 1);
        assert_eq!(destination.dump().await.unwrap().raw[0].body, posts);
        destination.add(&stored).await.unwrap();
        assert_eq!(
            destination.update(&stored).await.unwrap(),
            UpdateOutcome::Written
        );
        destination.delete(&stored.url).await.unwrap();

        let long = Bookmark {
            note: "a long note ".repeat(800),
            ..stored.clone()
        };
        let fitted = destination.fit(long.clone());
        assert!(fitted.note.len() < long.note.len());
        let kept = destination.kept_of_cut(&fitted.note).unwrap();
        assert!(!kept.is_empty() && long.note.starts_with(kept));
        let unsendable = stored_at(&format!("https://example.com/{}", "a".repeat(10_000)));
        assert!(destination.can_write(&unsendable).is_err());
        assert!(destination.add(&unsendable).await.is_err());
        assert_eq!(
            destination.update(&unsendable).await.unwrap(),
            UpdateOutcome::TooLong
        );
    }
}
