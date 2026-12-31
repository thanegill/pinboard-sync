//! The services a run syncs to, cleans up or backs up: the configured destinations, which
//! of them a run takes, and their clients, behind the `BookmarkStore` and `BackupSource`
//! ports.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use log::{debug, info};
use url::Url;

use crate::backup::{BackupDump, BackupSource};
use crate::bookmark::{
    Absorption, AddError, AddOutcome, Bookmark, BookmarkStore, MergeKey, MoveOutcome, OnDuplicate,
    TooLongToSend, UpdateOutcome, WriteOutcome,
};
use crate::config::{
    Config, LinkdingAccount, LinkdingDefaults, PinboardAccount, PinboardDefaults, account_label,
};
use crate::linkding::LinkdingClient;
use crate::log_context;
use crate::pinboard::{PinboardClient, RATE_LIMIT};
use crate::secrets::{SecretSetting, SecretSpec};
use crate::settings::DestinationTiers;
use crate::source::SourceError;
use crate::tags::{TagCase, Tags};

/// `--pinboard-token`, as the command being run has it.
#[derive(Clone, Copy)]
pub enum TokenFlag<'a> {
    /// The command takes the flag, whose value this is when it was given.
    Taken(Option<&'a str>),
    /// It doesn't, so a missing token's error leaves the flag out.
    NotTaken,
}

/// A destination a run can write to: a configured entry, or the implicit Pinboard one whose
/// token a flag gives when the config has none.
#[derive(Clone, Copy)]
pub enum Destination<'a> {
    Pinboard {
        entry: Option<&'a PinboardAccount>,
        defaults: &'a PinboardDefaults,
    },
    Linkding {
        entry: &'a LinkdingAccount,
        defaults: &'a LinkdingDefaults,
    },
}

/// Whose bookmarks a destination holds, as far as its settings tell. Never shown: a linkding
/// user is known by the token alone, and a Pinboard one's name is part of theirs. That name
/// is in lower case, so two that differ only in case count as one user.
#[derive(PartialEq, Eq, Hash)]
enum User {
    Pinboard { name: String },
    Linkding { server: Url, token: String },
}

impl<'a> Destination<'a> {
    /// The config key of the Pinboard entries, and the name of one that has none of its own.
    const PINBOARD: &'static str = "pinboard";

    /// Every configured destination, else the implicit Pinboard one.
    pub fn all(config: &'a Config) -> Vec<Self> {
        let mut all = if config.means_pinboard() {
            Self::pinboard(config)
        } else {
            Vec::new()
        };
        all.extend(Self::linkding(config));
        all
    }

    /// Every configured linkding entry.
    pub fn linkding(config: &'a Config) -> impl Iterator<Item = Self> {
        config.linkding.iter().map(|entry| Self::Linkding {
            entry,
            defaults: &config.defaults.linkding,
        })
    }

    /// Every configured Pinboard account, else the implicit one.
    fn pinboard(config: &'a Config) -> Vec<Self> {
        let defaults = &config.defaults.pinboard;
        if config.pinboard.is_empty() {
            return vec![Self::Pinboard {
                entry: None,
                defaults,
            }];
        }
        config
            .pinboard
            .iter()
            .map(|entry| Self::Pinboard {
                entry: Some(entry),
                defaults,
            })
            .collect()
    }

    /// The destination `name`, or every one, for `sync` and `cleanup`. `token_flag` must have
    /// exactly one Pinboard account to be for, and no two entries may be for one account,
    /// where the second's writes would undo the first's.
    pub fn select(
        config: &'a Config,
        name: Option<&str>,
        token_flag: Option<&str>,
    ) -> Result<Vec<Self>> {
        let selected = Self::named(Self::all(config), name)?;
        Self::check_token_flag(&selected, token_flag)?;
        Self::check_accounts_differ(&selected)?;
        Ok(selected)
    }

