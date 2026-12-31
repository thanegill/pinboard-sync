//! The `--config` TOML's typed schema: the hook, and an array of accounts per source and
//! per destination, whose secrets sit inline, in the variable a `*_env` key names or in the
//! file a `*_file` key does, and resolve in `secrets`. Every field is optional, so an empty
//! config means the defaults.

use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroUsize;
use std::str::FromStr;

use anyhow::{anyhow, bail, Result};
use clap::ValueEnum;
use serde::Deserialize;

use crate::destination::Destination;
use crate::github::gists::{GistConfig, GistPostDate};
use crate::github::GitHubConfig;
use crate::hackernews::HackerNewsConfig;
use crate::import::mapping::{check_new_tag, ImportSettings, Mapping};
use crate::reddit::model::{MediaType, RedditConfig};
use crate::secrets::{SecretSetting, SecretSpec};
use crate::settings::SourceTiers;

/// The parsed config file.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub hooks: Hooks,
    #[serde(default, deserialize_with = "pinboard_entries")]
    pub pinboard: Vec<PinboardAccount>,
    #[serde(default)]
    pub linkding: Vec<LinkdingAccount>,
    #[serde(default)]
    pub backup: BackupConfig,
    /// What every account of one source, or every entry of one destination, falls back to.
    #[serde(default)]
    pub defaults: Defaults,
    #[serde(default)]
    pub reddit: Vec<RedditAccount>,
    #[serde(default)]
    pub github: Vec<GitHubAccount>,
    #[serde(default)]
    pub hackernews: Vec<HackerNewsAccount>,
}

/// `[defaults.<source>]` and `[defaults.<destination>]`, each under its accounts' own
/// settings; [`crate::settings`] has the order between them.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Defaults {
    #[serde(default)]
    pub reddit: SourceDefaults,
    #[serde(default)]
    pub github: GitHubDefaults,
    #[serde(default)]
    pub hackernews: SourceDefaults,
    #[serde(default)]
    pub pinboard: PinboardDefaults,
    #[serde(default)]
    pub linkding: LinkdingDefaults,
}

/// The settings a source and a destination can both set, as one tier holds them; `None`
/// falls through to the next.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteSettings {
    pub toread: Option<bool>,
    pub public: Option<bool>,
    pub limit: Option<SyncLimit>,
    pub use_post_date: Option<bool>,
    pub post_date_max_age_days: Option<u64>,
    pub cleanup_stale_to_now: Option<bool>,
}

/// A destination's `override`: settings that beat every source's own, and per source ones
/// that beat those.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DestinationOverride {
    pub toread: Option<bool>,
    pub public: Option<bool>,
    pub limit: Option<SyncLimit>,
    pub use_post_date: Option<bool>,
    pub post_date_max_age_days: Option<u64>,
    pub cleanup_stale_to_now: Option<bool>,
    #[serde(default)]
    pub reddit: WriteSettings,
    #[serde(default)]
    pub github: WriteSettings,
    #[serde(default)]
    pub hackernews: WriteSettings,
}

/// The overridable settings of one source; `None` falls through to the destination's.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceDefaults {
    pub toread: Option<bool>,
    pub public: Option<bool>,
    pub limit: Option<SyncLimit>,
    pub on_auth_failure: Option<String>,
    pub use_post_date: Option<bool>,
    pub post_date_max_age_days: Option<u64>,
    pub cleanup_stale_to_now: Option<bool>,
}

/// `[defaults.github]`: the [`SourceDefaults`] every source has, plus GitHub's own.
#[derive(Debug, Default, Deserialize)]
#[serde(from = "GitHubDefaultsTable")]
pub struct GitHubDefaults {
    pub common: SourceDefaults,
    pub gist_post_date: Option<GistPostDate>,
}

/// `[defaults.github]` as written: [`SourceDefaults`]' keys spelled out beside GitHub's
/// own, since `#[serde(flatten)]` can't be combined with `deny_unknown_fields`.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct GitHubDefaultsTable {
    toread: Option<bool>,
    public: Option<bool>,
    limit: Option<SyncLimit>,
    on_auth_failure: Option<String>,
    use_post_date: Option<bool>,
    post_date_max_age_days: Option<u64>,
    cleanup_stale_to_now: Option<bool>,
    gist_post_date: Option<GistPostDate>,
}

impl From<GitHubDefaultsTable> for GitHubDefaults {
    fn from(table: GitHubDefaultsTable) -> Self {
        let GitHubDefaultsTable {
            toread,
            public,
            limit,
            on_auth_failure,
            use_post_date,
            post_date_max_age_days,
            cleanup_stale_to_now,
            gist_post_date,
        } = table;
        Self {
            common: SourceDefaults {
                toread,
                public,
                limit,
                on_auth_failure,
                use_post_date,
                post_date_max_age_days,
                cleanup_stale_to_now,
            },
            gist_post_date,
        }
    }
}

/// `backup` output settings. The directory lives in the config because the NixOS timer
/// runs a bare `backup --all` with nowhere to put a flag.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupConfig {
    /// The snapshot directory, overwritten in place; unset, `--out` is required.
    pub directory: Option<String>,
}

/// Cross-cutting hooks.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hooks {
    /// Shell command run on a re-auth failure.
    pub on_auth_failure: Option<String>,
}

/// One Pinboard account to write to: its token, and what sources leave unset.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinboardAccount {
    pub name: Option<String>,
    pub token: Option<String>,
    pub token_env: Option<String>,
    pub token_file: Option<String>,
    /// Seconds to pause between writes and deletes (default 3, what Pinboard asks for).
    pub rate_limit_secs: Option<u64>,
    /// Write bookmarks public (default private).
    pub public: Option<bool>,
    /// Mark new bookmarks to-read (default false).
    pub toread: Option<bool>,
    /// The [`SyncLimit`]; unset is `auto`.
    pub limit: Option<SyncLimit>,
    /// Date a bookmark by the source post date (default false).
    pub use_post_date: Option<bool>,
    /// With `use_post_date`, backdate only posts at most this many days old (unset,
    /// [`DEFAULT_MAX_AGE_DAYS`]); older ones are dated now (sync) or kept (cleanup).
    pub post_date_max_age_days: Option<u64>,
    /// With `use_post_date`, whether `cleanup` re-dates posts older than the cap to now
    /// (default false, which keeps cleanup idempotent).
    pub cleanup_stale_to_now: Option<bool>,
    /// Let `cleanup` merge bookmarks that end up at one URL, which deletes all but one
    /// (default false: it reports them and leaves them alone).
    pub merge_duplicates: Option<bool>,
    #[serde(default, rename = "override")]
    pub overrides: DestinationOverride,
}

