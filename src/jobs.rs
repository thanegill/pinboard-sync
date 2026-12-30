//! `sync` jobs, one per account: a source client, its hook and its resolved settings.
//! [`SourceAccount`] gives `sync`, `backup` ([`backup_jobs`]) and `doctor` one path through
//! every source. Also [`AllRun`], a run's tally of what failed.

pub mod backup_jobs;

use std::collections::HashSet;

use anyhow::{bail, Context, Result};
use log::error;
use url::Url;

use crate::backup::{self, BackupSource};
use crate::bookmark::{Bookmark, WriteMode};
use crate::cli::SyncFlags;
use crate::config::{self, Config, GitHubAccount, HackerNewsAccount, RedditAccount, SyncLimit};
use crate::destination::OpenDestination;
use crate::github::{GitHubClient, GitHubConfig};
use crate::hackernews::{HackerNewsClient, HackerNewsConfig};
use crate::log_context::{expect_source, naming_source, naming_source_sync};
use crate::reddit::model::RedditConfig;
use crate::reddit::RedditClient;
use crate::secrets::{require_github_token, resolve_reddit_cookie, SecretRung, SecretSpec};
use crate::settings::{resolve_hook, SourceTiers};
use crate::source::{BookmarkDraft, DedupKey, Source, SourceError, UrlKey};

/// A target an `--all` run couldn't build, and why: counted as failed while the rest run.
pub struct SkippedTarget {
    pub label: String,
    pub reason: anyhow::Error,
}

/// The targets built for some accounts, and the accounts that could not be built.
pub struct Built<T> {
    pub targets: Vec<T>,
    pub skipped: Vec<SkippedTarget>,
}

impl<T> Built<T> {
    const fn none() -> Self {
        Self {
            targets: Vec::new(),
            skipped: Vec::new(),
        }
    }

    fn one(target: T) -> Self {
        Self {
            targets: vec![target],
            skipped: Vec::new(),
        }
    }

    /// `self` followed by `more`.
    #[must_use]
    pub fn and(mut self, more: Self) -> Self {
        self.targets.extend(more.targets);
        self.skipped.extend(more.skipped);
        self
    }
}

/// A target per configured account of `A`, made by `build`; one that fails is skipped, so
/// the rest still run.
pub fn build_every<A: SourceAccount, T>(
    overrides: &SyncOverrides,
    config: &Config,
    build: impl Fn(Option<&A>, &SyncOverrides, &Config) -> Result<T>,
) -> Built<T> {
    let mut every = Built::none();
    for account in A::configured(config) {
        let label = source_label(Some(account));
        match naming_source_sync(&label, || build(Some(account), overrides, config)) {
            Ok(target) => every.targets.push(target),
            Err(reason) => every.skipped.push(SkippedTarget { label, reason }),
        }
    }
    every
}

/// A target per account `selection` picks, made by `build`. Under [`Selection::All`] that
/// is [`build_every`], and a source with no accounts is refused, as is a flag that gives one
/// account's secret to several.
pub fn build_selected<A: SourceAccount, T>(
    selection: Selection,
    overrides: &SyncOverrides,
    config: &Config,
    build: impl Fn(Option<&A>, &SyncOverrides, &Config) -> Result<T>,
) -> Result<Built<T>> {
    let accounts = A::configured(config);
    match selection {
        Selection::All => {
            if accounts.is_empty() {
                bail!(
                    "--all requires a --config with at least one configured {} account",
                    A::SOURCE
                );
            }
            refuse_secret_flag_for_several::<A>(overrides, config)?;
            Ok(build_every(overrides, config, build))
        }
        Selection::One(name) => {
            let account = config::select_account(accounts, name)?;
            let label = source_label(account);
            naming_source_sync(&label, || build(account, overrides, config))
                .map(Built::one)
                .context(label)
        }
    }
}