    /// [`Self::select`] among the Pinboard accounts alone, for a command that leaves linkding
    /// out or selects it separately.
    pub fn select_pinboard(
        config: &'a Config,
        name: Option<&str>,
        token_flag: Option<&str>,
    ) -> Result<Vec<Self>> {
        if let Some(name) = name {
            if config.linkding.iter().any(|entry| entry.name() == name) {
                bail!(
                    "'{name}' is a `[[linkding]]` entry, not a Pinboard account: `backup \
                     linkding` backs it up"
                );
            }
        }
        let selected = Self::named(Self::pinboard(config), name)?;
        Self::check_token_flag(&selected, token_flag)?;
        Self::check_accounts_differ(&selected)?;
        Ok(selected)
    }

    /// The linkding entry `name`, or every one, for `backup linkding`; none is an error.
    pub fn select_linkding(config: &'a Config, name: Option<&str>) -> Result<Vec<Self>> {
        let selected: Vec<_> = Self::linkding(config)
            .filter(|destination| name.is_none_or(|name| destination.name() == name))
            .collect();
        if selected.is_empty() {
            match name {
                Some(name) => bail!("no linkding account named '{name}' configured"),
                None => bail!("no `[[linkding]]` entry is configured"),
            }
        }
        Ok(selected)
    }

    fn named(mut destinations: Vec<Self>, name: Option<&str>) -> Result<Vec<Self>> {
        if let Some(name) = name {
            destinations.retain(|destination| destination.name() == name);
            if destinations.is_empty() {
                bail!("no destination named '{name}' configured");
            }
        }
        Ok(destinations)
    }

    /// Error if two linkding entries are for one user, as [`Self::select`] refuses them.
    pub fn check_linkding_users_differ(config: &'a Config) -> Result<()> {
        Self::check_accounts_differ(&Self::linkding(config).collect::<Vec<_>>())
    }

    fn check_token_flag(selected: &[Self], token_flag: Option<&str>) -> Result<()> {
        if !token_flag.is_some_and(|token| SecretSpec::PINBOARD_TOKEN.accepts(token)) {
            return Ok(());
        }
        let pinboard = selected
            .iter()
            .filter(|destination| matches!(destination, Self::Pinboard { .. }))
            .count();
        match pinboard {
            0 => bail!("--pinboard-token is given, but this run writes to no Pinboard account"),
            1 => Ok(()),
            several => bail!(
                "--pinboard-token is one account's token, and there are {several} \
                 `[[pinboard]]` entries; name the one it is for, with `--destination NAME` or \
                 `backup pinboard NAME`"
            ),
        }
    }

    /// Error if `token`, from `--pinboard-token`, is known to be another user's than the
    /// entry's own: a backup would write that user's bookmarks into this entry's files. If
    /// that can't be told, why.
    pub fn refuse_another_users_token(&self, token: &str) -> Result<Option<String>> {
        if !SecretSpec::PINBOARD_TOKEN.accepts(token) {
            return Ok(None);
        }
        let user = match self.user() {
            Ok(user) => user,
            Err(e) => {
                return Ok(Some(format!(
                    "can't tell whether --pinboard-token is for this entry's user: {e:#}"
                )));
            }
        };
        let (Some(User::Pinboard { name: own }), Some((given, _))) =
            (user, token.trim().split_once(':'))
        else {
            return Ok(None);
        };
        if given.eq_ignore_ascii_case(&own) {
            return Ok(None);
        }
        bail!(
            "--pinboard-token is another user's than the token of {}, so that user's bookmarks \
             would be written to its files; give that user a `[[pinboard]]` entry",
            self.label()
        );
    }

    /// Error if two of `selected` are known to be for one [`User`]. One whose user can't be
    /// told yet is passed over: its own use of the token then fails, or tells.
    fn check_accounts_differ(selected: &[Self]) -> Result<()> {
        let mut first_of_user = HashMap::new();
        for destination in selected {
            let Ok(Some(user)) = destination.user() else {
                continue;
            };
            let same = match user {
                User::Pinboard { .. } => "tokens for the same Pinboard account",
                User::Linkding { .. } => "the same linkding `url` and token",
            };
            if let Some(first) = first_of_user.insert(user, destination.label()) {
                bail!(
                    "{first} and {} have {same}, so each would overwrite the other's bookmarks; \
                     give each entry its own account",
                    destination.label()
                );
            }
        }
        Ok(())
    }

