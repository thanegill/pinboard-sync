//! Where every credential comes from: a CLI flag, else the one of `x`, `x_env` and `x_file`
//! its account's config sets. No variable is read unless an `x_env` names it, so one can't
//! stand in for several accounts. Each source has a name, so a message points at the setting
//! a credential came from without quoting it.

use std::ffi::OsString;

use anyhow::Context;
use log::warn;

use crate::config::{GitHubAccount, RedditAccount};
use crate::reddit;

/// A configured credential and the setting it came from, such as `--reddit-cookie`, so a
/// message can point at that setting without quoting the credential.
pub struct ConfiguredSecret {
    pub value: String,
    pub source: &'static str,
}

/// Which rung of the secret ladder a candidate came from, in the ladder's order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretRung {
    Flag,
    ConfigInline,
    ConfigEnv,
    ConfigFile,
}

impl SecretRung {
    #[cfg(test)]
    pub const ALL: [Self; 4] = [
        Self::Flag,
        Self::ConfigInline,
        Self::ConfigEnv,
        Self::ConfigFile,
    ];
}

/// What an account's config sets for one secret: at most one of these, which
/// [`SecretSpec::check`] enforces.
#[derive(Clone, Copy, Default)]
pub struct SecretSetting<'a> {
    pub inline: Option<&'a str>,
    /// The name of the environment variable holding it.
    pub env: Option<&'a str>,
    /// The path of the file holding it.
    pub file: Option<&'a str>,
}

impl SecretSetting<'_> {
    /// How many ways the secret is set.
    fn ways(&self) -> usize {
        [self.inline, self.env, self.file]
            .into_iter()
            .flatten()
            .count()
    }
}

/// One secret's ladder: the setting each rung reads, as messages name it, and the check a
/// candidate must pass. Every message naming where a secret came from, or where to set a
/// missing one, is built from these.
#[derive(Debug, Clone, Copy)]
pub struct SecretSpec {
    /// What the secret is, as "missing X" names it.
    what: &'static str,
    /// `None` for a secret only the config gives.
    flag: Option<&'static str>,
    /// Whether it says whose account to read, rather than opening one: a backup refuses a
    /// flag that gives another user's, or their bookmarks would go in the account's files.
    is_username: bool,
    /// The config key holding it inline; `<key>_env` and `<key>_file` are the others.
    key: &'static str,
    config_inline: &'static str,
    config_env: &'static str,
    config_file: &'static str,
    /// The variable read by default up to 0.7, with a `_FILE` form: [`Self::missing`] says
    /// what to do with one still set. `None` for a secret newer than that.
    retired_var: Option<&'static str>,
    accepts: fn(&str) -> bool,
}

impl SecretSpec {
    pub const PINBOARD_TOKEN: Self = Self {
        what: "Pinboard token",
        flag: Some("--pinboard-token"),
        is_username: false,
        key: "token",
        config_inline: "a `[[pinboard]]` entry's `token`",
        config_env: "a `[[pinboard]]` entry's `token_env`",
        config_file: "a `[[pinboard]]` entry's `token_file`",
        retired_var: Some("PINBOARD_TOKEN"),
        accepts: is_nonblank,
    };
    pub const REDDIT_USERNAME: Self = Self {
        what: "Reddit username",
        flag: Some("--reddit-username"),
        is_username: true,
        key: "username",
        config_inline: "the config's `username`",
        config_env: "the config's `username_env`",
        config_file: "the config's `username_file`",
        retired_var: Some("REDDIT_USERNAME"),
        accepts: is_nonblank,
    };
    pub const REDDIT_COOKIE: Self = Self {
        what: "Reddit cookie",
        flag: Some("--reddit-cookie"),
        is_username: false,
        key: "cookie",
        config_inline: "the config's `cookie`",
        config_env: "the config's `cookie_env`",
        config_file: "the config's `cookie_file`",
        retired_var: Some("REDDIT_COOKIE"),
        accepts: reddit::cookie::is_configured_cookie,
    };
    pub const GITHUB_TOKEN: Self = Self {
        what: "GitHub token",
        flag: Some("--github-token"),
        is_username: false,
        key: "token",
        config_inline: "the config's `token`",
        config_env: "the config's `token_env`",
        config_file: "the config's `token_file`",
        retired_var: Some("GITHUB_TOKEN"),
        accepts: is_nonblank,
    };
    pub const HN_USERNAME: Self = Self {
        what: "HackerNews username",
        flag: Some("--hn-username"),
        is_username: true,
        key: "username",
        config_inline: "the config's `username`",
        config_env: "the config's `username_env`",
        config_file: "the config's `username_file`",
        retired_var: Some("HN_USERNAME"),
        accepts: is_nonblank,
    };

