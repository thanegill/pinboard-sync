//! The `sync`, `backup` and `cleanup` drivers: their jobs from the command line and the
//! config, and running them.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use log::info;

use crate::bookmark::{
    AccountState, AccountView, Bookmark, BookmarkStore, CleanupStore, OnDuplicate, WriteMode,
};
use crate::cli::{BackupCmd, CleanupCmd, CleanupSource, DateFlags, SyncCmd, SyncSource};
use crate::config::{Config, GitHubAccount, HackerNewsAccount, RedditAccount, SyncLimit};
use crate::destination::{Destination, DestinationClient, OpenDestination, TokenFlag};
use crate::github::{GitHubClient, GitHubConfig, Lookups};
use crate::hackernews::cleanup::{HackerNewsCleanupOpts, HackerNewsCleanupOverrides};
use crate::hackernews::{AlgoliaClient, HackerNewsConfig};
use crate::hook::{cleanup_hook, handle_source_err, on_auth_failure_from_env, HookOnce};
use crate::jobs::backup_jobs::{build_backup_plan, BackupJob};
use crate::jobs::{
    build_all_jobs, build_jobs, source_label, AllRun, RepeatWith, Selection, SkippedTarget,
    SourceAccount, SyncJob, SyncOverrides,
};
use crate::log_context::{
    expect_source, naming_destination, naming_destination_sync, naming_source, naming_source_sync,
    on_destination,
};
use crate::reddit::cleanup::RedditCleanupOverrides;
use crate::reddit::model::RedditConfig;
use crate::reddit::RedditInfoClient;
use crate::secrets::{
    first_nonempty, missing_reddit_cookie, require_github_token, resolve_reddit_cookie, SecretSpec,
};
use crate::settings::SourceTiers;
use crate::source::{BookmarkDraft, SourceError};
use crate::stdout::outln;
use crate::timefmt::DateOpts;
use crate::{backup, config, github, hackernews, reddit, sync, timefmt};

// --- sync --------------------------------------------------------------------

pub async fn run_sync(mut cmd: SyncCmd, config: &Config) -> Result<()> {
    let top_mode = WriteMode::from(cmd.dry_run);
    let top_destination = cmd.destination.destination.take();
    let takes_token = cmd.source.is_some();
    let mut plan = build_sync_plan(cmd, config)?;
    let mut run = AllRun::default();
    run.record_skipped(plan.skipped, "could not be built");
    let flags = &mut plan.overrides.flags;
    let name = top_destination.or_else(|| flags.destination.destination.take());
    let token_flag = flags.pinboard_token.take();
    let destinations = Destination::select(config, name.as_deref(), token_flag.as_deref())?;
    let mode = top_mode.or(plan.overrides.mode);
    let flag = if takes_token {
        TokenFlag::Taken(token_flag.as_deref())
    } else {
        TokenFlag::NotTaken
    };
    let open = async |destination: &Destination| destination.open(flag).await;
    sync_to(&destinations, open, plan.jobs, run, mode).await
}