/// One user of a linkding server to write to: its token, how to write, and what sources
/// leave unset.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkdingAccount {
    pub name: Option<String>,
    /// The server's address, such as `https://links.example.com`.
    pub url: String,
    pub token: Option<String>,
    pub token_env: Option<String>,
    pub token_file: Option<String>,
    pub note_field: Option<NoteField>,
    pub quote_style: Option<QuoteStyle>,
    /// Let linkding save a copy of each new bookmark's page, if the user's own settings
    /// have it do so (default false).
    pub page_copies: Option<bool>,
    /// Write bookmarks shared with the server's other users (default false).
    pub public: Option<bool>,
    /// Mark new bookmarks unread (default false).
    pub toread: Option<bool>,
    /// The [`SyncLimit`]; unset is `auto`.
    pub limit: Option<SyncLimit>,
    /// Date a bookmark by the source post date (default false).
    pub use_post_date: Option<bool>,
    pub post_date_max_age_days: Option<u64>,
    /// With `use_post_date`, whether `cleanup` re-dates posts older than the cap to now
    /// (default false, which keeps cleanup idempotent).
    pub cleanup_stale_to_now: Option<bool>,
    /// Let `cleanup` merge bookmarks that end up at one URL, which deletes all but one
    /// (default false: it reports them and leaves them alone).
    pub merge_duplicates: Option<bool>,
    #[serde(default, rename = "override")]
    pub overrides: DestinationOverride,
    /// What `import` does with each field.
    #[serde(default)]
    pub import: ImportSettings,
}

/// `[defaults.linkding]`: what every `[[linkding]]` entry falls back to.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkdingDefaults {
    pub note_field: Option<NoteField>,
    pub quote_style: Option<QuoteStyle>,
    pub page_copies: Option<bool>,
    pub public: Option<bool>,
    pub toread: Option<bool>,
    pub limit: Option<SyncLimit>,
    pub use_post_date: Option<bool>,
    pub post_date_max_age_days: Option<u64>,
    pub cleanup_stale_to_now: Option<bool>,
    pub merge_duplicates: Option<bool>,
    #[serde(default)]
    pub import: ImportSettings,
}

/// The linkding field a bookmark's note goes in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NoteField {
    /// Rendered as Markdown.
    #[default]
    Notes,
    /// Shown as plain text under the title.
    Description,
}

/// The linkding field an imported note goes in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum NoteTarget {
    Notes,
    Description,
    Both,
}

impl From<NoteField> for NoteTarget {
    fn from(field: NoteField) -> Self {
        match field {
            NoteField::Notes => Self::Notes,
            NoteField::Description => Self::Description,
        }
    }
}

/// How a note marks quoted text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuoteStyle {
    /// `> ` before each line.
    #[default]
    Markdown,
    /// A `<blockquote>`, as on Pinboard.
    Html,
}

/// `[defaults.pinboard]`: what every `[[pinboard]]` entry, or the implicit CLI one,
/// falls back to.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinboardDefaults {
    pub rate_limit_secs: Option<u64>,
    pub public: Option<bool>,
    pub toread: Option<bool>,
    pub limit: Option<SyncLimit>,
    pub use_post_date: Option<bool>,
    pub post_date_max_age_days: Option<u64>,
    pub cleanup_stale_to_now: Option<bool>,
    pub merge_duplicates: Option<bool>,
}

/// The `[[pinboard]]` entries, refusing the single `[pinboard]` table they replaced with
/// how to rewrite it, which serde's "expected a sequence" wouldn't say.
fn pinboard_entries<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<PinboardAccount>, D::Error> {
    struct EntriesVisitor;

    impl<'de> serde::de::Visitor<'de> for EntriesVisitor {
        type Value = Vec<PinboardAccount>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("an array of `[[pinboard]]` entries")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
            Deserialize::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, _: A) -> Result<Self::Value, A::Error> {
            Err(serde::de::Error::custom(
                "`[pinboard]` is now a list, one entry per account: write `[[pinboard]]`",
            ))
        }
    }

    deserializer.deserialize_any(EntriesVisitor)
}

/// The backdate window in days when no tier sets `post_date_max_age_days`.
pub const DEFAULT_MAX_AGE_DAYS: u64 = 30;

/// How much one `sync` run writes and reads (`limit`, `--limit`): `auto`, `all` or a
/// positive number; `0` is refused rather than mapped to either word.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SyncLimit {
    /// No write cap; a source may stop paging once it reaches items already synced.
    #[default]
    Auto,
    /// No write cap, and every page of the source is read.
    All,
    /// Write at most this many new bookmarks, reading every page: the ones a capped run
    /// leaves unwritten sit behind pages that already look synced.
    Max(NonZeroUsize),
}

/// The error for a malformed `limit`, naming the field, never the value: it could be a
/// credential pasted into the wrong key.
const SYNC_LIMIT_EXPECTED: &str = "`limit` must be `auto` (no cap; stop paging once \
     caught up), `all` (no cap; read every page) or a positive number of bookmarks";

impl SyncLimit {
    #[expect(
        clippy::disallowed_methods,
        reason = "a count that is out of range is the error below, which must not quote it"
    )]
    fn from_count<E: serde::de::Error>(count: impl TryInto<usize>) -> Result<Self, E> {
        count
            .try_into()
            .ok()
            .and_then(NonZeroUsize::new)
            .map(Self::Max)
            .ok_or_else(|| E::custom(SYNC_LIMIT_EXPECTED))
    }

    /// The cap on new bookmarks written, if any.
    pub const fn write_cap(self) -> Option<NonZeroUsize> {
        match self {
            Self::Max(cap) => Some(cap),
            Self::Auto | Self::All => None,
        }
    }
}

impl FromStr for SyncLimit {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim() {
            "auto" => Ok(Self::Auto),
            "all" => Ok(Self::All),
            #[expect(
                clippy::map_err_ignore,
                reason = "the accepted values say more than why a number didn't parse"
            )]
            count => count
                .parse::<NonZeroUsize>()
                .map(Self::Max)
                .map_err(|_| SYNC_LIMIT_EXPECTED.to_owned()),
        }
    }
}

impl<'de> Deserialize<'de> for SyncLimit {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SyncLimitVisitor;