    /// Whose bookmarks it writes, or `None` when it has no token. An error when that can't be
    /// told ahead of its use.
    fn user(&self) -> Result<Option<User>> {
        Ok(match self {
            Self::Pinboard { entry, .. } => {
                let token = SecretSpec::PINBOARD_TOKEN.peek(pinboard_token_setting(*entry))?;
                token.map(|token| User::Pinboard {
                    name: token
                        .split(':')
                        .next()
                        .unwrap_or_default()
                        .to_ascii_lowercase(),
                })
            }
            Self::Linkding { entry, .. } => {
                let server = crate::linkding::parse_server_url(&entry.url)?;
                let token = SecretSpec::LINKDING_TOKEN.peek(entry.token_setting())?;
                token.map(|token| User::Linkding { server, token })
            }
        })
    }

    /// The config key of its entries.
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Pinboard { .. } => Self::PINBOARD,
            Self::Linkding { .. } => LinkdingAccount::KIND,
        }
    }

    /// The name its entry gives it, if any.
    fn own_name(&self) -> Option<&'a str> {
        match self {
            Self::Pinboard { entry, .. } => entry.and_then(|entry| entry.name.as_deref()),
            Self::Linkding { entry, .. } => entry.name.as_deref(),
        }
    }

    /// What `--destination` takes.
    pub fn name(&self) -> &'a str {
        self.own_name().unwrap_or(self.kind())
    }

    /// The label in logs: `pinboard[main]`, or `pinboard` with no name.
    pub fn label(&self) -> String {
        account_label(self.kind(), self.own_name())
    }

    /// The backup file name stem: `pinboard-main`, or `pinboard` with no name.
    pub fn backup_stem(&self) -> String {
        match self {
            Self::Linkding { entry, .. } => entry.backup_stem(),
            Self::Pinboard { .. } => {
                let kind = self.kind();
                self.own_name().map_or_else(
                    || kind.to_owned(),
                    |name| format!("{kind}-{}", crate::backup::slug(Some(name))),
                )
            }
        }
    }

    /// The settings it brings to the ladder of each source writing to it.
    pub fn tiers(&self) -> DestinationTiers {
        let kind = self.kind();
        match self {
            Self::Pinboard { entry, defaults } => DestinationTiers {
                kind,
                overrides: entry.map(|entry| entry.overrides).unwrap_or_default(),
                entry: entry.map(PinboardAccount::settings).unwrap_or_default(),
                defaults: defaults.settings(),
            },
            Self::Linkding { entry, defaults } => DestinationTiers {
                kind,
                overrides: entry.overrides,
                entry: entry.settings(),
                defaults: defaults.settings(),
            },
        }
    }

    /// Whether `cleanup` merges bookmarks there that end up at one URL: `flag`, else the
    /// entry's setting, else the default for its kind. A source has no say, since the
    /// bookmarks merged can be from several.
    pub fn on_duplicate(&self, flag: Option<bool>) -> OnDuplicate {
        let configured = match self {
            Self::Pinboard { entry, defaults } => entry
                .and_then(|entry| entry.merge_duplicates)
                .or(defaults.merge_duplicates),
            Self::Linkding { entry, defaults } => {
                entry.merge_duplicates.or(defaults.merge_duplicates)
            }
        };
        flag.or(configured).unwrap_or_default().into()
    }

    /// Its client; no token is an error. `flag` is for a Pinboard account alone.
    pub fn client(&self, flag: TokenFlag) -> Result<DestinationClient> {
        let (entry, defaults) = match *self {
            Self::Pinboard { entry, defaults } => (entry, defaults),
            Self::Linkding { entry, defaults } => {
                return Ok(DestinationClient::Linkding(LinkdingClient::new(
                    entry, defaults,
                )?));
            }
        };
        let setting = pinboard_token_setting(entry);
        let spec = SecretSpec::PINBOARD_TOKEN;
        let token = match flag {
            TokenFlag::Taken(value) => spec.require(value.map(str::to_owned), setting)?,
            TokenFlag::NotTaken => spec
                .resolve(None, setting)
                .ok_or_else(|| anyhow!(spec.missing_without_flag(setting)))?,
        };
        let rate_limit = entry
            .and_then(|entry| entry.rate_limit_secs)
            .or(defaults.rate_limit_secs)
            .map_or(RATE_LIMIT, Duration::from_secs);
        Ok(DestinationClient::Pinboard(PinboardClient::new(
            token.value,
            rate_limit,
        )?))
    }

    /// Its client and bookmarks, read once for the whole run: `posts/all` is Pinboard's
    /// most rate-limited call. Fails for a linkding too old to write to. Called within
    /// [`crate::log_context`], which names it.
    pub async fn open(&self, flag: TokenFlag<'_>) -> Result<OpenDestination> {
        let client = self.client(flag)?;
        debug!("fetching existing bookmarks");
        let bookmarks = client.all().await.context("listing its bookmarks")?;
        info!("{} existing bookmark(s)", bookmarks.len());
        if let DestinationClient::Linkding(linkding) = &client {
            linkding.check_takes_dates().await?;
        }
        Ok(OpenDestination {
            label: self.label(),
            tiers: self.tiers(),
            client,
            bookmarks,
        })
    }
}