/// Error if a flag gives one account's secret and the config has several of the source.
fn refuse_secret_flag_for_several<A: SourceAccount>(
    overrides: &SyncOverrides,
    config: &Config,
) -> Result<()> {
    let several = A::configured(config).len();
    let given = A::secret_flags(overrides).into_iter().find(|(spec, flag)| {
        flag.as_deref()
            .is_some_and(|value| spec.accepts(value.trim()))
    });
    match given {
        Some((spec, _)) if several > 1 => bail!(
            "{} is for one account, and there are {several} `[[{source}]]` entries; name the \
             one it is for, like `{source} NAME`",
            spec.source(SecretRung::Flag),
            source = A::SOURCE,
        ),
        _ => Ok(()),
    }
}

/// One job per configured account across every source, for `sync --all`.
pub fn build_all_jobs(config: &Config, overrides: &SyncOverrides) -> Built<SyncJob> {
    build_every::<RedditAccount, _>(overrides, config, build_job)
        .and(build_every::<GitHubAccount, _>(
            overrides, config, build_job,
        ))
        .and(build_every::<HackerNewsAccount, _>(
            overrides, config, build_job,
        ))
}

/// Which of one source's accounts a `sync` or `backup` runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection<'a> {
    /// Every configured account.
    All,
    /// The named account, else the first, else an implicit CLI account.
    One(Option<&'a str>),
}

impl<'a> Selection<'a> {
    /// The selection a source's `[account]` and `--all` make. Both at once is refused: it
    /// would ignore the name, even one no account has.
    pub fn new(account: Option<&'a str>, all: bool) -> Result<Self> {
        match (account, all) {
            (Some(_), true) => bail!("--all cannot be combined with an account name"),
            (None, true) => Ok(Selection::All),
            (account, false) => Ok(Selection::One(account)),
        }
    }
}

/// One job per account `selection` picks, through [`build_selected`].
pub fn build_jobs<A: SourceAccount>(
    selection: Selection,
    overrides: &SyncOverrides,
    config: &Config,
) -> Result<Built<SyncJob>> {
    build_selected(selection, overrides, config, build_job::<A>)
}

#[derive(Default)]
pub struct SyncOverrides {
    pub reddit_username: Option<String>,
    pub reddit_cookie: Option<String>,
    pub github_token: Option<String>,
    pub hackernews_username: Option<String>,
    pub on_auth_failure: Option<String>,
    pub flags: SyncFlags,
    /// `--dry-run` after the source subcommand.
    pub mode: WriteMode,
}

impl SyncOverrides {
    /// `--on-auth-failure` from before the source subcommand, else the per-source value:
    /// one given after it, or `SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE`, which the flag
    /// outranks. The command line refuses both.
    #[must_use]
    pub fn with_top_level_hook(mut self, on_auth_failure: Option<String>) -> Self {
        self.on_auth_failure = on_auth_failure.or(self.on_auth_failure);
        self
    }
}

/// A source client ready to fetch, with its hook and its side of the write settings, which
/// each destination completes.
pub struct SyncJob {
    pub client: SourceClient,
    /// [`source_label`], for logs.
    pub label: String,
    pub hook: Option<String>,
    pub settings: SourceTiers,
}

impl SyncJob {
    /// The source's drafts, read incrementally when every one of `destinations` syncs under
    /// [`SyncLimit::Auto`], else in full: a capped run leaves older drafts behind pages
    /// that already look synced, which an incremental read never gets past. Paging stops
    /// only at a page every destination holds, so one that is behind still catches up.
    pub async fn fetch(
        &self,
        destinations: &[OpenDestination],
    ) -> Result<Vec<BookmarkDraft>, SourceError> {
        let incremental = destinations
            .iter()
            .all(|destination| self.settings.on(&destination.tiers).limit() == SyncLimit::Auto);
        if !incremental {
            return naming_source(&self.label, self.client.fetch()).await;
        }
        let synced_keys = destinations
            .iter()
            .map(|destination| self.client.synced_keys(&destination.bookmarks))
            .reduce(|everywhere, keys| &everywhere & &keys)
            .unwrap_or_default();
        naming_source(&self.label, self.client.fetch_incremental(&synced_keys)).await
    }
}