        impl serde::de::Visitor<'_> for SyncLimitVisitor {
            type Value = SyncLimit;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("`limit` as `auto`, `all` or a positive number of bookmarks")
            }

            fn visit_u64<E: serde::de::Error>(self, count: u64) -> Result<SyncLimit, E> {
                SyncLimit::from_count(count)
            }

            fn visit_i64<E: serde::de::Error>(self, count: i64) -> Result<SyncLimit, E> {
                SyncLimit::from_count(count)
            }

            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<SyncLimit, E> {
                Err(E::custom(SYNC_LIMIT_EXPECTED))
            }

            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<SyncLimit, E> {
                text.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_any(SyncLimitVisitor)
    }
}

/// One Reddit account: whose saves to read, the cookie, and the domain and tags.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedditAccount {
    pub name: Option<String>,
    pub username: Option<String>,
    pub username_env: Option<String>,
    pub username_file: Option<String>,
    pub cookie: Option<String>,
    pub cookie_env: Option<String>,
    pub cookie_file: Option<String>,
    pub on_auth_failure: Option<String>,
    pub limit: Option<SyncLimit>,
    /// Mark this account's new bookmarks to-read.
    pub toread: Option<bool>,
    /// Write this account's new bookmarks public.
    pub public: Option<bool>,
    pub use_post_date: Option<bool>,
    pub post_date_max_age_days: Option<u64>,
    pub cleanup_stale_to_now: Option<bool>,
    // Non-secret tag/domain config (`tag_*`), each defaulting in
    // `From<&RedditAccount> for RedditConfig`.
    pub reddit_domain: Option<String>,
    pub tag_subreddit_prefix: Option<String>,
    pub tag_comment: Option<String>,
    pub tag_nsfw: Option<String>,
    pub tag_author_prefix: Option<String>,
    pub tag_flair_prefix: Option<String>,
    pub tag_media_prefix: Option<String>,
    pub tag_media_types: Option<Vec<String>>,
    /// Tags applied to every bookmark (default `["reddit"]`); a full override.
    pub tags: Option<Vec<String>>,
}

impl Config {
    /// Whether any account of any source is configured.
    pub const fn has_accounts(&self) -> bool {
        !(self.reddit.is_empty() && self.github.is_empty() && self.hackernews.is_empty())
    }

    /// Every configured Reddit account's `reddit_domain`, defaults included.
    pub fn reddit_domains(&self) -> Vec<String> {
        self.reddit
            .iter()
            .map(|account| RedditConfig::from(account).domain)
            .collect()
    }