fn pinboard_token_setting(entry: Option<&PinboardAccount>) -> SecretSetting<'_> {
    entry
        .map(PinboardAccount::token_setting)
        .unwrap_or_default()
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
    Linkding(LinkdingClient),
}

/// The driver moves and merges only through the `apply_*` writes, which linkding has its own.
fn only_by_id<T>() -> Result<T> {
    bail!("a linkding bookmark is written by its id, not its URL")
}

impl DestinationClient {
    /// Every bookmark the destination holds.
    pub async fn all(&self) -> Result<Vec<Bookmark>> {
        log_context::expect_destination();
        match self {
            Self::Pinboard(c) => c.all().await,
            Self::Linkding(c) => c.all().await,
        }
    }
}

impl BackupSource for DestinationClient {
    async fn dump(&self) -> Result<BackupDump, SourceError> {
        log_context::expect_destination();
        match self {
            Self::Pinboard(c) => c.dump().await,
            Self::Linkding(c) => c.dump().await,
        }
    }
}

#[warn(
    clippy::missing_trait_methods,
    reason = "a method not passed on would act as Pinboard's does"
)]
impl BookmarkStore for DestinationClient {
    async fn add(&self, b: &Bookmark) -> Result<AddOutcome, AddError> {
        log_context::expect_destination();
        match self {
            Self::Pinboard(c) => c.add(b).await,
            Self::Linkding(c) => c.add(b).await,
        }
    }

    async fn update(&self, b: &Bookmark) -> Result<UpdateOutcome> {
        log_context::expect_destination();
        match self {
            Self::Pinboard(c) => c.update(b).await,
            Self::Linkding(_) => only_by_id(),
        }
    }

    async fn move_to(&self, b: &Bookmark) -> Result<MoveOutcome> {
        log_context::expect_destination();
        match self {
            Self::Pinboard(c) => c.move_to(b).await,
            Self::Linkding(_) => only_by_id(),
        }
    }

    async fn delete(&self, url: &Url) -> Result<()> {
        log_context::expect_destination();
        match self {
            Self::Pinboard(c) => c.delete(url).await,
            Self::Linkding(_) => only_by_id(),
        }
    }

    async fn apply_update(&self, update: &Bookmark, old_url: Option<&Url>) -> WriteOutcome {
        log_context::expect_destination();
        match self {
            Self::Pinboard(c) => c.apply_update(update, old_url).await,
            Self::Linkding(c) => c.merge(update, old_url.as_slice()).await,
        }
    }

    async fn apply_move(&self, moved: &Bookmark, old_url: &Url) -> WriteOutcome {
        log_context::expect_destination();
        match self {
            Self::Pinboard(c) => c.apply_move(moved, old_url).await,
            Self::Linkding(c) => c.merge(moved, &[old_url]).await,
        }
    }

    async fn apply_merge(&self, update: &Bookmark, old_urls: &[&Url]) -> WriteOutcome {
        log_context::expect_destination();
        match self {
            Self::Pinboard(c) => c.apply_merge(update, old_urls).await,
            Self::Linkding(c) => c.merge(update, old_urls).await,
        }
    }