/// `reddit[alice]`, or `reddit` for an account with no name, as the implicit CLI one: what
/// a destination's label is made like.
pub fn source_label<A: config::Account>(account: Option<&A>) -> String {
    config::account_label(A::SOURCE, account.and_then(A::account_name))
}

/// One of the source clients, behind the `Source` port so `--all` fetches them
/// concurrently, as one type.
pub enum SourceClient {
    Reddit(RedditClient),
    GitHub(GitHubClient),
    HackerNews(HackerNewsClient),
}

impl Source for SourceClient {
    async fn fetch(&self) -> Result<Vec<BookmarkDraft>, SourceError> {
        expect_source();
        match self {
            Self::Reddit(c) => c.fetch().await,
            Self::GitHub(c) => c.fetch().await,
            Self::HackerNews(c) => c.fetch().await,
        }
    }

    async fn fetch_incremental(
        &self,
        synced_keys: &HashSet<DedupKey>,
    ) -> Result<Vec<BookmarkDraft>, SourceError> {
        expect_source();
        match self {
            Self::Reddit(c) => c.fetch_incremental(synced_keys).await,
            Self::GitHub(c) => c.fetch_incremental(synced_keys).await,
            Self::HackerNews(c) => c.fetch_incremental(synced_keys).await,
        }
    }
}

impl BackupSource for SourceClient {
    async fn dump(&self) -> Result<backup::BackupDump, SourceError> {
        expect_source();
        match self {
            Self::Reddit(c) => c.dump().await,
            Self::GitHub(c) => c.dump().await,
            Self::HackerNews(c) => c.dump().await,
        }
    }
}

impl UrlKey for SourceClient {
    fn dedup_key(&self, url: &Url) -> Option<DedupKey> {
        match self {
            Self::Reddit(c) => c.dedup_key(url),
            Self::GitHub(c) => c.dedup_key(url),
            Self::HackerNews(c) => c.dedup_key(url),
        }
    }

    fn synced_keys(&self, existing: &[Bookmark]) -> HashSet<DedupKey> {
        match self {
            Self::Reddit(c) => c.synced_keys(existing),
            Self::GitHub(c) => c.synced_keys(existing),
            Self::HackerNews(c) => c.synced_keys(existing),
        }
    }
}

/// What `sync`, `backup` and `doctor` need of a source's account type beyond
/// [`config::Account`]: how its client is built, and which hook its jobs carry.
pub trait SourceAccount: config::Account {
    /// The account's own `on_auth_failure` override.
    fn on_auth_failure(&self) -> Option<&str>;

    /// The secrets a flag can give in place of an account's own, with what `overrides` has.
    fn secret_flags(overrides: &SyncOverrides) -> Vec<(SecretSpec, &Option<String>)>;

    /// The username its config gives, for a source whose accounts have one.
    fn username(&self) -> Option<String> {
        None
    }

    /// Whether two usernames are one user's.
    fn is_same_user(a: &str, b: &str) -> bool {
        a == b
    }

    /// The client for `account`, or the implicit CLI account for `None`. `config` is
    /// the whole config: a source keys URLs on other accounts' domains.
    fn client(
        account: Option<&Self>,
        overrides: &SyncOverrides,
        config: &Config,
    ) -> Result<SourceClient>;

    /// The hook for `account`: `top_hook` (the flag or env value), else the account's, the
    /// per-source default's or `[hooks]`. Every command resolves it here, so a source that
    /// never re-authenticates rules it out for every command at once.
    fn hook(account: Option<&Self>, top_hook: Option<String>, config: &Config) -> Option<String> {
        resolve_hook(
            top_hook,
            account.and_then(Self::on_auth_failure),
            Self::defaults(config).on_auth_failure.as_deref(),
            config,
        )
    }
}

impl SourceAccount for RedditAccount {
    fn on_auth_failure(&self) -> Option<&str> {
        self.on_auth_failure.as_deref()
    }