    /// Parse and [validate](Self::validate) a config.
    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text)
            .map_err(|e| anyhow!("parsing config: {}", describe_toml_error(e, text)))?;
        config.validate()?;
        Ok(config)
    }

    /// Reject what parses but can't be used: a blank `backup.directory`, a hook for
    /// HackerNews, two accounts of a source, or two destinations, sharing a name or backup
    /// file, a blank destination name, dating settings that re-date on every cleanup (for the
    /// implicit account too), a secret set more than one way, a malformed `reddit_domain`,
    /// and a tag with whitespace or a comma, which would silently corrupt every bookmark it
    /// tags, or over linkding's limit.
    fn validate(&self) -> Result<()> {
        const NAME_OR_USERNAME: &str = "`name` (or, with no `name`, `username`)";
        if self
            .backup
            .directory
            .as_deref()
            .is_some_and(|dir| dir.trim().is_empty())
        {
            bail!("backup.directory must not be empty");
        }
        if self.defaults.hackernews.on_auth_failure.is_some() {
            bail!(
                "config: `defaults.hackernews.on_auth_failure` would never run, since HackerNews \
                 needs no login; remove it"
            );
        }
        check_unique_names(&self.reddit)?;
        check_distinct_slugs(&self.reddit, NAME_OR_USERNAME)?;
        check_unique_names(&self.github)?;
        check_distinct_slugs(&self.github, "`name`")?;
        check_stream_stems(
            GitHubAccount::SOURCE,
            self.github.iter().map(|a| source_backup_stem(Some(a))),
            crate::github::GISTS_STREAM,
            "starred gists",
        )?;
        check_unique_names(&self.hackernews)?;
        check_distinct_slugs(&self.hackernews, NAME_OR_USERNAME)?;
        self.check_secret_settings()?;
        self.check_destination_names()?;
        // By itself, so that a mistake in it is named once, and with no entry to use it.
        LinkdingAccount::default()
            .import_mapping(&ImportSettings::default(), &self.defaults.linkding)
            .map_err(|problem| anyhow!("config: `defaults.linkding.import`: {problem}"))?;
        for (index, entry) in self.linkding.iter().enumerate() {
            crate::linkding::parse_server_url(&entry.url)
                .map_err(|problem| anyhow!("config: `linkding[{index}].url` {problem}"))?;
            entry
                .import_mapping(&ImportSettings::default(), &self.defaults.linkding)
                .map_err(|problem| anyhow!("config: `linkding[{index}].import`: {problem}"))?;
        }
        self.check_stale_to_now_cap(&self.reddit)?;
        self.check_stale_to_now_cap(&self.github)?;
        self.check_stale_to_now_cap(&self.hackernews)?;

        for (index, account) in self.reddit.iter().enumerate() {
            let at = |field: &str| format!("{}[{index}].{field}", RedditAccount::SOURCE);
            check_domain(&at("reddit_domain"), account.reddit_domain.as_deref())?;
            self.check_tags(&at("tags"), account.tags.as_deref())?;
            self.check_tag(
                &at("tag_subreddit_prefix"),
                account.tag_subreddit_prefix.as_deref(),
            )?;
            self.check_tag(&at("tag_comment"), account.tag_comment.as_deref())?;
            self.check_tag(&at("tag_nsfw"), account.tag_nsfw.as_deref())?;
            self.check_tag(
                &at("tag_author_prefix"),
                account.tag_author_prefix.as_deref(),
            )?;
            self.check_tag(&at("tag_flair_prefix"), account.tag_flair_prefix.as_deref())?;
            self.check_tag(&at("tag_media_prefix"), account.tag_media_prefix.as_deref())?;
            for (n, media_type) in account.tag_media_types.iter().flatten().enumerate() {
                let known = MediaType::ALL.map(MediaType::as_str);
                if !known.contains(&media_type.as_str()) {
                    let known = known.map(|known| format!("`{known}`")).join(" or ");
                    bail!("config: `{}[{n}]` must be {known}", at("tag_media_types"));
                }
            }
        }
        for (index, account) in self.github.iter().enumerate() {
            let at = |field: &str| format!("{}[{index}].{field}", GitHubAccount::SOURCE);
            self.check_tags(&at("tags"), account.tags.as_deref())?;
            self.check_tag(&at("tag_lang_prefix"), account.tag_lang_prefix.as_deref())?;
            self.check_tag(
                &at("tag_author_prefix"),
                account.tag_author_prefix.as_deref(),
            )?;
            self.check_tags(&at("gist_tags"), account.gist_tags.as_deref())?;
            self.check_tag(
                &at("gist_tag_lang_prefix"),
                account.gist_tag_lang_prefix.as_deref(),
            )?;
            self.check_tag(
                &at("gist_tag_author_prefix"),
                account.gist_tag_author_prefix.as_deref(),
            )?;
        }
        for (index, account) in self.hackernews.iter().enumerate() {
            let at = |field: &str| format!("{}[{index}].{field}", HackerNewsAccount::SOURCE);
            self.check_tags(&at("tags"), account.tags.as_deref())?;
            self.check_tag(&at("tag_comment"), account.tag_comment.as_deref())?;
            self.check_tag(
                &at("tag_author_prefix"),
                account.tag_author_prefix.as_deref(),
            )?;
            self.check_tag(
                &at("tag_special_prefix"),
                account.tag_special_prefix.as_deref(),
            )?;
            self.check_tag(&at("tag_link"), account.tag_link.as_deref())?;
        }
        Ok(())
    }

    /// Error if an optional tag or prefix in config `field` is one a destination can't store.
    /// linkding would hold one over its limit cut, by which no cleanup knows its bookmarks.
    fn check_tag(&self, field: &str, value: Option<&str>) -> Result<()> {
        let check = if self.linkding.is_empty() {
            check_taggable
        } else {
            check_new_tag
        };
        value.map_or(Ok(()), |tag| check(&format!("config: `{field}`"), tag))
    }

    /// [`Self::check_tag`] for each tag in the config list `field`.
    fn check_tags(&self, field: &str, values: Option<&[String]>) -> Result<()> {
        for (index, tag) in values.unwrap_or_default().iter().enumerate() {
            self.check_tag(&format!("{field}[{index}]"), Some(tag))?;
        }
        Ok(())
    }

    /// Error if any secret is set more than one way, or names no variable.
    fn check_secret_settings(&self) -> Result<()> {
        for (index, entry) in self.pinboard.iter().enumerate() {
            let at = format!("pinboard[{index}]");
            SecretSpec::PINBOARD_TOKEN.check(&at, entry.token_setting())?;
        }
        for (index, entry) in self.linkding.iter().enumerate() {
            let at = format!("linkding[{index}]");
            SecretSpec::LINKDING_TOKEN.check(&at, entry.token_setting())?;
        }
        for (index, account) in self.reddit.iter().enumerate() {
            let at = format!("{}[{index}]", RedditAccount::SOURCE);
            SecretSpec::REDDIT_USERNAME.check(&at, account.username_setting())?;
            SecretSpec::REDDIT_COOKIE.check(&at, account.cookie_setting())?;
        }
        for (index, account) in self.github.iter().enumerate() {
            let at = format!("{}[{index}]", GitHubAccount::SOURCE);
            SecretSpec::GITHUB_TOKEN.check(&at, account.token_setting())?;
        }
        for (index, account) in self.hackernews.iter().enumerate() {
            let at = format!("{}[{index}]", HackerNewsAccount::SOURCE);
            SecretSpec::HN_USERNAME.check(&at, account.username_setting())?;
        }
        Ok(())
    }

    /// Every destination with where the config sets it, such as `pinboard[0]`.
    fn destinations_by_path(&self) -> Vec<(String, Destination<'_>)> {
        let mut seen = HashMap::new();
        Destination::all(self)
            .into_iter()
            .map(|destination| {
                let kind = destination.kind();
                let index = seen.entry(kind).or_insert(0);
                let at = format!("{kind}[{index}]");
                *index += 1;
                (at, destination)
            })
            .collect()
    }

    /// Error if two destinations answer to one name or would back up to the same files. An
    /// entry with no `name` goes by its kind, so only one of each can do without. Names are
    /// unique across the kinds, since one `--destination` picks from them all.
    fn check_destination_names(&self) -> Result<()> {
        let mut first_with_slug = HashMap::new();
        for (at, destination) in self.destinations_by_path() {
            let name = destination.name();
            if name.trim().is_empty() {
                bail!("config: {at}.name must not be empty");
            }
            let slug = crate::backup::slug(Some(name));
            if let Some(first) = first_with_slug.insert(slug, at.clone()) {
                bail!(
                    "config: {first} and {at} have the same name, or names that make the same \
                     backup file name (an entry with no `name` is `pinboard` or `linkding`); \
                     give one of them a distinct `name`"
                );
            }
        }
        check_stream_stems(
            LinkdingAccount::KIND,
            self.linkding.iter().map(LinkdingAccount::backup_stem),
            crate::linkding::ARCHIVED_STREAM,
            "archived bookmarks",
        )
    }

    /// Error if an account's dating settings, resolved through the tiers for any destination,
    /// pair a zero age cap, under which every bookmark is stale, with
    /// `cleanup_stale_to_now`, so cleanup would re-date every bookmark on every run.
    /// With no accounts, the implicit CLI account is checked.
    fn check_stale_to_now_cap<T: Account>(&self, accounts: &[T]) -> Result<()> {
        let source = T::SOURCE;
        let destinations = self.destinations_by_path();
        let check = |account: Option<&T>, scope: String| {
            let tiers = SourceTiers::new(WriteSettings::default(), account, self);
            for (at, destination) in &destinations {
                let scope = if destinations.len() > 1 {
                    format!("config: {scope} on {at}")
                } else {
                    format!("config: {scope}")
                };
                tiers
                    .on(&destination.tiers())
                    .dates()
                    .check_redating(&scope)?;
            }
            Ok(())
        };
        if accounts.is_empty() {
            return check(None, format!("{source} (implicit CLI account)"));
        }
        for (index, account) in accounts.iter().enumerate() {
            check(Some(account), format!("{source}[{index}]"))?;
        }
        Ok(())
    }
}