    pub const LINKDING_TOKEN: Self = Self {
        what: "linkding token",
        flag: None,
        is_username: false,
        key: "token",
        config_inline: "a `[[linkding]]` entry's `token`",
        config_env: "a `[[linkding]]` entry's `token_env`",
        config_file: "a `[[linkding]]` entry's `token_file`",
        retired_var: None,
        accepts: is_nonblank,
    };

    /// The setting `rung` reads, as messages name it.
    pub const fn source(self, rung: SecretRung) -> &'static str {
        match rung {
            SecretRung::Flag => match self.flag {
                Some(flag) => flag,
                None => "a flag",
            },
            SecretRung::ConfigInline => self.config_inline,
            SecretRung::ConfigEnv => self.config_env,
            SecretRung::ConfigFile => self.config_file,
        }
    }

    /// Every setting the secret can come from, as "A, or the config's `x`, `x_env` or
    /// `x_file`", to follow "set".
    pub fn settings(self) -> String {
        let config = self.settings_without_flag();
        match self.flag {
            Some(flag) => format!("{flag}, or {config}"),
            None => config,
        }
    }

    /// [`Self::settings`] less the flag, for a command that doesn't take it.
    pub fn settings_without_flag(self) -> String {
        let key = self.key;
        format!("{}, `{key}_env` or `{key}_file`", self.config_inline)
    }

    /// "missing X (set ...)", naming every setting the secret can come from, with
    /// [`Self::retired_hint`] for an account whose config has `setting`.
    pub fn missing(self, setting: SecretSetting) -> String {
        self.missing_from(&self.settings(), setting)
    }

    /// [`Self::missing`] less the flag, for a command that doesn't take it.
    pub fn missing_without_flag(self, setting: SecretSetting) -> String {
        self.missing_from(&self.settings_without_flag(), setting)
    }

    fn missing_from(self, settings: &str, setting: SecretSetting) -> String {
        let missing = format!("missing {} (set {settings})", self.what);
        match self.retired_hint(setting) {
            Some(hint) => format!("{missing}; {hint}"),
            None => missing,
        }
    }

    /// What to do with a variable that used to supply the secret and is still set. `None`
    /// when `setting` sets the secret some way, since a second way would be refused.
    fn retired_hint(self, setting: SecretSetting) -> Option<String> {
        if setting.ways() > 0 {
            return None;
        }
        let (var, key) = (self.retired_var?, self.key);
        let is_given = |var: &str, accepts: fn(&str) -> bool| match env_var(var) {
            Ok(value) => value.is_some_and(|value| accepts(value.trim())),
            Err(NotUnicode(_)) => true,
        };
        if is_given(var, self.accepts) {
            return Some(format!(
                "${var} is set, but only read if the config says `{key}_env = \"{var}\"`"
            ));
        }
        is_given(&format!("{var}_FILE"), is_nonblank).then(|| {
            format!("${var}_FILE is set, but no longer read: give its path as `{key}_file`")
        })
    }

    /// Error unless `setting`, from the table `at`, sets the secret at most one way and
    /// `x_env` is the name of a variable. Names the keys, never a value: a secret may be
    /// pasted under the wrong one.
    pub fn check(self, at: &str, setting: SecretSetting) -> anyhow::Result<()> {
        let key = self.key;
        if setting.ways() > 1 {
            anyhow::bail!(
                "config: `{at}` sets more than one of `{key}`, `{key}_env` and `{key}_file`; \
                 keep one"
            );
        }
        if setting.env.is_some_and(|name| !is_variable_name(name)) {
            anyhow::bail!(
                "config: `{at}.{key}_env` must be the bare name of an environment variable, \
                 like \"MY_{}\"",
                key.to_uppercase()
            );
        }
        Ok(())
    }

    /// Whether it says whose account to read, rather than opening one.
    pub const fn is_username(self) -> bool {
        self.is_username
    }

    /// Whether the ladder would take `value` for this secret rather than skip it.
    pub fn accepts(self, value: &str) -> bool {
        (self.accepts)(value)
    }

    /// The secret from `flag`, else from `setting`, with the setting it came from: trimmed,
    /// and only if [`Self::accepts`] takes it.
    pub fn resolve(self, flag: Option<String>, setting: SecretSetting) -> Option<ConfiguredSecret> {
        self.first_accepted([(SecretRung::Flag, flag)])
            .or_else(|| self.first_accepted(self.configured(setting)))
    }

    /// [`Self::resolve`] for a secret the run needs: none is [`Self::missing`]'s error.
    pub fn require(
        self,
        flag: Option<String>,
        setting: SecretSetting,
    ) -> anyhow::Result<ConfiguredSecret> {
        self.resolve(flag, setting)
            .ok_or_else(|| anyhow::anyhow!(self.missing(setting)))
    }

    /// [`Self::resolve`] for a secret the run may go without: with none, warns if a
    /// variable used to supply it, or the run would quietly do less than before.
    pub fn resolve_optional(
        self,
        flag: Option<String>,
        setting: SecretSetting,
    ) -> Option<ConfiguredSecret> {
        let secret = self.resolve(flag, setting);
        if secret.is_none() {
            if let Some(hint) = self.retired_hint(setting) {
                warn!("no {}: {hint}", self.what);
            }
        }
        secret
    }

    fn configured(self, setting: SecretSetting) -> [(SecretRung, Option<String>); 3] {
        let named = setting.env.and_then(|name| match env_var(name) {
            Ok(Some(value)) if is_nonblank(&value) => Some(value),
            Ok(_) => {
                warn!(
                    "the variable that {} names is not set, or is blank",
                    self.config_env
                );
                None
            }
            Err(e) => {
                warn!("{} names one that can't be read: {e}", self.config_env);
                None
            }
        });
        let read = |path| {
            let secret = read_file_secret(path);
            if let Err(problem) = &secret {
                warn!("{} names a file that {problem}", self.config_file);
            }
            secret.ok()
        };
        [
            (SecretRung::ConfigInline, setting.inline.map(str::to_owned)),
            (SecretRung::ConfigEnv, named),
            (SecretRung::ConfigFile, setting.file.and_then(read)),
        ]
    }

    /// The first of `candidates` the ladder takes, with the setting it came from.
    fn first_accepted(
        self,
        candidates: impl IntoIterator<Item = (SecretRung, Option<String>)>,
    ) -> Option<ConfiguredSecret> {
        candidates.into_iter().find_map(|(rung, value)| {
            let value = value?.trim().to_owned();
            self.accepts(&value).then(|| ConfiguredSecret {
                value,
                source: self.source(rung),
            })
        })
    }

    /// The secret `setting` gives, if any, without the warnings [`Self::resolve`] gives when
    /// the account is used. One that can't be read ahead of that is an error, as is one in a
    /// file that isn't a regular one, such as a pipe, which may give its contents only once.
    pub fn peek(self, setting: SecretSetting) -> anyhow::Result<Option<String>> {
        let named = setting
            .env
            .map(env_var)
            .transpose()
            .with_context(|| format!("{} names one that can't be read", self.config_env))?
            .flatten();
        if setting.env.is_some() && !named.as_deref().is_some_and(is_nonblank) {
            anyhow::bail!(
                "the variable that {} names is not set, or is blank",
                self.config_env
            );
        }
        let in_file = setting
            .file
            .map(read_regular_file_secret)
            .transpose()
            .map_err(|problem| {
                anyhow::anyhow!("{} names a file that {problem}", self.config_file)
            })?;
        let rungs = [
            (SecretRung::ConfigInline, setting.inline.map(str::to_owned)),
            (SecretRung::ConfigEnv, named),
            (SecretRung::ConfigFile, in_file),
        ];
        Ok(self.first_accepted(rungs).map(|secret| secret.value))
    }
}