/// Read every destination at once with `open`, then sync `jobs` to those it could read.
async fn sync_to(
    destinations: &[Destination<'_>],
    open: impl AsyncFn(&Destination) -> Result<OpenDestination>,
    jobs: Vec<SyncJob>,
    mut run: AllRun,
    mode: WriteMode,
) -> Result<()> {
    let opened = futures::future::join_all(destinations.iter().map(|d| read(d, &open))).await;
    let mut readable = Vec::new();
    for (destination, result) in destinations.iter().zip(opened) {
        readable.extend(reachable(
            result,
            destination,
            destinations.len(),
            &mut run,
        )?);
    }
    if readable.is_empty() {
        return run.finish();
    }
    run_sync_jobs(jobs, run, &readable, mode).await
}

/// Read `destination` with `open`, naming it in what that logs and in its error.
async fn read(
    destination: &Destination<'_>,
    open: impl AsyncFn(&Destination) -> Result<OpenDestination>,
) -> Result<OpenDestination> {
    on_destination(&destination.label(), open(destination)).await
}

/// An `opened` destination, or `None` for one that couldn't be read, which `run` reports at
/// the end while the others go on. When it is the only one of `selected`, there is nothing
/// to go on with and its error is the run's.
fn reachable(
    opened: Result<OpenDestination>,
    destination: &Destination,
    selected: usize,
    run: &mut AllRun,
) -> Result<Option<OpenDestination>> {
    match opened {
        Ok(open) => Ok(Some(open)),
        Err(e) if selected == 1 => Err(e),
        Err(e) => {
            run.record_unreachable(destination.label(), &e);
            Ok(None)
        }
    }
}

/// What a `sync` invocation resolves to: the jobs, their overrides, and the accounts that
/// couldn't be built, which the run counts as failed.
struct SyncPlan {
    jobs: Vec<SyncJob>,
    overrides: SyncOverrides,
    skipped: Vec<SkippedTarget>,
}

fn build_sync_plan(cmd: SyncCmd, config: &Config) -> Result<SyncPlan> {
    let (built, overrides) = match (cmd.all, cmd.source) {
        (true, Some(_)) => bail!("--all cannot be combined with a source subcommand"),
        (true, None) => {
            if !config.has_accounts() {
                bail!("--all requires a --config with at least one configured account");
            }
            let overrides = SyncOverrides {
                on_auth_failure: cmd.on_auth_failure.or_else(on_auth_failure_from_env),
                ..SyncOverrides::default()
            };
            (build_all_jobs(config, &overrides), overrides)
        }
        (false, Some(SyncSource::Reddit(mut args))) => {
            let (account, all) = (args.account.take(), args.all);
            let selection = Selection::new(account.as_deref(), all)?;
            let overrides = SyncOverrides::from(args).with_top_level_hook(cmd.on_auth_failure);
            (
                build_jobs::<RedditAccount>(selection, &overrides, config)?,
                overrides,
            )
        }
        (false, Some(SyncSource::Github(mut args))) => {
            let (account, all) = (args.account.take(), args.all);
            let selection = Selection::new(account.as_deref(), all)?;
            let overrides = SyncOverrides::from(args).with_top_level_hook(cmd.on_auth_failure);
            (
                build_jobs::<GitHubAccount>(selection, &overrides, config)?,
                overrides,
            )
        }
        (false, Some(SyncSource::Hackernews(mut args))) => {
            let (account, all) = (args.account.take(), args.all);
            let selection = Selection::new(account.as_deref(), all)?;
            let overrides = SyncOverrides::from(args).with_top_level_hook(cmd.on_auth_failure);
            (
                build_jobs::<HackerNewsAccount>(selection, &overrides, config)?,
                overrides,
            )
        }
        (false, None) => bail!("specify a source (e.g. `sync reddit`) or pass --all"),
    };
    Ok(SyncPlan {
        jobs: built.targets,
        overrides,
        skipped: built.skipped,
    })
}

/// Fetch every source once, concurrently on one task, then write each destination the
/// drafts it lacks, merged and deduplicated, in turn: writes are rate-limited.
async fn run_sync_jobs(
    jobs: Vec<SyncJob>,
    mut run: AllRun,
    destinations: &[OpenDestination],
    mode: WriteMode,
) -> Result<()> {
    info!(
        "syncing {} account(s) to {} destination(s)",
        jobs.len(),
        destinations.len()
    );
    let now = time::OffsetDateTime::now_utc();
    let fetched = futures::future::join_all(jobs.iter().map(|job| job.fetch(destinations))).await;

    let mut per_job: Vec<(&SyncJob, Vec<BookmarkDraft>)> = Vec::new();
    for (job, result) in jobs.iter().zip(fetched) {
        match result {
            Ok(drafts) => per_job.push((job, drafts)),
            Err(e) => {
                let hook = job.hook.as_deref();
                let error = naming_source_sync(&job.label, || handle_source_err(e, hook))
                    .context(job.label.clone());
                run.record(&job.label, Err(error));
            }
        }
    }

    for destination in destinations {
        let write = async {
            let new = per_job
                .iter()
                .map(|(job, drafts)| new_drafts(job, drafts, destination, now))
                .collect();
            let merged = sync::merge_deduped(new);
            info!(
                "{} new bookmark(s) to write{}",
                merged.len(),
                if mode.is_dry_run() { " (dry run)" } else { "" }
            );
            print_heading(mode, &destination.label);
            let outcome = sync::write_drafts(&destination.client, &merged, mode).await;
            if !mode.is_dry_run() {
                info!("wrote {}, failed {}", outcome.written, outcome.failed);
            }
            outcome
        };
        let outcome = naming_destination(&destination.label, write).await;
        run.record_unwritten(&destination.label, outcome.failed, outcome.left);
        if outcome.tried_once + outcome.left > 0 {
            let repeat_with = |job: &SyncJob| {
                let settings = job.settings.on(&destination.tiers).job_settings();
                match settings.limit {
                    SyncLimit::Auto => None,
                    SyncLimit::All => Some(RepeatWith::LimitAll),
                    SyncLimit::Max(_) => Some(RepeatWith::SameLimit),
                }
            };
            run.repeat_with = run
                .repeat_with
                .max(jobs.iter().filter_map(repeat_with).max());
        }
    }
    run.finish()
}

/// The drafts of `job` that `destination` lacks, with the settings it writes them with.
fn new_drafts(
    job: &SyncJob,
    drafts: &[BookmarkDraft],
    destination: &OpenDestination,
    now: time::OffsetDateTime,
) -> Vec<BookmarkDraft> {
    let settings = job.settings.on(&destination.tiers).job_settings();
    let new = sync::prepare_new_drafts(
        &job.client,
        drafts.to_vec(),
        &destination.bookmarks,
        &settings,
        now,
    );
    naming_source_sync(&job.label, || {
        info!("fetched {}, {} new after dedup", drafts.len(), new.len());
    });
    new
}

// --- backup ------------------------------------------------------------------

/// Snapshot every selected service, replacing the previous snapshot in place.
pub async fn run_backup(mut cmd: BackupCmd, config: &Config) -> Result<()> {
    let (top_out, top_mode) = (cmd.out.out.take(), WriteMode::from(cmd.dry_run));
    let plan = build_backup_plan(cmd, config)?;
    let dir = resolve_backup_dir([plan.out, top_out], config)?;
    let mode = top_mode.or(plan.mode);
    back_up(plan.jobs, plan.skipped, &dir, mode).await
}

/// Run every job into `dir`, then the manifest; any skipped or failed target fails it.
async fn back_up(
    jobs: Vec<BackupJob>,
    skipped: Vec<SkippedTarget>,
    dir: &Path,
    mode: WriteMode,
) -> Result<()> {
    backup::check_stem_collisions(jobs.iter().map(|job| job.stem.as_str()))?;
    backup::check_backup_dir(dir)?;
    if !mode.is_dry_run() {
        backup::start_run(dir)?;
    }

    let mut run = AllRun::default();
    let mut entries = Vec::new();
    let mut removed = Vec::new();
    let mut failed = run.record_skipped(skipped, "was skipped");
    // Sequential, unlike `sync`: writes are local, so concurrency only adds API pressure
    // and interleaves the dry-run output.
    for job in &jobs {
        let work = async {
            info!("backing up");
            backup::run_job(&job.client, &job.stem, dir, mode)
                .await
                .map_err(|e| handle_source_err(e, job.hook.as_deref()))
        };
        let result = job.naming(work).await;
        match result {
            Ok(outcome) => {
                // Recorded even when untrustworthy: it replaced these files either way, and
                // the merged manifest would keep the stale entries. The reason goes on each
                // entry too, since a later run of another target rewrites `failed`.
                entries.extend(outcome.written.into_iter().map(|mut e| {
                    e.unusable.clone_from(&outcome.unusable);
                    e
                }));
                removed.extend(outcome.removed);
                if let Some(reason) = outcome.unusable {
                    failed.push(job.label.clone());
                    let error = anyhow!("{}: backing up: {reason}", job.label);
                    run.record(&job.label, Err(error));
                }
            }
            Err(e) => {
                failed.push(job.label.clone());
                let error = e.context(format!("{}: backing up", job.label));
                run.record(&job.label, Err(error));
            }
        }
    }

    if mode.is_dry_run() {
        outln!("[dry-run] {} file(s) would be written.", entries.len());
    } else {
        // Even on a partial run: a failed target's previous files are still there, and the
        // manifest is what stops them passing as this run's.
        let now = timefmt::to_rfc3339(time::OffsetDateTime::now_utc()).unwrap_or_default();
        backup::write_manifest(dir, &entries, &removed, &failed, &now)?;
        info!(
            "backed up {} file(s) to {}",
            entries.len() + 1,
            dir.display()
        );
    }
    run.finish()
}

/// The snapshot directory: `--out`, given after or before the target, else
/// `[backup].directory`. No built-in default: a snapshot in an unexpected directory is
/// worse than an error. An empty `--out` is refused, not skipped.
fn resolve_backup_dir(flags: [Option<String>; 2], config: &Config) -> Result<PathBuf> {
    if flags.iter().flatten().any(|dir| dir.trim().is_empty()) {
        bail!("`--out` must not be empty");
    }
    first_nonempty(flags.into_iter().chain([config.backup.directory.clone()]))
        .map(PathBuf::from)
        .context("no backup directory (pass --out DIR or set [backup].directory in the config)")
}

// --- cleanup -----------------------------------------------------------------

pub async fn run_cleanup(mut cmd: CleanupCmd, config: &Config) -> Result<()> {
    let mode = WriteMode::from(cmd.dry_run);
    let merge = cmd.merge_duplicates();
    let top_destination = cmd.destination.destination.take();
    let (destinations, token_flag, cleanup, mode) = match (cmd.all, cmd.source) {
        (true, Some(_)) => bail!("--all cannot be combined with a source subcommand"),
        (true, None) => {
            let destinations = Destination::select(config, top_destination.as_deref(), None)?;
            return run_cleanup_all(&destinations, mode, merge, &cmd.dates, config).await;
        }
        (false, Some(CleanupSource::Reddit(mut args))) => {
            let name = top_destination.or_else(|| args.destination.destination.take());
            let token_flag = args.pinboard_token.take();
            let destinations = Destination::select(config, name.as_deref(), token_flag.as_deref())?;
            let target = source_cleanup_target::<RedditAccount>(
                args.account.as_deref(),
                &args.dates.with_top_level(&cmd.dates),
                &destinations,
                config,
            )?;
            let mode = mode.or(args.dry_run.into());
            let overrides = RedditCleanupOverrides::from(args);
            let cleanup = target.build(config, |account, dates| {
                RedditCleanup::build(account, overrides.clone(), dates, config)
                    .map(CleanupPass::Reddit)
            })?;
            (destinations, token_flag, cleanup, mode)
        }
        (false, Some(CleanupSource::Github(mut args))) => {
            let name = top_destination.or_else(|| args.destination.destination.take());
            let token_flag = args.pinboard_token.take();
            let destinations = Destination::select(config, name.as_deref(), token_flag.as_deref())?;
            let target = source_cleanup_target::<GitHubAccount>(
                args.account.as_deref(),
                &args.dates.with_top_level(&cmd.dates),
                &destinations,
                config,
            )?;
            let lookups = Lookups::default();
            let cleanup = target.build(config, |account, dates| {
                let token = args.github_token.clone();
                GitHubCleanup::build(account, token, dates, config, &lookups)
                    .map(CleanupPass::GitHub)
            })?;
            let mode = mode.or(args.dry_run.into());
            (destinations, token_flag, cleanup, mode)
        }
        (false, Some(CleanupSource::Hackernews(mut args))) => {
            let name = top_destination.or_else(|| args.destination.destination.take());
            let token_flag = args.pinboard_token.take();
            let destinations = Destination::select(config, name.as_deref(), token_flag.as_deref())?;
            let target = source_cleanup_target::<HackerNewsAccount>(
                args.account.as_deref(),
                &args.dates.with_top_level(&cmd.dates),
                &destinations,
                config,
            )?;
            let mode = mode.or(args.dry_run.into());
            let overrides = HackerNewsCleanupOverrides::from(args);
            let cleanup = target.build(config, |account, dates| {
                HackerNewsCleanup::build(account, overrides.clone(), dates)
                    .map(CleanupPass::HackerNews)
            })?;
            (destinations, token_flag, cleanup, mode)
        }
        (false, None) => bail!("specify a source (e.g. `cleanup reddit`) or pass --all"),
    };
    let open = async |d: &Destination| d.open(TokenFlag::Taken(token_flag.as_deref())).await;
    run_cleanup_source(&destinations, open, &cleanup, mode, merge).await
}

/// `cleanup --all`: a pass per source, as its first account, since the bookmarks are
/// shared. A source whose pass can't be built is counted failed and the others still run.
async fn run_cleanup_all(
    destinations: &[Destination<'_>],
    mode: WriteMode,
    merge: Option<bool>,
    flags: &DateFlags,
    config: &Config,
) -> Result<()> {
    if !config.has_accounts() {
        bail!("cleanup --all requires a --config with at least one configured account");
    }
    let github = cleanup_all_target::<GitHubAccount>(flags, destinations, config)?;
    let reddit = cleanup_all_target::<RedditAccount>(flags, destinations, config)?;
    let hackernews = cleanup_all_target::<HackerNewsAccount>(flags, destinations, config)?;
    let lookups = Lookups::default();
    let built = [
        github.map(|target| {
            let cleanup = target.build(config, |account, dates| {
                GitHubCleanup::build(account, None, dates, config, &lookups)
                    .map(CleanupPass::GitHub)
            });
            (target.label(), cleanup)
        }),
        reddit.map(|target| {
            let cleanup = target.build(config, |account, dates| {
                RedditCleanup::build(account, RedditCleanupOverrides::default(), dates, config)
                    .map(CleanupPass::Reddit)
            });
            (target.label(), cleanup)
        }),
        hackernews.map(|target| {
            let cleanup = target.build(config, |account, dates| {
                HackerNewsCleanup::build(account, HackerNewsCleanupOverrides::default(), dates)
                    .map(CleanupPass::HackerNews)
            });
            (target.label(), cleanup)
        }),
    ];
    let mut run = AllRun::default();
    let mut cleanups = Vec::new();
    for (label, cleanup) in built.into_iter().flatten() {
        run.record(&label, cleanup.map(|cleanup| cleanups.push(cleanup)));
    }
    let open = async |destination: &Destination| destination.open(TokenFlag::NotTaken).await;
    clean_up_all(destinations, open, &cleanups, run, mode, merge).await
}

/// Run every one of `cleanups` over each destination, read with `open` just before its
/// passes, which overwrite and delete.
async fn clean_up_all(
    destinations: &[Destination<'_>],
    open: impl AsyncFn(&Destination) -> Result<OpenDestination>,
    cleanups: &[SourceCleanup],
    mut run: AllRun,
    mode: WriteMode,
    merge: Option<bool>,
) -> Result<()> {
    if cleanups.is_empty() {
        return run.finish();
    }
    for (index, destination) in destinations.iter().enumerate() {
        let opened = read(destination, &open).await;
        let Some(open) = reachable(opened, destination, destinations.len(), &mut run)? else {
            continue;
        };
        // One store for all the passes: each plans against what the one before left.
        let store = start_cleanup(
            &open.client,
            &open.label,
            open.bookmarks,
            mode,
            destination.on_duplicate(merge),
        );
        for cleanup in cleanups {
            // The pass it gave up in has failed the run already.
            if store.has_given_up() {
                break;
            }
            let result = cleanup.run(index, &open.label, &store).await;
            run.record_on(Some(&open.label), &cleanup.label, result);
        }
    }
    run.finish()
}

/// The store for the cleanup passes over the destination `label`, which holds `bookmarks`.
fn start_cleanup<'a>(
    client: &'a DestinationClient,
    label: &str,
    bookmarks: Vec<Bookmark>,
    mode: WriteMode,
    on_duplicate: OnDuplicate,
) -> CleanupStore<'a, DestinationClient> {
    print_heading(mode, label);
    naming_destination_sync(label, || {
        CleanupStore::new(client, AccountView::new(bookmarks), mode, on_duplicate)
    })
}

/// Name the destination a dry run's lines are about.
fn print_heading(mode: WriteMode, label: &str) {
    if mode.is_dry_run() {
        outln!("{label}:");
    }
}

/// `cleanup <source>` over `destinations`, each read with `open` just before its pass. With
/// only one, its error is the run's own.
async fn run_cleanup_source(
    destinations: &[Destination<'_>],
    open: impl AsyncFn(&Destination) -> Result<OpenDestination>,
    cleanup: &SourceCleanup,
    mode: WriteMode,
    merge: Option<bool>,
) -> Result<()> {
    let mut run = AllRun::default();
    for (index, destination) in destinations.iter().enumerate() {
        let opened = read(destination, &open).await;
        let Some(open) = reachable(opened, destination, destinations.len(), &mut run)? else {
            continue;
        };
        let store = start_cleanup(
            &open.client,
            &open.label,
            open.bookmarks,
            mode,
            destination.on_duplicate(merge),
        );
        let result = cleanup.run(index, &open.label, &store).await;
        if destinations.len() == 1 {
            return result;
        }
        run.record_on(Some(&open.label), &cleanup.label, result);
    }
    run.finish()
}

/// One source's cleanup, resolved before any destination is read so a refused run doesn't
/// spend a `posts/all`: its account (`None` for the implicit CLI one), and its dates on
/// each destination, in the run's order.
struct CleanupTarget<'a, A> {
    account: Option<&'a A>,
    dates: Vec<DateOpts>,
}

impl<A: SourceAccount> CleanupTarget<'_, A> {
    fn label(&self) -> String {
        source_label(self.account)
    }

    /// The pass for each destination, through `build_pass`, whose error names the account.
    fn build(
        &self,
        config: &Config,
        build_pass: impl Fn(Option<&A>, DateOpts) -> Result<CleanupPass>,
    ) -> Result<SourceCleanup> {
        let label = self.label();
        let build_all = || {
            self.dates
                .iter()
                .map(|dates| build_pass(self.account, *dates))
                .collect::<Result<_>>()
        };
        let passes = naming_source_sync(&label, build_all).with_context(|| label.clone())?;
        Ok(SourceCleanup {
            label,
            hook: HookOnce::new(cleanup_hook(self.account, config)),
            passes,
        })
    }
}