    async fn apply_absorb(&self, target: &Bookmark, old_urls: &[&Url]) -> WriteOutcome {
        log_context::expect_destination();
        match self {
            Self::Pinboard(c) => c.apply_absorb(target, old_urls).await,
            Self::Linkding(c) => c.absorb(target, old_urls).await,
        }
    }

    fn preview_merge(&self, update: &Bookmark, old_urls: &[&Url]) {
        match self {
            Self::Pinboard(c) => c.preview_merge(update, old_urls),
            Self::Linkding(c) => c.preview_merge(update, old_urls),
        }
    }

    fn merge_key(&self, url: &Url) -> MergeKey {
        match self {
            Self::Pinboard(c) => c.merge_key(url),
            Self::Linkding(_) => crate::linkding::merge_key(url.as_str()),
        }
    }

    fn stored_as(&self, url: &Url) -> Vec<String> {
        match self {
            Self::Pinboard(c) => c.stored_as(url),
            Self::Linkding(c) => c.stored_as(url),
        }
    }

    fn tag_case(&self) -> TagCase {
        match self {
            Self::Pinboard(c) => c.tag_case(),
            Self::Linkding(_) => TagCase::Ignored,
        }
    }

    fn overwrites(&self) -> bool {
        match self {
            Self::Pinboard(c) => c.overwrites(),
            Self::Linkding(_) => false,
        }
    }

    fn is_archived(&self, url: &Url) -> bool {
        match self {
            Self::Pinboard(c) => c.is_archived(url),
            Self::Linkding(c) => c.is_archived(url),
        }
    }

    fn conflict_at(&self, target: &Url, moving: &[&Url]) -> Option<String> {
        match self {
            Self::Pinboard(c) => c.conflict_at(target, moving),
            Self::Linkding(c) => c.conflict_at(target, moving),
        }
    }

    fn has_given_up(&self) -> bool {
        match self {
            Self::Pinboard(c) => c.has_given_up(),
            Self::Linkding(c) => c.has_given_up(),
        }
    }

    async fn absorb_objection(&self, absorbed: Absorption<'_>) -> Result<Option<String>> {
        log_context::expect_destination();
        match self {
            Self::Pinboard(c) => c.absorb_objection(absorbed).await,
            Self::Linkding(c) => c.absorb_objection(absorbed).await,
        }
    }

    async fn planned_tags(&self, stored: &Bookmark, planned: &Bookmark) -> Tags {
        log_context::expect_destination();
        match self {
            Self::Pinboard(c) => c.planned_tags(stored, planned).await,
            Self::Linkding(c) => c.planned_tags(stored, planned).await,
        }
    }

    fn write_objection(&self, b: &Bookmark) -> Option<String> {
        match self {
            Self::Pinboard(c) => c.write_objection(b),
            Self::Linkding(_) => crate::linkding::over_limit(b),
        }
    }

    fn note_for_sources(&self, stored: &Bookmark) -> String {
        match self {
            Self::Pinboard(c) => c.note_for_sources(stored),
            Self::Linkding(c) => c.note_for_sources(stored),
        }
    }

    fn may_convert(&self, stored: &Bookmark) -> bool {
        match self {
            Self::Pinboard(c) => c.may_convert(stored),
            Self::Linkding(c) => c.may_convert(stored),
        }
    }

    fn planned_note(&self, stored: &Bookmark, planned: String, own: Option<&str>) -> String {
        match self {
            Self::Pinboard(c) => c.planned_note(stored, planned, own),
            Self::Linkding(c) => c.planned_note(stored, &planned, own),
        }
    }

    fn moves_note(&self, stored: &Bookmark, note: &str) -> Option<[&'static str; 2]> {
        match self {
            Self::Pinboard(c) => c.moves_note(stored, note),
            Self::Linkding(c) => c.moves_note(stored, note),
        }
    }

    fn note_to_merge(&self, note: &str, lead: &str) -> String {
        match self {
            Self::Pinboard(c) => c.note_to_merge(note, lead),
            Self::Linkding(_) => crate::linkding::note_to_merge(note, lead),
        }
    }

    fn fit_new(&self, b: Bookmark) -> Bookmark {
        match self {
            Self::Pinboard(c) => c.fit_new(b),
            Self::Linkding(c) => c.fit_new(b),
        }
    }