pub fn missing_reddit_cookie() -> String {
    format!(
        "missing Reddit cookie (set {}, or pass --no-nsfw --no-titles and disable \
         use_post_date)",
        SecretSpec::REDDIT_COOKIE.settings()
    )
}

/// The Reddit cookie through its ladder, skipping one that configures no session
/// ([`reddit::cookie::is_configured_cookie`]) as a blank one is.
pub fn resolve_reddit_cookie(
    flag: Option<String>,
    account: Option<&RedditAccount>,
) -> Option<ConfiguredSecret> {
    SecretSpec::REDDIT_COOKIE.resolve_optional(
        flag,
        account
            .map(RedditAccount::cookie_setting)
            .unwrap_or_default(),
    )
}

/// The GitHub token through its ladder; none is the missing-token error.
pub fn require_github_token(
    flag: Option<String>,
    account: Option<&GitHubAccount>,
) -> anyhow::Result<ConfiguredSecret> {
    SecretSpec::GITHUB_TOKEN.require(
        flag,
        account
            .map(GitHubAccount::token_setting)
            .unwrap_or_default(),
    )
}

/// An environment variable is set to something other than text.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("the environment variable {0} is not valid UTF-8")]
pub struct NotUnicode(String);

/// An environment variable the run reads: the config path, the hook, or a secret whose
/// `x_env` names it.
pub fn env_var(var: &str) -> Result<Option<String>, NotUnicode> {
    let value = env_var_os(var).map(OsString::into_string).transpose();
    value.map_err(|_value| NotUnicode(var.to_owned()))
}