    fn secret_flags(overrides: &SyncOverrides) -> Vec<(SecretSpec, &Option<String>)> {
        vec![
            (SecretSpec::REDDIT_USERNAME, &overrides.reddit_username),
            (SecretSpec::REDDIT_COOKIE, &overrides.reddit_cookie),
        ]
    }

    fn username(&self) -> Option<String> {
        SecretSpec::REDDIT_USERNAME.peek(self.username_setting())
    }

    fn is_same_user(a: &str, b: &str) -> bool {
        a.eq_ignore_ascii_case(b)
    }

    fn client(
        account: Option<&Self>,
        overrides: &SyncOverrides,
        config: &Config,
    ) -> Result<SourceClient> {
        let username = SecretSpec::REDDIT_USERNAME
            .require(
                overrides.reddit_username.clone(),
                account.map(Self::username_setting).unwrap_or_default(),
            )?
            .value;
        let cookie = resolve_reddit_cookie(overrides.reddit_cookie.clone(), account);
        let reddit_config = account.map(RedditConfig::from).unwrap_or_default();
        Ok(SourceClient::Reddit(
            RedditClient::new(username, cookie, reddit_config)?
                .with_reddit_domains(config.reddit_domains()),
        ))
    }
}

impl SourceAccount for GitHubAccount {
    fn on_auth_failure(&self) -> Option<&str> {
        self.on_auth_failure.as_deref()
    }

    fn secret_flags(overrides: &SyncOverrides) -> Vec<(SecretSpec, &Option<String>)> {
        vec![(SecretSpec::GITHUB_TOKEN, &overrides.github_token)]
    }

    fn client(
        account: Option<&Self>,
        overrides: &SyncOverrides,
        config: &Config,
    ) -> Result<SourceClient> {
        let token = require_github_token(overrides.github_token.clone(), account)?;
        let github_config = GitHubConfig::resolve(account, &config.defaults.github);
        Ok(SourceClient::GitHub(GitHubClient::new(
            token,
            github_config,
        )?))
    }
}

impl SourceAccount for HackerNewsAccount {
    fn on_auth_failure(&self) -> Option<&str> {
        None
    }

    fn secret_flags(overrides: &SyncOverrides) -> Vec<(SecretSpec, &Option<String>)> {
        vec![(SecretSpec::HN_USERNAME, &overrides.hackernews_username)]
    }

    fn username(&self) -> Option<String> {
        SecretSpec::HN_USERNAME.peek(self.username_setting())
    }

    fn client(
        account: Option<&Self>,
        overrides: &SyncOverrides,
        config: &Config,
    ) -> Result<SourceClient> {
        let username = SecretSpec::HN_USERNAME
            .require(
                overrides.hackernews_username.clone(),
                account.map(Self::username_setting).unwrap_or_default(),
            )?
            .value;
        let hn_config = account.map(HackerNewsConfig::from).unwrap_or_default();
        Ok(SourceClient::HackerNews(
            HackerNewsClient::new(username, hn_config)?
                .with_reddit_domains(config.reddit_domains()),
        ))
    }

    /// None: HackerNews favorites are public, so nothing can need re-authenticating.
    fn hook(_: Option<&Self>, _: Option<String>, _: &Config) -> Option<String> {
        None
    }
}

/// The `sync` job for `account`, or the implicit CLI account.
pub fn build_job<A: SourceAccount>(
    account: Option<&A>,
    overrides: &SyncOverrides,
    config: &Config,
) -> Result<SyncJob> {
    Ok(SyncJob {
        client: A::client(account, overrides, config)?,
        label: source_label(account),
        hook: A::hook(account, overrides.on_auth_failure.clone(), config),
        settings: SourceTiers::new((&overrides.flags).into(), account, config),
    })
}

/// A run's failures: every account and destination is attempted, and the run fails at the
/// end if any of them, or any bookmark write, did.
#[derive(Default)]
pub struct AllRun {
    pub failed: Vec<FailedAccounts>,
    /// The labels of the destinations that couldn't be read.
    pub unreachable: Vec<String>,
    pub unwritten: Vec<Unwritten>,
    /// The limit to repeat the run with, if it left bookmarks that an `auto` one may not
    /// get to.
    pub repeat_with: Option<RepeatWith>,
}