/// Where and what a TOML error is, never the source text around it. toml's own
/// `Display` quotes the offending line, which may hold an inline `token` or `cookie`.
/// Without its input it prints only the message and key path, whose one part that isn't a
/// setting's is a tag `rename_tags` renames.
fn describe_toml_error(mut error: toml::de::Error, text: &str) -> String {
    const TAGS_BY_NAME: &str = ".rename_tags.";
    error.set_input(None);
    let message = error.message();
    let shown = error.to_string();
    let key = shown.strip_prefix(message).unwrap_or_default();
    let key = key.split_once(TAGS_BY_NAME).map_or_else(
        || key.to_owned(),
        |(table, _)| format!("{table}{}`", TAGS_BY_NAME.trim_end_matches('.')),
    );
    let described = format!("{}{key}", without_unexpected_value(message));
    let described = described.trim_end().replace('\n', "; ");
    let Some(span) = error.span() else {
        return described;
    };
    let (line, column) = line_and_column(text, span.start);
    format!("line {line}, column {column}: {described}")
}

/// Drop the value serde quotes in a type mismatch (`invalid type: string "...",
/// expected usize`) or for a word that isn't one of a setting's (`unknown variant ...`): a
/// secret pasted under the wrong key would land there.
fn without_unexpected_value(message: &str) -> String {
    const UNKNOWN_VARIANT: &str = "unknown variant";
    if message.starts_with(UNKNOWN_VARIANT) {
        let accepted = message
            .rfind(", expected ")
            .map_or("", |at| message.split_at(at).1);
        return format!("{UNKNOWN_VARIANT}{accepted}");
    }
    for prefix in ["invalid type: ", "invalid value: "] {
        let Some(rest) = message.strip_prefix(prefix) else {
            continue;
        };
        let (unexpected, expected) = rest
            .rfind(", expected ")
            .map_or((rest, ""), |at| rest.split_at(at));
        #[expect(clippy::string_slice, reason = "`at` is where `find` matched")]
        let kind = [" `", " \""]
            .iter()
            .filter_map(|quote| unexpected.find(quote))
            .min()
            .map_or(unexpected, |at| &unexpected[..at]);
        return format!("{prefix}{kind}{expected}");
    }
    message.to_owned()
}

/// The 1-based line and character column of byte `offset` in `text`.
#[expect(
    clippy::string_slice,
    reason = "both cuts are char boundaries: a floored offset, and just past a `\\n`"
)]
fn line_and_column(text: &str, offset: usize) -> (usize, usize) {
    let before = &text[..text.floor_char_boundary(offset)];
    let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
    let line = before.matches('\n').count() + 1;
    let column = before[line_start..].chars().count() + 1;
    (line, column)
}

/// Error if a tag or prefix holds whitespace or a comma, which Pinboard splits on or
/// forbids. The error names `setting`, never the value, which may be a credential pasted
/// into the wrong key.
pub fn check_taggable(setting: &str, value: &str) -> Result<()> {
    if value.chars().any(char::is_whitespace) {
        bail!("{setting} must not contain whitespace");
    }
    if value.contains(',') {
        bail!("{setting} must not contain a comma");
    }
    Ok(())
}

/// Error if two accounts' [`Account::account_name`]s [`slug`] alike (`a.b` and `a/b`,
/// `Alice` and `alice`, or none and `default`), so every `backup --all` would fail in
/// `check_stem_collisions`. `remedy` names the fields to change; the error names positions,
/// never the names.
///
/// [`slug`]: crate::backup::slug
fn check_distinct_slugs<T: Account>(accounts: &[T], remedy: &str) -> Result<()> {
    let source = T::SOURCE;
    let mut first_with_slug = HashMap::new();
    for (index, account) in accounts.iter().enumerate() {
        let slug = crate::backup::slug(account.account_name());
        let Some(first) = first_with_slug.get(&slug) else {
            first_with_slug.insert(slug, index);
            continue;
        };
        if slug == "default" {
            bail!(
                "config: {source}[{first}] and {source}[{index}] would both back up as \
                 `{source}-default`; give one of them a distinct {remedy}"
            );
        }
        bail!(
            "config: {source}[{first}] and {source}[{index}] would back up to the same \
             files, since their account names make the same file name; give one of them \
             a distinct {remedy}"
        );
    }
    Ok(())
}

/// Error if one entry of `kind` backs up its second `stream` to the file another's `stems`
/// entry names, as `a`'s gists and an account `a-gists` would: the last written would be all
/// that is kept. `what` is in the stream; the error names positions, never the names.
fn check_stream_stems(
    kind: &str,
    stems: impl Iterator<Item = String>,
    stream: &str,
    what: &str,
) -> Result<()> {
    let stems: Vec<String> = stems.collect();
    for (index, stem) in stems.iter().enumerate() {
        let taken = format!("{stem}-{stream}");
        if let Some(clash) = stems.iter().position(|other| *other == taken) {
            bail!(
                "config: {kind}[{index}]'s {what} and {kind}[{clash}] would back up to the same \
                 file, since a name ending in `-{stream}` makes the same file name; give one of \
                 them a distinct `name`"
            );
        }
    }
    Ok(())
}

/// Error if two accounts of a source share a name, which leaves the second unreachable.
fn check_unique_names<T: Account>(accounts: &[T]) -> Result<()> {
    let source = T::SOURCE;
    let mut first_with_name = HashMap::new();
    for (index, account) in accounts.iter().enumerate() {
        let Some(name) = account.account_name() else {
            continue;
        };
        if let Some(first) = first_with_name.insert(name, index) {
            bail!("config: {source}[{index}] has the same account name as {source}[{first}]");
        }
    }
    Ok(())
}

/// Error if `value` isn't a bare host as the `url` crate spells it: it is interpolated into
/// URLs, set as a host and compared with parsed hosts, so a scheme, slash, port or any form
/// the parser rewrites would corrupt or never match. A trailing `.` would defeat
/// `cleanup reddit`'s reddit.com filter.
fn check_domain(field: &str, value: Option<&str>) -> Result<()> {
    let Some(domain) = value else {
        return Ok(());
    };
    let problem = if domain.is_empty() {
        "is empty"
    } else if domain.contains('/') {
        "contains a `/`"
    } else if domain.chars().any(char::is_whitespace) {
        "contains whitespace"
    } else if domain.contains(':') && !domain.starts_with('[') {
        "contains a `:` (a port is not allowed)"
    } else if domain.ends_with('.') {
        "ends with a `.`"
    } else if !domain.is_ascii() {
        "is not ASCII (write a non-ASCII name in its punycode `xn--` form)"
    } else if !url::Host::parse(domain)
        .is_ok_and(|host| host.to_string().eq_ignore_ascii_case(domain))
    {
        "is not a valid host"
    } else {
        return Ok(());
    };
    bail!("config: `{field}` {problem}; it must be a bare host like \"old.reddit.com\"")
}