    fn cuts_notes(&self) -> bool {
        match self {
            Self::Pinboard(c) => c.cuts_notes(),
            Self::Linkding(_) => false,
        }
    }

    fn fit(&self, b: Bookmark) -> Bookmark {
        match self {
            Self::Pinboard(c) => c.fit(b),
            Self::Linkding(c) => c.fit(b),
        }
    }

    fn kept_of_cut<'n>(&self, note: &'n str) -> Option<&'n str> {
        match self {
            Self::Pinboard(c) => c.kept_of_cut(note),
            Self::Linkding(_) => None,
        }
    }

    fn warn_cut_tags(&self, b: &Bookmark) {
        match self {
            Self::Pinboard(c) => c.warn_cut_tags(b),
            Self::Linkding(c) => c.warn_cut_tags(b),
        }
    }

    fn can_write(&self, b: &Bookmark) -> Result<(), TooLongToSend> {
        match self {
            Self::Pinboard(c) => c.can_write(b),
            Self::Linkding(_) => Ok(()),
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

    /// As a `--pinboard-token` is compared with an entry's own.
    #[test]
    fn two_entries_whose_users_differ_only_in_case_are_refused() {
        let config = |second: &str| {
            Config::parse(&format!(
                "[[pinboard]]\ntoken = \"alice:SECRET\"\n\
                 [[pinboard]]\nname = \"b\"\ntoken = \"{second}\"\n"
            ))
            .unwrap()
        };
        let same = config("Alice:SECRET2");
        let error = Destination::select(&same, None, None)
            .err()
            .expect("refused")
            .to_string();
        assert!(error.contains("the same Pinboard account"), "{error}");
        let other = config("alicia:SECRET2");
        assert_eq!(
            names(Destination::select(&other, None, None)),
            ["pinboard", "b"]
        );
    }

    #[test]
    fn two_linkding_entries_with_one_url_and_token_are_refused() {
        let dir = crate::test_support::scratch_dir("one-linkding-user-twice");
        let file = dir.path().join("token");
        std::fs::write(&file, "SECRET\n").unwrap();
        let _env = FakeSecretEnv::set(&[("SECOND_TOKEN", "SECRET")]);
        let config = |second: &str| {
            Config::parse(&format!(
                "[[pinboard]]\ntoken = \"u:x\"\n\
                 [[linkding]]\nurl = \"https://links.example.com/app\"\ntoken = \"SECRET\"\n\
                 [[linkding]]\nname = \"b\"\n{second}\n"
            ))
            .unwrap()
        };
        let same = "url = \"https://links.example.com/app\"";
        for second in [
            format!("{same}\ntoken = \"SECRET\""),
            format!("{same}\ntoken_env = \"SECOND_TOKEN\""),
            format!("{same}\ntoken_file = \"{}\"", file.display()),
            "url = \"HTTPS://Links.Example.com:443/app/\"\ntoken = \"SECRET\"".to_owned(),
        ] {
            let config = config(&second);
            let error = Destination::select(&config, None, None)
                .err()
                .expect("refused")
                .to_string();
            assert!(
                error
                    .starts_with("linkding and linkding[b] have the same linkding `url` and token"),
                "{error}"
            );
            assert!(!error.contains("SECRET"), "{error}");
            assert!(!error.contains("example"), "{error}");
            assert_eq!(names(Destination::select(&config, Some("b"), None)), ["b"]);
            Destination::select(&config, None, Some("u:t"))
                .err()
                .expect("refused with one Pinboard entry's token given too");
        }
        for second in [
            format!("{same}\ntoken = \"OTHER\""),
            format!("{same}\ntoken_env = \"UNSET\""),
            same.to_owned(),
            "url = \"https://links.example.com/\"\ntoken = \"SECRET\"".to_owned(),
            "url = \"https://links.example.com:8443/app\"\ntoken = \"SECRET\"".to_owned(),
        ] {
            let config = config(&second);
            let selected = names(Destination::select(&config, None, None));
            assert_eq!(selected, ["pinboard", "linkding", "b"], "{second}");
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
        let url = "url = \"https://links.example.com\"\n";
        for (kind, url) in [("pinboard", ""), ("linkding", url)] {
            let config = Config::parse(&format!(
                "[[{kind}]]\n{url}token = \"alice:x\"\n\
                 [[{kind}]]\n{url}name = \"b\"\ntoken_file = \"{}\"\n",
                pipe.display()
            ))
            .unwrap();
            // Read by the check, it would be refused as the first entry's account.
            let writer = pipe.clone();
            std::thread::spawn(move || std::fs::write(writer, "alice:x"));

            assert_eq!(names(Destination::select(&config, None, None)).len(), 2);
        }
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
                    destination.client(TokenFlag::Taken(token_flag)).unwrap()
                else {
                    panic!("not a Pinboard client");
                };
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

    /// Pinboard writes over what is at a URL and cuts a long note, so a move there is an add
    /// and a delete, and a merge that would cut a note is refused.
    #[tokio::test]
    async fn a_merge_on_pinboard_goes_by_its_own_rules() {
        use crate::bookmark::{AccountView, CleanupStore, OnDuplicate, WriteMode};
        use crate::cleanup_pass::{CleanupPass, Plan, run_pass};
        use crate::source::SourceError;
        use crate::test_support::{NO_DATING, stored_at};

        struct ToOneUrl;
        impl CleanupPass for ToOneUrl {
            async fn plan(&self, bookmark: &Bookmark) -> Result<Plan, SourceError> {
                Ok(Plan::Bookmark(Bookmark {
                    url: Url::parse("https://new.example/").unwrap(),
                    ..bookmark.clone()
                }))
            }
        }
        let client = DestinationClient::Pinboard(
            PinboardClient::with_base_url("user:tok".into(), "http://127.0.0.1:1".into()).unwrap(),
        );
        for (words, absorbed, refused) in [(1, 2, 0), (700, 0, 1)] {
            let bookmarks = ["a", "b"].map(|name| Bookmark {
                note: format!("{name} word ").repeat(words).trim().to_owned(),
                ..stored_at(&format!("https://{name}.example/"))
            });
            let view = AccountView::new(bookmarks.to_vec());
            let store = CleanupStore::new(&client, view, WriteMode::DryRun, OnDuplicate::Merge);
            let run = run_pass(&store, &bookmarks, "test", NO_DATING, &ToOneUrl);
            let outcome = log_context::naming_destination("pinboard", run).await;
            let preview = outcome.preview.join("\n");
            assert_eq!(
                preview.matches("absorb https").count(),
                absorbed,
                "{preview}"
            );
            assert_eq!(
                (outcome.changed, outcome.refused),
                (1, refused),
                "{preview}"
            );
        }
    }

    #[test]
    fn sync_covers_linkding_with_its_own_settings() {
        let config = Config::parse(
            "[defaults.linkding]\npublic = true\ntoread = true\n\
             [[linkding]]\nurl = \"https://links.example.com\"\npublic = false\n\
             override = { reddit = { limit = 5 } }\n\
             [[linkding]]\nname = \"b\"\nurl = \"https://links.example.com\"\n",
        )
        .unwrap();
        let selected = Destination::select(&config, None, None).unwrap();
        let resolved: Vec<_> = selected
            .iter()
            .map(|destination| {
                let ladder = crate::settings::SourceTiers::new::<crate::config::RedditAccount>(
                    crate::config::WriteSettings::default(),
                    None,
                    &config,
                )
                .on(&destination.tiers());
                let settings = ladder.job_settings();
                let limit = settings.limit.write_cap().map(std::num::NonZeroUsize::get);
                (
                    destination.label(),
                    settings.public,
                    settings.read_later,
                    limit,
                )
            })
            .collect();
        assert_eq!(
            resolved,
            [
                ("linkding".to_owned(), false, true, Some(5)),
                ("linkding[b]".to_owned(), true, true, None),
            ],
            "with no `[[pinboard]]` entry, Pinboard is left out"
        );
        let both = Config::parse(
            "[[pinboard]]\ntoken = \"u:t\"\n[[linkding]]\nurl = \"https://links.example.com\"\n",
        )
        .unwrap();
        assert_eq!(
            names(Destination::select(&both, None, Some("v:t"))),
            ["pinboard", "linkding"]
        );
        assert_eq!(
            names(Destination::select_pinboard(&both, None, None)),
            ["pinboard"]
        );
    }

    #[tokio::test]
    async fn a_dry_run_shows_a_bookmark_as_linkding_would_keep_it() {
        let config = Config::parse(
            "[[linkding]]\nurl = \"http://127.0.0.1:1\"\ntoken = \"t\"\n\
             [[linkding]]\nname = \"html\"\nurl = \"http://127.0.0.1:1\"\ntoken = \"t\"\n\
             quote_style = \"html\"\n",
        )
        .unwrap();
        let bookmark = Bookmark {
            title: "t".repeat(600),
            note: "<blockquote>quoted</blockquote>".into(),
            ..crate::test_support::stored_at("https://example.com/")
        };
        let draft = crate::source::BookmarkDraft {
            dedup_key: bookmark.url.as_str().into(),
            bookmark,
        };
        for (destination, note) in Destination::all(&config)
            .iter()
            .zip(["> quoted", "<blockquote>quoted</blockquote>"])
        {
            let client = destination.client(TokenFlag::NotTaken).unwrap();
            let drafts = std::slice::from_ref(&draft);
            let dry_run =
                crate::sync::write_drafts(&client, drafts, crate::bookmark::WriteMode::DryRun);
            let (_, out) = crate::test_support::capturing_stdout(dry_run).await;
            assert!(out.contains(&format!("notes: {note}\n")), "{out}");
            assert!(
                out.contains(&format!("title: {}…\n", "t".repeat(511))),
                "{out}"
            );
        }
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

    /// linkding before 1.45.0 dates every new bookmark at the time of the write. A dry run
    /// opens it too. A backup only reads, so any version will do.
    #[tokio::test]
    async fn a_linkding_that_ignores_dates_is_never_opened_for_writing() {
        use crate::linkding::fake::{Fake, Held, held};
        use crate::test_support::{capturing_logs, capturing_stdout, warnings};

        const TOO_OLD: &str = "doesn't store the date it is given; update it to 1.45.0 or newer";
        for ignores_dates in [Some(false), None, Some(true)] {
            let fake = Fake::new(Held {
                bookmarks: vec![held(1, "https://example.com/1")],
                ignores_dates,
                ..Held::default()
            })
            .await;
            let config = format!(
                "[[linkding]]\nurl = \"{}\"\ntoken = \"SECRET\"\n",
                fake.server.uri()
            );
            let config = Config::parse(&config).unwrap();
            let linkding = Destination::all(&config)[0];
            let is_too_old = ignores_dates == Some(true);

            let open = linkding.open(TokenFlag::NotTaken);
            let open = log_context::naming_destination("linkding", open);
            let (opened, logs) = capturing_logs(Box::pin(open)).await;
            match opened {
                Ok(open) => assert_eq!((open.bookmarks.len(), is_too_old), (1, false)),
                Err(e) => assert!(is_too_old && e.to_string().contains(TOO_OLD), "{e:#}"),
            }
            let is_unsure = |line: &&str| line.contains("didn't say whether it stores the date");
            let unsure = warnings(&logs).into_iter().filter(is_unsure).count();
            assert_eq!(unsure, usize::from(ignores_dates.is_none()), "{logs:?}");

            let doctor = capturing_stdout(crate::doctor::run_doctor(&config));
            let (checked, printed) = Box::pin(doctor).await;
            assert_eq!(checked.is_err(), is_too_old, "{printed}");
            assert_eq!(printed.contains(TOO_OLD), is_too_old, "{printed}");

            let asked = |requests: Vec<wiremock::Request>| {
                let methods = requests.iter().map(|request| request.method.as_str());
                methods.filter(|method| *method == "OPTIONS").count()
            };
            let before = asked(fake.server.received_requests().await.unwrap());
            let client = linkding.client(TokenFlag::NotTaken).unwrap();
            let dumped = log_context::naming_destination("linkding", client.dump()).await;
            assert_eq!(dumped.unwrap().records.unwrap().len(), 1);
            let after = asked(fake.server.received_requests().await.unwrap());
            assert_eq!((before, after), (2, 2));
        }
    }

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

        log_context::naming_destination("pinboard", async {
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
        })
        .await;
    }
}