/// The accounts that failed on one destination, by label.
pub struct FailedAccounts {
    /// Its label, or `None` where they failed whatever the destination: only a cleanup pass
    /// is over one.
    pub on: Option<String>,
    pub accounts: Vec<String>,
}

/// The new bookmarks one destination didn't get.
pub struct Unwritten {
    pub label: String,
    pub failed: usize,
    /// Not tried, since the destination kept failing.
    pub left: usize,
}

/// The greater covers the lesser, for a run whose sources had different limits.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RepeatWith {
    SameLimit,
    LimitAll,
}

impl AllRun {
    /// Record the `result` of the account `name`, whose error names it too, logging a failure.
    pub fn record(&mut self, name: &str, result: Result<()>) {
        self.record_on(None, name, result);
    }

    /// [`Self::record`] for a cleanup of the `destination`.
    pub fn record_on(&mut self, destination: Option<&str>, name: &str, result: Result<()>) {
        let Err(e) = result else {
            return;
        };
        error!("{e:#}");
        let mut groups = self.failed.iter_mut();
        match groups.find(|group| group.on.as_deref() == destination) {
            Some(group) => group.accounts.push(name.to_owned()),
            None => self.failed.push(FailedAccounts {
                on: destination.map(str::to_owned),
                accounts: vec![name.to_owned()],
            }),
        }
    }

    /// Count each skipped target as failed, logged as `<label>: <what>: <reason>`; returns
    /// the skipped labels.
    pub fn record_skipped(&mut self, skipped: Vec<SkippedTarget>, what: &str) -> Vec<String> {
        skipped
            .into_iter()
            .map(|target| {
                let reason = target.reason.context(format!("{}: {what}", target.label));
                self.record(&target.label, Err(reason));
                target.label
            })
            .collect()
    }

    /// Record a destination left out of the run, logging `reason`, which names it.
    pub fn record_unreachable(&mut self, label: String, reason: &anyhow::Error) {
        error!("{reason:#}");
        self.unreachable.push(label);
    }

    /// Record what `label` didn't get, already logged.
    pub fn record_unwritten(&mut self, label: &str, failed: usize, left: usize) {
        if failed + left > 0 {
            self.unwritten.push(Unwritten {
                label: label.to_owned(),
                failed,
                left,
            });
        }
    }

    /// The run's verdict, naming every kind of failure it had.
    pub fn finish(self) -> Result<()> {
        let mut failures = Vec::new();
        if !self.failed.is_empty() {
            let count: usize = self.failed.iter().map(|group| group.accounts.len()).sum();
            let groups: Vec<String> = self
                .failed
                .iter()
                .map(|FailedAccounts { on, accounts }| {
                    let on = on.as_ref().map(|label| format!(" on {label}"));
                    format!("{}{}", accounts.join(", "), on.unwrap_or_default())
                })
                .collect();
            failures.push(format!("{count} account(s) failed ({})", groups.join("; ")));
        }
        if !self.unreachable.is_empty() {
            failures.push(format!("couldn't read {}", self.unreachable.join(", ")));
        }
        for Unwritten {
            label,
            failed,
            left,
        } in &self.unwritten
        {
            let failure = format!("{label}: {failed} bookmark(s) failed to write");
            failures.push(match left {
                0 => failure,
                left => format!("{failure}, {left} more not written"),
            });
        }
        if failures.is_empty() {
            return Ok(());
        }
        match self.repeat_with {
            None => {}
            Some(RepeatWith::SameLimit) => {
                failures.push("run again with the same limit".to_owned());
            }
            Some(RepeatWith::LimitAll) => {
                failures.push("run again with `--limit all`".to_owned());
            }
        }
        bail!("{}", failures.join("; "))
    }
}

#[cfg(test)]
mod tests;

/// Tests that need a socket; the flake skips `net_tests` in the Nix build sandbox.
#[cfg(test)]
mod net_tests;