/// `A`'s [`CleanupTarget`] run as `account`. `pass` names the run in a refusal.
fn cleanup_target<'a, A: SourceAccount>(
    pass: &str,
    account: Option<&'a A>,
    flags: &DateFlags,
    destinations: &[Destination],
    config: &Config,
) -> Result<CleanupTarget<'a, A>> {
    let tiers = SourceTiers::new(flags.into(), account, config);
    let source = source_label(account);
    let dates = destinations
        .iter()
        .map(|destination| {
            let dates = tiers.on(&destination.tiers()).dates();
            dates.check_redating(&format!("{}: {source}: {pass}", destination.label()))?;
            Ok(dates.opts())
        })
        .collect::<Result<_>>()?;
    Ok(CleanupTarget { account, dates })
}

/// The [`CleanupTarget`] of `cleanup <source> [account]`: the account `name`, else the
/// first, else the implicit CLI one.
fn source_cleanup_target<'a, A: SourceAccount>(
    name: Option<&str>,
    flags: &DateFlags,
    destinations: &[Destination],
    config: &'a Config,
) -> Result<CleanupTarget<'a, A>> {
    let account = config::select_account(A::configured(config), name)?;
    let pass = format!("`cleanup {}`", A::SOURCE);
    cleanup_target(&pass, account, flags, destinations, config)
}