/// The account's [`RedditConfig`], each field defaulting.
impl From<&RedditAccount> for RedditConfig {
    fn from(account: &RedditAccount) -> Self {
        let d = Self::default();
        Self {
            domain: account.reddit_domain.clone().unwrap_or(d.domain),
            tags: account.tags.clone().unwrap_or(d.tags),
            subreddit_prefix: account
                .tag_subreddit_prefix
                .clone()
                .unwrap_or(d.subreddit_prefix),
            comment: account.tag_comment.clone().unwrap_or(d.comment),
            nsfw: account.tag_nsfw.clone().unwrap_or(d.nsfw),
            author_prefix: account.tag_author_prefix.clone().unwrap_or(d.author_prefix),
            flair_prefix: account.tag_flair_prefix.clone().unwrap_or(d.flair_prefix),
            media_prefix: account.tag_media_prefix.clone().unwrap_or(d.media_prefix),
            media_types: account.tag_media_types.clone().unwrap_or(d.media_types),
        }
    }
}

/// One GitHub account: a token and the tags.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitHubAccount {
    pub name: Option<String>,
    pub token: Option<String>,
    pub token_env: Option<String>,
    pub token_file: Option<String>,
    pub on_auth_failure: Option<String>,
    pub limit: Option<SyncLimit>,
    /// Mark this account's new bookmarks to-read.
    pub toread: Option<bool>,
    /// Write this account's new bookmarks public.
    pub public: Option<bool>,
    pub use_post_date: Option<bool>,
    pub post_date_max_age_days: Option<u64>,
    pub cleanup_stale_to_now: Option<bool>,
    pub tag_lang_prefix: Option<String>,
    pub tag_author_prefix: Option<String>,
    /// Tags applied to every bookmark (default `["github-star"]`); a full override.
    pub tags: Option<Vec<String>>,
    /// Whether to sync the account's starred gists (default on).
    pub gists: Option<bool>,
    /// Tags applied to every gist (default `tags` plus `github-gist`); a full override.
    pub gist_tags: Option<Vec<String>>,
    pub gist_tag_lang_prefix: Option<String>,
    pub gist_tag_author_prefix: Option<String>,
    /// Override `[defaults.github]`'s `gist_post_date` for this account.
    pub gist_post_date: Option<GistPostDate>,
}

impl GitHubConfig {
    /// The [`GitHubConfig`] of `account`, or the implicit CLI account: each field
    /// defaulting, a gist tag field to the stars', and `gist_post_date` to
    /// `[defaults.github]`, then `now`.
    pub fn resolve(account: Option<&GitHubAccount>, defaults: &GitHubDefaults) -> Self {
        let d = Self::default();
        let field = |pick: fn(&GitHubAccount) -> Option<&String>, default: String| {
            account.and_then(pick).cloned().unwrap_or(default)
        };
        let tags = account.and_then(|a| a.tags.clone()).unwrap_or(d.tags);
        let lang_prefix = field(|a| a.tag_lang_prefix.as_ref(), d.lang_prefix);
        let author_prefix = field(|a| a.tag_author_prefix.as_ref(), d.author_prefix);
        let inherited = GistConfig::inheriting(&tags, &lang_prefix, &author_prefix);
        let gists = GistConfig {
            enabled: account.and_then(|a| a.gists).unwrap_or(inherited.enabled),
            tags: account
                .and_then(|a| a.gist_tags.clone())
                .unwrap_or(inherited.tags),
            lang_prefix: field(|a| a.gist_tag_lang_prefix.as_ref(), inherited.lang_prefix),
            author_prefix: field(
                |a| a.gist_tag_author_prefix.as_ref(),
                inherited.author_prefix,
            ),
            post_date: account
                .and_then(|a| a.gist_post_date)
                .or(defaults.gist_post_date)
                .unwrap_or_default(),
        };
        Self {
            tags,
            lang_prefix,
            author_prefix,
            gists,
        }
    }
}

/// One HackerNews account: a public username and the tags.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HackerNewsAccount {
    pub name: Option<String>,
    pub username: Option<String>,
    pub username_env: Option<String>,
    pub username_file: Option<String>,
    pub limit: Option<SyncLimit>,
    /// Mark this account's new bookmarks to-read.
    pub toread: Option<bool>,
    /// Write this account's new bookmarks public.
    pub public: Option<bool>,
    pub use_post_date: Option<bool>,
    pub post_date_max_age_days: Option<u64>,
    pub cleanup_stale_to_now: Option<bool>,
    pub tag_comment: Option<String>,
    pub tag_author_prefix: Option<String>,
    pub tag_special_prefix: Option<String>,
    pub tag_link: Option<String>,
    /// Tags applied to every bookmark (default `["hackernews"]`); a full override.
    pub tags: Option<Vec<String>>,
}

/// The account's [`HackerNewsConfig`], each field defaulting.
impl From<&HackerNewsAccount> for HackerNewsConfig {
    fn from(account: &HackerNewsAccount) -> Self {
        let d = Self::default();
        Self {
            tags: account.tags.clone().unwrap_or(d.tags),
            comment: account.tag_comment.clone().unwrap_or(d.comment),
            author_prefix: account.tag_author_prefix.clone().unwrap_or(d.author_prefix),
            special_prefix: account
                .tag_special_prefix
                .clone()
                .unwrap_or(d.special_prefix),
            link_tag: account.tag_link.clone().unwrap_or(d.link_tag),
        }
    }
}

impl PinboardAccount {
    pub fn token_setting(&self) -> SecretSetting<'_> {
        SecretSetting {
            inline: self.token.as_deref(),
            env: self.token_env.as_deref(),
            file: self.token_file.as_deref(),
        }
    }
}

impl Config {
    /// Whether a run means a Pinboard account: with no `[[pinboard]]` entry, the implicit
    /// one is meant unless linkding is configured instead.
    pub const fn means_pinboard(&self) -> bool {
        !self.pinboard.is_empty() || self.linkding.is_empty()
    }
}

impl LinkdingAccount {
    /// The name of an entry that has none of its own.
    pub const KIND: &'static str = "linkding";