/// Whether the environment sets `var`, even to nothing or to what isn't text.
pub fn is_set(var: &str) -> bool {
    env_var_os(var).is_some()
}

#[cfg(not(test))]
#[expect(
    clippy::cfg_not_test,
    reason = "tests read the fake environment `FakeSecretEnv` sets, never the developer's real one"
)]
#[expect(
    clippy::disallowed_methods,
    reason = "the one reader of environment variables; tests read a `FakeSecretEnv` instead"
)]
fn env_var_os(var: &str) -> Option<OsString> {
    std::env::var_os(var)
}

#[cfg(test)]
thread_local! {
    static FAKE_SECRET_ENV: std::cell::RefCell<std::collections::HashMap<String, OsString>> =
        std::cell::RefCell::default();
}

/// Tests read the environment only from the fake one a [`FakeSecretEnv`] sets, so a test
/// that builds a job, resolves a secret or picks a hook can't pick up, or depend on, the
/// developer's real environment.
#[cfg(test)]
fn env_var_os(var: &str) -> Option<OsString> {
    FAKE_SECRET_ENV.with(|env| env.borrow().get(var).cloned())
}

/// The first value among the candidates that isn't blank.
pub fn first_nonempty(candidates: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    candidates.into_iter().flatten().find(|s| is_nonblank(s))
}

fn is_nonblank(value: &str) -> bool {
    !value.trim().is_empty()
}

/// How GitHub's tokens start. They are otherwise made of what a variable's name is.
const GITHUB_TOKEN_PREFIXES: [&str; 6] = ["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"];

/// Whether `name` could be an environment variable's, rather than a value or a `$NAME`.
fn is_variable_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !GITHUB_TOKEN_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// The trimmed contents of the file at `path`, or what is wrong with it, to follow "a file
/// that". Only an absolute path is quoted: anything else may be the secret, pasted into the
/// wrong key.
fn read_file_secret(path: &str) -> Result<String, String> {
    let contents = std::fs::read_to_string(path).map_err(|e| {
        if path.starts_with('/') {
            format!("can't be read: {path}: {e}")
        } else {
            format!("can't be read: {e}")
        }
    })?;
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        return Err("is empty".to_owned());
    }
    Ok(trimmed.to_owned())
}

/// [`read_file_secret`], but only of a regular file.
fn read_regular_file_secret(path: &str) -> Result<String, String> {
    if std::fs::metadata(path).is_ok_and(|metadata| !metadata.is_file()) {
        return Err("isn't a regular one".to_owned());
    }
    read_file_secret(path)
}

#[cfg(test)]
/// Sets variables in the environment [`env_var`] shows this test's thread, and removes
/// them on drop, so a setting can't outlive the test whichever thread runs the next one.
#[must_use]
pub struct FakeSecretEnv {
    vars: Vec<String>,
}

#[cfg(test)]
impl FakeSecretEnv {
    pub fn set(vars: &[(&str, &str)]) -> Self {
        Self::set_os(vars.iter().map(|&(var, value)| (var, value.into())))
    }