/// The [`CleanupTarget`] of `A`'s `cleanup --all` pass, as its first account, or `None`.
fn cleanup_all_target<'a, A: SourceAccount>(
    flags: &DateFlags,
    destinations: &[Destination],
    config: &'a Config,
) -> Result<Option<CleanupTarget<'a, A>>> {
    let Some(account) = A::configured(config).first() else {
        return Ok(None);
    };
    cleanup_target(
        "`cleanup --all`",
        Some(account),
        flags,
        destinations,
        config,
    )
    .map(Some)
}

/// One source's cleanup, ready to run: a pass per destination, in the run's order, whose
/// settings can differ, and one hook for them all.
struct SourceCleanup {
    /// [`source_label`] of the account it runs as.
    label: String,
    hook: HookOnce,
    passes: Vec<CleanupPass>,
}

impl SourceCleanup {
    /// Run the pass of the run's destination number `index`, named `on`, over its `store`.
    async fn run<S: BookmarkStore + AccountState>(
        &self,
        index: usize,
        on: &str,
        store: &S,
    ) -> Result<()> {
        let Self {
            label,
            hook,
            passes,
        } = self;
        let pass = passes
            .get(index)
            .with_context(|| format!("no cleanup pass for {on}"))?;
        let run = naming_destination(on, naming_source(label, pass.run(store)));
        run.await.map_err(|e| {
            naming_source_sync(label, || hook.handle_source_err(e))
                .context(format!("{on}: {label}: cleaning up"))
        })
    }
}