    pub fn token_setting(&self) -> SecretSetting<'_> {
        SecretSetting {
            inline: self.token.as_deref(),
            env: self.token_env.as_deref(),
            file: self.token_file.as_deref(),
        }
    }

    pub fn name(&self) -> &str {
        self.name.as_deref().unwrap_or(Self::KIND)
    }

    /// The label in logs: `linkding[home]`, or `linkding` with no name.
    pub fn label(&self) -> String {
        account_label(Self::KIND, self.name.as_deref())
    }

    /// The backup file name stem: `linkding-home`, or `linkding` with no name.
    pub fn backup_stem(&self) -> String {
        self.name.as_ref().map_or_else(
            || Self::KIND.to_owned(),
            |name| format!("{}-{}", Self::KIND, crate::backup::slug(Some(name))),
        )
    }
}

impl RedditAccount {
    pub fn username_setting(&self) -> SecretSetting<'_> {
        SecretSetting {
            inline: self.username.as_deref(),
            env: self.username_env.as_deref(),
            file: self.username_file.as_deref(),
        }
    }

    pub fn cookie_setting(&self) -> SecretSetting<'_> {
        SecretSetting {
            inline: self.cookie.as_deref(),
            env: self.cookie_env.as_deref(),
            file: self.cookie_file.as_deref(),
        }
    }
}

impl GitHubAccount {
    pub fn token_setting(&self) -> SecretSetting<'_> {
        SecretSetting {
            inline: self.token.as_deref(),
            env: self.token_env.as_deref(),
            file: self.token_file.as_deref(),
        }
    }
}

impl HackerNewsAccount {
    pub fn username_setting(&self) -> SecretSetting<'_> {
        SecretSetting {
            inline: self.username.as_deref(),
            env: self.username_env.as_deref(),
            file: self.username_file.as_deref(),
        }
    }
}

/// Shows whether an inline secret is set, never its value, nor a `*_env`'s, where one may be
/// pasted by mistake. The `Debug` impls below destructure every field so a new one cannot be
/// added without deciding how it shows.
struct Redacted<'a>(Option<&'a str>);

impl fmt::Debug for Redacted<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(_) => f.write_str("Some(<redacted>)"),
            None => f.write_str("None"),
        }
    }
}

impl fmt::Debug for LinkdingAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            name,
            url,
            token,
            token_env,
            token_file,
            note_field,
            quote_style,
            page_copies,
            public,
            toread,
            limit,
            use_post_date,
            post_date_max_age_days,
            cleanup_stale_to_now,
            merge_duplicates,
            overrides,
            import,
        } = self;
        f.debug_struct("LinkdingAccount")
            .field("name", name)
            .field("url", &Redacted(Some(url)))
            .field("token", &Redacted(token.as_deref()))
            .field("token_env", &Redacted(token_env.as_deref()))
            .field("token_file", token_file)
            .field("note_field", note_field)
            .field("quote_style", quote_style)
            .field("page_copies", page_copies)
            .field("public", public)
            .field("toread", toread)
            .field("limit", limit)
            .field("use_post_date", use_post_date)
            .field("post_date_max_age_days", post_date_max_age_days)
            .field("cleanup_stale_to_now", cleanup_stale_to_now)
            .field("merge_duplicates", merge_duplicates)
            .field("overrides", overrides)
            .field("import", import)
            .finish()
    }
}

impl fmt::Debug for PinboardAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            name,
            token,
            token_env,
            token_file,
            rate_limit_secs,
            public,
            toread,
            limit,
            use_post_date,
            post_date_max_age_days,
            cleanup_stale_to_now,
            merge_duplicates,
            overrides,
        } = self;
        f.debug_struct("PinboardAccount")
            .field("name", name)
            .field("token", &Redacted(token.as_deref()))
            .field("token_env", &Redacted(token_env.as_deref()))
            .field("token_file", token_file)
            .field("rate_limit_secs", rate_limit_secs)
            .field("public", public)
            .field("toread", toread)
            .field("limit", limit)
            .field("use_post_date", use_post_date)
            .field("post_date_max_age_days", post_date_max_age_days)
            .field("cleanup_stale_to_now", cleanup_stale_to_now)
            .field("merge_duplicates", merge_duplicates)
            .field("overrides", overrides)
            .finish()
    }
}

impl fmt::Debug for RedditAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            name,
            username,
            username_env,
            username_file,
            cookie,
            cookie_env,
            cookie_file,
            on_auth_failure,
            limit,
            toread,
            public,
            use_post_date,
            post_date_max_age_days,
            cleanup_stale_to_now,
            reddit_domain,
            tag_subreddit_prefix,
            tag_comment,
            tag_nsfw,
            tag_author_prefix,
            tag_flair_prefix,
            tag_media_prefix,
            tag_media_types,
            tags,
        } = self;
        f.debug_struct("RedditAccount")
            .field("name", name)
            .field("username", username)
            .field("username_env", &Redacted(username_env.as_deref()))
            .field("username_file", username_file)
            .field("cookie", &Redacted(cookie.as_deref()))
            .field("cookie_env", &Redacted(cookie_env.as_deref()))
            .field("cookie_file", cookie_file)
            .field("on_auth_failure", on_auth_failure)
            .field("limit", limit)
            .field("toread", toread)
            .field("public", public)
            .field("use_post_date", use_post_date)
            .field("post_date_max_age_days", post_date_max_age_days)
            .field("cleanup_stale_to_now", cleanup_stale_to_now)
            .field("reddit_domain", reddit_domain)
            .field("tag_subreddit_prefix", tag_subreddit_prefix)
            .field("tag_comment", tag_comment)
            .field("tag_nsfw", tag_nsfw)
            .field("tag_author_prefix", tag_author_prefix)
            .field("tag_flair_prefix", tag_flair_prefix)
            .field("tag_media_prefix", tag_media_prefix)
            .field("tag_media_types", tag_media_types)
            .field("tags", tags)
            .finish()
    }
}