    /// Sets `var` to `SECRET` and a byte that isn't UTF-8.
    #[cfg(unix)]
    pub fn set_not_unicode(var: &str) -> Self {
        use std::os::unix::ffi::OsStringExt;
        Self::set_os([(var, OsString::from_vec(b"SECRET\xFF".to_vec()))])
    }

    fn set_os<'a>(vars: impl IntoIterator<Item = (&'a str, OsString)>) -> Self {
        let mut names = Vec::new();
        FAKE_SECRET_ENV.with(|env| {
            let mut env = env.borrow_mut();
            for (var, value) in vars {
                env.insert(var.to_owned(), value);
                names.push(var.to_owned());
            }
        });
        Self { vars: names }
    }
}

#[cfg(test)]
impl Drop for FakeSecretEnv {
    fn drop(&mut self) {
        FAKE_SECRET_ENV.with(|env| {
            let mut env = env.borrow_mut();
            for var in &self.vars {
                env.remove(var);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::scratch_dir;

    #[test]
    fn settings_lists_name_every_rung() {
        assert_eq!(
            SecretSpec::REDDIT_COOKIE.settings(),
            "--reddit-cookie, or the config's `cookie`, `cookie_env` or `cookie_file`"
        );
        assert_eq!(
            SecretSpec::PINBOARD_TOKEN.settings(),
            "--pinboard-token, or a `[[pinboard]]` entry's `token`, `token_env` or `token_file`"
        );
    }

    /// The names are spelled out for messages, so each must be the key it stands for.
    #[test]
    fn each_secret_names_the_keys_it_reads() {
        for spec in [
            SecretSpec::PINBOARD_TOKEN,
            SecretSpec::REDDIT_USERNAME,
            SecretSpec::REDDIT_COOKIE,
            SecretSpec::GITHUB_TOKEN,
            SecretSpec::HN_USERNAME,
            SecretSpec::LINKDING_TOKEN,
        ] {
            for (name, suffix) in [
                (spec.config_inline, ""),
                (spec.config_env, "_env"),
                (spec.config_file, "_file"),
            ] {
                assert!(
                    name.ends_with(&format!(" `{}{suffix}`", spec.key)),
                    "{name}"
                );
            }
        }
    }

    /// One still set after an upgrade would otherwise look like a secret gone missing.
    #[test]
    fn a_missing_secret_says_what_to_do_with_a_variable_no_longer_read() {
        for (spec, var, key) in [
            (SecretSpec::PINBOARD_TOKEN, "PINBOARD_TOKEN", "token"),
            (SecretSpec::REDDIT_USERNAME, "REDDIT_USERNAME", "username"),
            (SecretSpec::REDDIT_COOKIE, "REDDIT_COOKIE", "cookie"),
            (SecretSpec::GITHUB_TOKEN, "GITHUB_TOKEN", "token"),
            (SecretSpec::HN_USERNAME, "HN_USERNAME", "username"),
        ] {
            let var_file = format!("{var}_FILE");
            let hint = |vars: &[(&str, &str)], setting| {
                let _env = FakeSecretEnv::set(vars);
                let missing = spec.missing(setting);
                assert!(!missing.contains("SECRET"), "{missing}");
                missing.split_once("; ").map(|(_, hint)| hint.to_owned())
            };
            let unset = SecretSetting::default();
            let use_env =
                format!("${var} is set, but only read if the config says `{key}_env = \"{var}\"`");
            let use_file =
                format!("${var}_FILE is set, but no longer read: give its path as `{key}_file`");

            assert_eq!(hint(&[], unset), None);
            assert_eq!(hint(&[(var, "SECRET")], unset), Some(use_env));
            for vars in [
                &[(var_file.as_str(), "/run/x")][..],
                &[(var_file.as_str(), "/run/x"), (var, " ")],
            ] {
                assert_eq!(hint(vars, unset), Some(use_file.clone()), "{vars:?}");
            }
            let set_but_broken = SecretSetting {
                file: Some("/nonexistent"),
                ..Default::default()
            };
            assert_eq!(hint(&[(var, "SECRET")], set_but_broken), None);
        }
    }

    /// The cookie is optional to `sync`, which would otherwise go on without it unsaid.
    #[tokio::test]
    async fn an_optional_secret_warns_when_its_old_variable_is_still_set() {
        let resolve = async || {
            let (cookie, logs) = crate::test_support::capturing_logs(async {
                let account = RedditAccount {
                    name: Some("alt".into()),
                    ..Default::default()
                };
                resolve_reddit_cookie(None, Some(&account))
            })
            .await;
            assert!(cookie.is_none());
            logs
        };
        assert_eq!(resolve().await, Vec::<String>::new());
        let _env = FakeSecretEnv::set(&[("REDDIT_COOKIE", "reddit_session=x")]);
        assert_eq!(
            resolve().await,
            [
                "WARN no Reddit cookie: $REDDIT_COOKIE is set, but only read if the config says \
              `cookie_env = \"REDDIT_COOKIE\"`"
            ]
        );
    }

    #[test]
    fn first_nonempty_prefers_earlier_nonempty_candidates() {
        assert_eq!(
            first_nonempty([Some("a".into()), Some("b".into())]),
            Some("a".into())
        );
        assert_eq!(
            first_nonempty([None, Some(String::new()), Some("b".into())]),
            Some("b".into())
        );
        assert_eq!(first_nonempty([None, Some(String::new())]), None);
        assert_eq!(
            first_nonempty([Some(" \n".into()), Some("b".into())]),
            Some("b".into())
        );
    }

    fn first_cookie_on(ladder: [Option<&str>; 4]) -> Option<(String, &'static str)> {
        SecretSpec::REDDIT_COOKIE
            .first_accepted(
                SecretRung::ALL
                    .into_iter()
                    .zip(ladder.map(|v| v.map(String::from))),
            )
            .map(|cookie| (cookie.value, cookie.source))
    }

    #[test]
    fn reddit_cookie_skips_candidates_that_set_no_session() {
        assert_eq!(
            first_cookie_on([
                Some("reddit_session="),
                Some("=;"),
                Some("a=1; reddit_session="),
                Some("abc"),
            ]),
            Some(("abc".into(), "the config's `cookie_file`"))
        );
        assert_eq!(
            first_cookie_on([Some("reddit_session="), Some("\"\""), None, None]),
            None
        );
    }

    #[test]
    fn each_way_of_setting_a_secret_reads_its_own_place_under_the_flag() {
        let dir = scratch_dir("secret-ladder");
        let file = dir.path().join("token");
        std::fs::write(&file, "from-file\n").unwrap();
        let _env = FakeSecretEnv::set(&[("WORK_TOKEN", "from-env")]);
        let settings = [
            SecretSetting {
                inline: Some("inline"),
                ..Default::default()
            },
            SecretSetting {
                env: Some("WORK_TOKEN"),
                ..Default::default()
            },
            SecretSetting {
                file: file.to_str(),
                ..Default::default()
            },
        ];
        let resolved = |flag: Option<&str>, setting| {
            let token = SecretSpec::GITHUB_TOKEN.require(flag.map(String::from), setting);
            let token = token.expect("resolves");
            (token.value, token.source)
        };
        assert_eq!(
            settings.map(|setting| resolved(None, setting)),
            [
                ("inline".into(), "the config's `token`"),
                ("from-env".into(), "the config's `token_env`"),
                ("from-file".into(), "the config's `token_file`"),
            ]
        );
        for setting in settings {
            assert_eq!(
                resolved(Some("flag"), setting),
                ("flag".into(), "--github-token")
            );
        }
    }

    /// Named without quoting the name, which may be a secret pasted into the wrong key.
    #[tokio::test]
    async fn a_variable_or_file_that_is_not_there_is_warned_about() {
        let warned = async |setting: SecretSetting<'_>| {
            let (token, logs) = crate::test_support::capturing_logs(async {
                SecretSpec::GITHUB_TOKEN.resolve(None, setting)
            })
            .await;
            assert!(token.is_none());
            logs.join("\n")
        };
        let _env = FakeSecretEnv::set(&[("BLANK", " ")]);
        for name in ["SECRET", "BLANK"] {
            assert_eq!(
                warned(SecretSetting {
                    env: Some(name),
                    ..Default::default()
                })
                .await,
                "WARN the variable that the config's `token_env` names is not set, or is blank"
            );
        }
        let misplaced = warned(SecretSetting {
            file: Some("user:SECRET"),
            ..Default::default()
        })
        .await;
        assert!(
            misplaced
                .starts_with("WARN the config's `token_file` names a file that can't be read: "),
            "{misplaced}"
        );
        let dir = scratch_dir("unreadable-secret");
        let absent = dir.path().join("absent");
        let warning = warned(SecretSetting {
            file: absent.to_str(),
            ..Default::default()
        })
        .await;
        let unreadable = format!(
            "WARN the config's `token_file` names a file that can't be read: {}: ",
            absent.display()
        );
        assert!(warning.starts_with(&unreadable), "{warning}");
        let blank = dir.path().join("blank");
        std::fs::write(&blank, " \n").unwrap();
        assert_eq!(
            warned(SecretSetting {
                file: blank.to_str(),
                ..Default::default()
            })
            .await,
            "WARN the config's `token_file` names a file that is empty"
        );
    }

    /// It is set, so it must not be taken for one that isn't.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_variable_that_is_not_text_is_named_without_its_value() {
        let _env = FakeSecretEnv::set_not_unicode("GITHUB_TOKEN");
        let problem = "the environment variable GITHUB_TOKEN is not valid UTF-8";
        assert!(is_set("GITHUB_TOKEN") && !is_set("REDDIT_COOKIE"));
        assert_eq!(env_var("GITHUB_TOKEN").unwrap_err().to_string(), problem);

        let setting = SecretSetting {
            env: Some("GITHUB_TOKEN"),
            ..Default::default()
        };
        let (token, logs) = crate::test_support::capturing_logs(async {
            SecretSpec::GITHUB_TOKEN.resolve(None, setting)
        })
        .await;
        assert!(token.is_none());
        assert_eq!(
            logs,
            [format!(
                "WARN the config's `token_env` names one that can't be read: {problem}"
            )]
        );

        let missing = SecretSpec::GITHUB_TOKEN.missing(SecretSetting::default());
        assert!(
            missing.contains("$GITHUB_TOKEN is set, but only read if"),
            "{missing}"
        );
        assert!(!missing.contains("SECRET"), "{missing}");
    }

    #[tokio::test]
    async fn a_flag_leaves_the_configs_setting_unread() {
        let setting = SecretSetting {
            env: Some("UNSET"),
            ..Default::default()
        };
        let (token, logs) = crate::test_support::capturing_logs(async {
            SecretSpec::GITHUB_TOKEN.resolve(Some("flag".into()), setting)
        })
        .await;
        assert_eq!(token.map(|token| token.value).as_deref(), Some("flag"));
        assert_eq!(logs, Vec::<String>::new());
    }

    /// A pasted value often carries a newline or a stray space; every rung drops it,
    /// so the value sent is the one configured.
    #[test]
    fn every_rung_takes_its_value_trimmed() {
        let _env = FakeSecretEnv::set(&[("WORK_TOKEN", " from-env\n")]);
        let named = GitHubAccount {
            token_env: Some("WORK_TOKEN".into()),
            ..Default::default()
        };
        let value = |token: anyhow::Result<ConfiguredSecret>| token.ok().map(|token| token.value);
        assert_eq!(
            value(require_github_token(Some("\tfrom-flag \n".into()), None)).as_deref(),
            Some("from-flag")
        );
        assert_eq!(
            value(require_github_token(None, Some(&named))).as_deref(),
            Some("from-env")
        );
        let account = GitHubAccount {
            token: Some(" inline\r\n".into()),
            ..Default::default()
        };
        assert_eq!(
            value(require_github_token(None, Some(&account))).as_deref(),
            Some("inline")
        );
        assert_eq!(
            first_cookie_on([Some(" reddit_session=abc\n"), None, None, None]),
            Some(("reddit_session=abc".into(), "--reddit-cookie"))
        );
    }

    #[test]
    fn reddit_cookie_names_the_setting_it_came_from() {
        assert_eq!(
            first_cookie_on([Some("abc"), Some("reddit_session=x"), None, None]),
            Some(("abc".into(), "--reddit-cookie"))
        );
    }

    #[test]
    fn github_token_names_the_setting_it_came_from() {
        let ladder = [None, Some(" \n".to_owned()), None, Some("tok".into())];
        let from_file = SecretSpec::GITHUB_TOKEN
            .first_accepted(SecretRung::ALL.into_iter().zip(ladder))
            .unwrap();
        assert_eq!(
            (from_file.value.as_str(), from_file.source),
            ("tok", "the config's `token_file`")
        );
    }
}