/// One source's pass over one destination.
enum CleanupPass {
    GitHub(GitHubCleanup),
    Reddit(RedditCleanup),
    HackerNews(HackerNewsCleanup),
}

impl CleanupPass {
    async fn run<S: BookmarkStore + AccountState>(&self, store: &S) -> Result<(), SourceError> {
        expect_source();
        match self {
            Self::GitHub(pass) => pass.run(store).await,
            Self::Reddit(pass) => pass.run(store).await,
            Self::HackerNews(pass) => pass.run(store).await,
        }
    }
}

/// A GitHub cleanup pass: its client, every account's tag config and its dates.
struct GitHubCleanup {
    client: GitHubClient,
    configured: Vec<GitHubConfig>,
    dates: DateOpts,
}

impl GitHubCleanup {
    fn build(
        account: Option<&GitHubAccount>,
        token_flag: Option<String>,
        dates: DateOpts,
        config: &Config,
        lookups: &Lookups,
    ) -> Result<Self> {
        let token = require_github_token(token_flag, account)?;
        let client = GitHubClient::new(
            token,
            GitHubConfig::resolve(account, &config.defaults.github),
        )?;
        Ok(Self::with_client(client.sharing(lookups), dates, config))
    }

    /// The pass with `client` already built.
    fn with_client(client: GitHubClient, dates: DateOpts, config: &Config) -> Self {
        Self {
            client,
            configured: config
                .github
                .iter()
                .map(|account| GitHubConfig::resolve(Some(account), &config.defaults.github))
                .collect(),
            dates,
        }
    }