impl fmt::Debug for GitHubAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            name,
            token,
            token_env,
            token_file,
            on_auth_failure,
            limit,
            toread,
            public,
            use_post_date,
            post_date_max_age_days,
            cleanup_stale_to_now,
            tag_lang_prefix,
            tag_author_prefix,
            tags,
            gists,
            gist_tags,
            gist_tag_lang_prefix,
            gist_tag_author_prefix,
            gist_post_date,
        } = self;
        f.debug_struct("GitHubAccount")
            .field("name", name)
            .field("token", &Redacted(token.as_deref()))
            .field("token_env", &Redacted(token_env.as_deref()))
            .field("token_file", token_file)
            .field("on_auth_failure", on_auth_failure)
            .field("limit", limit)
            .field("toread", toread)
            .field("public", public)
            .field("use_post_date", use_post_date)
            .field("post_date_max_age_days", post_date_max_age_days)
            .field("cleanup_stale_to_now", cleanup_stale_to_now)
            .field("tag_lang_prefix", tag_lang_prefix)
            .field("tag_author_prefix", tag_author_prefix)
            .field("tags", tags)
            .field("gists", gists)
            .field("gist_tags", gist_tags)
            .field("gist_tag_lang_prefix", gist_tag_lang_prefix)
            .field("gist_tag_author_prefix", gist_tag_author_prefix)
            .field("gist_post_date", gist_post_date)
            .finish()
    }
}

/// The [`WriteSettings`] among a table's own keys: `#[serde(flatten)]` can't be combined
/// with `deny_unknown_fields`, so each table spells them out.
macro_rules! shared_settings {
    ($table:expr) => {
        WriteSettings {
            toread: $table.toread,
            public: $table.public,
            limit: $table.limit,
            use_post_date: $table.use_post_date,
            post_date_max_age_days: $table.post_date_max_age_days,
            cleanup_stale_to_now: $table.cleanup_stale_to_now,
        }
    };
}

impl SourceDefaults {
    pub const fn settings(&self) -> WriteSettings {
        shared_settings!(self)
    }
}

impl DestinationOverride {
    /// The part that holds for every source.
    pub const fn settings(&self) -> WriteSettings {
        shared_settings!(self)
    }
}

impl PinboardAccount {
    pub const fn settings(&self) -> WriteSettings {
        shared_settings!(self)
    }
}

impl LinkdingAccount {
    /// How an import into it maps the fields, `flags` first.
    pub fn import_mapping(
        &self,
        flags: &ImportSettings,
        defaults: &LinkdingDefaults,
    ) -> Result<Mapping> {
        let note_field = self.note_field.or(defaults.note_field).unwrap_or_default();
        Mapping::new(&[flags, &self.import, &defaults.import], note_field)
    }

    pub const fn settings(&self) -> WriteSettings {
        shared_settings!(self)
    }
}

impl LinkdingDefaults {
    pub const fn settings(&self) -> WriteSettings {
        shared_settings!(self)
    }
}

impl PinboardDefaults {
    pub const fn settings(&self) -> WriteSettings {
        shared_settings!(self)
    }
}

/// What messages call an entry of `kind`: `kind[name]`, or `kind` with no name.
pub fn account_label(kind: &str, name: Option<&str>) -> String {
    name.map_or_else(|| kind.to_owned(), |name| format!("{kind}[{name}]"))
}

/// The backup file name stem of `account`, or of the implicit CLI one: `github-work`.
pub fn source_backup_stem<A: Account>(account: Option<&A>) -> String {
    let name = account.and_then(A::account_name);
    format!("{}-{}", A::SOURCE, crate::backup::slug(name))
}

/// One source's account type: where its accounts and defaults live, and the settings every
/// source shares.
pub trait Account: Sized {
    /// The source's name in messages, job labels, backup file stems and `doctor` lines.
    const SOURCE: &'static str;

    /// The name the account is selected by (`sync <source> <name>`): its `name`, else its
    /// `username` where it has one.
    fn account_name(&self) -> Option<&str>;

    /// The source's configured accounts (`[[reddit]]` and so on).
    fn configured(config: &Config) -> &[Self];

    /// The source's `[defaults.<source>]` tier.
    fn defaults(config: &Config) -> &SourceDefaults;

    /// The account's own tier of the shared settings.
    fn settings(&self) -> WriteSettings;

    /// The part of a destination's `override` for this source alone.
    fn overridden_by(overrides: &DestinationOverride) -> WriteSettings;
}

impl Account for RedditAccount {
    const SOURCE: &'static str = "reddit";

    fn account_name(&self) -> Option<&str> {
        self.name.as_deref().or(self.username.as_deref())
    }

    fn configured(config: &Config) -> &[Self] {
        &config.reddit
    }

    fn defaults(config: &Config) -> &SourceDefaults {
        &config.defaults.reddit
    }

    fn settings(&self) -> WriteSettings {
        shared_settings!(self)
    }

    fn overridden_by(overrides: &DestinationOverride) -> WriteSettings {
        overrides.reddit
    }
}

impl Account for GitHubAccount {
    const SOURCE: &'static str = "github";

    fn account_name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    fn configured(config: &Config) -> &[Self] {
        &config.github
    }

    fn defaults(config: &Config) -> &SourceDefaults {
        &config.defaults.github.common
    }

    fn settings(&self) -> WriteSettings {
        shared_settings!(self)
    }

    fn overridden_by(overrides: &DestinationOverride) -> WriteSettings {
        overrides.github
    }
}

impl Account for HackerNewsAccount {
    const SOURCE: &'static str = "hackernews";

    fn account_name(&self) -> Option<&str> {
        self.name.as_deref().or(self.username.as_deref())
    }

    fn configured(config: &Config) -> &[Self] {
        &config.hackernews
    }

    fn defaults(config: &Config) -> &SourceDefaults {
        &config.defaults.hackernews
    }

    fn settings(&self) -> WriteSettings {
        shared_settings!(self)
    }

    fn overridden_by(overrides: &DestinationOverride) -> WriteSettings {
        overrides.hackernews
    }
}

/// `own`, then each of `configured`: the order a source checks its accounts in when it
/// recognises a bookmark another of them wrote, its own account first.
pub fn own_then_configured<'a, C>(
    own: &'a C,
    configured: &'a [C],
) -> impl Iterator<Item = &'a C> + 'a {
    std::iter::once(own).chain(configured)
}

/// The account `name`, or the first; `Ok(None)` with no name and no accounts, for the
/// implicit CLI one.
pub fn select_account<'a, T: Account>(
    accounts: &'a [T],
    name: Option<&str>,
) -> Result<Option<&'a T>> {
    let Some(n) = name else {
        return Ok(accounts.first());
    };
    accounts
        .iter()
        .find(|a| a.account_name() == Some(n))
        .map(Some)
        .ok_or_else(|| anyhow!("no account named '{n}' configured"))
}

#[cfg(test)]
mod tests;