    async fn run<S: BookmarkStore + AccountState>(&self, store: &S) -> Result<(), SourceError> {
        github::cleanup::run(store, &self.client, self.dates, &self.configured).await
    }
}

/// A Reddit cleanup pass: its options, and an `/api/info` client when a step needs one.
struct RedditCleanup {
    opts: reddit::cleanup::RedditCleanupOpts,
    client: Option<RedditInfoClient>,
}

impl RedditCleanup {
    fn build(
        account: Option<&RedditAccount>,
        overrides: RedditCleanupOverrides,
        dates: DateOpts,
        config: &Config,
    ) -> Result<Self> {
        let opts = reddit::cleanup::RedditCleanupOpts {
            mark_nsfw: overrides.mark_nsfw,
            fix_titles: overrides.fix_titles,
            config: account.map(RedditConfig::from).unwrap_or_default(),
            dates,
            configured: config.reddit.iter().map(RedditConfig::from).collect(),
        };

        let client = if opts.needs_post_info() {
            let cookie = resolve_reddit_cookie(overrides.cookie, account)
                .with_context(missing_reddit_cookie)?;
            let username = SecretSpec::REDDIT_USERNAME
                .resolve_optional(
                    None,
                    account
                        .map(RedditAccount::username_setting)
                        .unwrap_or_default(),
                )
                .map(|username| username.value);
            Some(RedditInfoClient::new(cookie, username)?)
        } else {
            None
        };
        Ok(Self { opts, client })
    }

    async fn run<S: BookmarkStore + AccountState>(&self, store: &S) -> Result<(), SourceError> {
        reddit::cleanup::run(store, self.client.as_ref(), &self.opts).await
    }
}

/// The HackerNews tag config, with `--tag-link` over `tag_link`, checked for whitespace and
/// commas as the config value is: Pinboard would split a marker with a space, and it would
/// match nothing. Unlike that value, it may be over linkding's limit.
fn resolve_hackernews_cleanup_config(
    account: Option<&HackerNewsAccount>,
    link_tag: Option<String>,
) -> Result<HackerNewsConfig> {
    let mut hn_config = account.map(HackerNewsConfig::from).unwrap_or_default();
    if let Some(tag) = link_tag {
        config::check_taggable("`--tag-link`", &tag)?;
        hn_config.link_tag = tag;
    }
    Ok(hn_config)
}

/// A HackerNews cleanup pass: its options and Algolia client.
struct HackerNewsCleanup {
    opts: HackerNewsCleanupOpts,
    client: AlgoliaClient,
}

impl HackerNewsCleanup {
    fn build(
        account: Option<&HackerNewsAccount>,
        overrides: HackerNewsCleanupOverrides,
        dates: DateOpts,
    ) -> Result<Self> {
        Ok(Self {
            opts: HackerNewsCleanupOpts {
                link_discussions: overrides.link_discussions,
                dates,
                config: resolve_hackernews_cleanup_config(account, overrides.link_tag)?,
            },
            client: AlgoliaClient::new()?,
        })
    }

    async fn run<S: BookmarkStore + AccountState>(&self, store: &S) -> Result<(), SourceError> {
        hackernews::cleanup::run(store, &self.client, &self.opts).await
    }
}

#[cfg(test)]
mod tests;

/// Tests that need a socket; the flake skips `net_tests` in the Nix build sandbox.
#[cfg(test)]
mod net_tests;
