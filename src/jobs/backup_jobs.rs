//! `backup` jobs, one per target: a client that can [`dump`](BackupSource::dump) and the
//! stem its files are named by. Built through [`SourceAccount`] as `sync` jobs are, so
//! account selection and the secret ladder match, with Pinboard and linkding as more targets.

use std::future::Future;

use anyhow::{bail, Context, Result};
use log::warn;

use super::{
    build_every, build_job, build_selected, Built, Selection, SkippedTarget, SourceAccount,
    SourceClient, SyncJob, SyncOverrides,
};
use crate::backup::{self, BackupSource};
use crate::bookmark::WriteMode;
use crate::cli::{BackupCmd, BackupTarget};
use crate::config::{
    self, Config, GitHubAccount, HackerNewsAccount, LinkdingAccount, RedditAccount,
};
use crate::destination::{Destination, DestinationClient, TokenFlag};
use crate::hook::on_auth_failure_from_env;
use crate::linkding::LinkdingClient;
use crate::log_context::{
    expect_destination, naming_destination, naming_destination_sync, naming_source,
};
use crate::source::SourceError;

/// One backup target: which client to dump and what to name its files.
pub struct BackupJob {
    pub client: BackupClient,
    /// Filename stem, e.g. `reddit-main` or `pinboard`.
    pub stem: String,
    pub label: String,
    pub hook: Option<String>,
}

impl BackupJob {
    /// Run `work`, whose log lines are about this job's source account or destination.
    pub async fn naming<T>(&self, work: impl Future<Output = T>) -> T {
        if self.client.is_destination() {
            naming_destination(&self.label, work).await
        } else {
            naming_source(&self.label, work).await
        }
    }
}

/// A backup target's client: a destination is no `Source`, so it can't join `SourceClient`.
pub enum BackupClient {
    /// Boxed: a `SourceClient` is several times a `DestinationClient`'s size.
    Source(Box<SourceClient>),
    Destination(DestinationClient),
    Linkding(LinkdingClient),
}

impl BackupClient {
    const fn is_destination(&self) -> bool {
        match self {
            Self::Source(_) => false,
            Self::Destination(_) | Self::Linkding(_) => true,
        }
    }
}

impl BackupSource for BackupClient {
    async fn dump(&self) -> Result<backup::BackupDump, SourceError> {
        if self.is_destination() {
            expect_destination();
        }
        match self {
            Self::Source(c) => c.dump().await,
            Self::Destination(c) => c.dump().await,
            Self::Linkding(c) => c.dump().await,
        }
    }
}

/// What a `backup` invocation resolves to: its jobs, what it couldn't cover, and its
/// target's own `--out` and `--dry-run`.
pub struct BackupPlan {
    pub jobs: Vec<BackupJob>,
    /// Targets that couldn't be built, each a failure, so the run can't pass as complete.
    pub skipped: Vec<SkippedTarget>,
    pub out: Option<String>,
    pub mode: WriteMode,
}

pub fn build_backup_plan(cmd: BackupCmd, config: &Config) -> Result<BackupPlan> {
    match (cmd.all, cmd.target) {
        (true, Some(_)) => bail!("--all cannot be combined with a target subcommand"),
        (true, None) => build_all_backup_plan(config),
        (false, Some(BackupTarget::Reddit(mut args))) => {
            let (account, out, mode) = (
                args.account.take(),
                args.out.out.take(),
                args.dry_run.into(),
            );
            build_source_backup_plan::<RedditAccount>(
                Selection::new(account.as_deref(), args.all)?,
                &SyncOverrides::from(args),
                out,
                mode,
                config,
            )
        }
        (false, Some(BackupTarget::Github(mut args))) => {
            let (account, out, mode) = (
                args.account.take(),
                args.out.out.take(),
                args.dry_run.into(),
            );
            build_source_backup_plan::<GitHubAccount>(
                Selection::new(account.as_deref(), args.all)?,
                &SyncOverrides::from(args),
                out,
                mode,
                config,
            )
        }
        (false, Some(BackupTarget::Hackernews(mut args))) => {
            let (account, out, mode) = (
                args.account.take(),
                args.out.out.take(),
                args.dry_run.into(),
            );
            build_source_backup_plan::<HackerNewsAccount>(
                Selection::new(account.as_deref(), args.all)?,
                &SyncOverrides::from(args),
                out,
                mode,
                config,
            )
        }
        (false, Some(BackupTarget::Pinboard(args))) => {
            let token_flag = args.pinboard_token.as_deref();
            let destinations =
                Destination::select_pinboard(config, args.account.as_deref(), token_flag)?;
            let Built { targets, skipped } = match destinations.as_slice() {
                [only] => Built::one(
                    build_destination_backup_job(only, |each| {
                        each.client(TokenFlag::Taken(token_flag))
                    })
                    .with_context(|| only.label())?,
                ),
                several => build_destination_backup_jobs(several, |each| {
                    each.client(TokenFlag::Taken(token_flag))
                }),
            };
            Ok(BackupPlan {
                jobs: targets,
                skipped,
                out: args.out.out,
                mode: args.dry_run.into(),
            })
        }
        (false, Some(BackupTarget::Linkding(args))) => {
            let entries: Vec<&LinkdingAccount> = config
                .linkding
                .iter()
                .filter(|entry| {
                    args.account
                        .as_deref()
                        .is_none_or(|name| entry.name() == name)
                })
                .collect();
            let Built { targets, skipped } = match (entries.as_slice(), args.account) {
                ([], Some(name)) => bail!("no linkding account named '{name}' configured"),
                ([], None) => bail!("no `[[linkding]]` entry is configured"),
                ([only], _) => Built::one(
                    build_linkding_backup_job(only, config).with_context(|| only.label())?,
                ),
                (several, _) => build_linkding_backup_jobs(several, config),
            };
            Ok(BackupPlan {
                jobs: targets,
                skipped,
                out: args.out.out,
                mode: args.dry_run.into(),
            })
        }
        (false, None) => bail!("specify a target (e.g. `backup pinboard`) or pass --all"),
    }
}

/// The plan of `backup --all`: every account of every source, then every destination, with
/// what couldn't be built skipped.
fn build_all_backup_plan(config: &Config) -> Result<BackupPlan> {
    let overrides = SyncOverrides {
        on_auth_failure: on_auth_failure_from_env(),
        ..SyncOverrides::default()
    };
    let sources = build_every::<RedditAccount, _>(&overrides, config, build_backup_job)
        .and(build_every::<GitHubAccount, _>(
            &overrides,
            config,
            build_backup_job,
        ))
        .and(build_every::<HackerNewsAccount, _>(
            &overrides,
            config,
            build_backup_job,
        ));
    let mut plan = BackupPlan {
        jobs: sources.targets,
        skipped: sources.skipped,
        out: None,
        mode: WriteMode::Live,
    };
    let destinations = if config.means_pinboard() {
        Destination::select_pinboard(config, None, None).unwrap_or_else(|reason| {
            plan.skipped.push(SkippedTarget {
                label: "pinboard".into(),
                reason,
            });
            Vec::new()
        })
    } else {
        Vec::new()
    };
    let linkding: Vec<&LinkdingAccount> = config.linkding.iter().collect();
    let built =
        build_destination_backup_jobs(&destinations, |each| each.client(TokenFlag::NotTaken))
            .and(build_linkding_backup_jobs(&linkding, config));
    let nothing_configured = config.pinboard.is_empty() && config.linkding.is_empty();
    if nothing_configured && plan.jobs.is_empty() && plan.skipped.is_empty() {
        if let Some(SkippedTarget { reason, .. }) = built.skipped.first() {
            bail!("backup --all found nothing to back up: no account is configured, and {reason}");
        }
    }
    // Never silent: an unprovisioned sops secret would quietly drop an account from a
    // nightly run that still exits 0. A failed target makes the manifest incomplete.
    for target in &built.skipped {
        warn!("{}: NOT in this `backup --all` snapshot", target.label);
    }
    plan.jobs.extend(built.targets);
    plan.skipped.extend(built.skipped);
    Ok(plan)
}

/// The backup plan for one source's `selection`, through `build_job` as in `sync`.
fn build_source_backup_plan<A: SourceAccount>(
    selection: Selection,
    overrides: &SyncOverrides,
    out: Option<String>,
    mode: WriteMode,
    config: &Config,
) -> Result<BackupPlan> {
    let Built { targets, skipped } =
        build_selected(selection, overrides, config, build_backup_job::<A>)?;
    Ok(BackupPlan {
        jobs: targets,
        skipped,
        out,
        mode,
    })
}

/// One account's `SyncJob` as a backup job, without the settings only a write uses.
fn build_backup_job<A: SourceAccount>(
    account: Option<&A>,
    overrides: &SyncOverrides,
    config: &Config,
) -> Result<BackupJob> {
    let SyncJob {
        client,
        label,
        hook,
        settings: _,
    } = build_job(account, overrides, config)?;
    Ok(BackupJob {
        stem: format!(
            "{}-{}",
            A::SOURCE,
            backup::slug(account.and_then(config::Account::account_name))
        ),
        label,
        hook,
        client: BackupClient::Source(Box::new(client)),
    })
}

/// A backup job per destination, with the client `client_of` gives it; one with no token is
/// skipped, so the rest still run.
fn build_destination_backup_jobs(
    destinations: &[Destination],
    client_of: impl Fn(&Destination) -> Result<DestinationClient>,
) -> Built<BackupJob> {
    let mut built = Built::none();
    for destination in destinations {
        match build_destination_backup_job(destination, &client_of) {
            Ok(job) => built.targets.push(job),
            Err(reason) => built.skipped.push(SkippedTarget {
                label: destination.label(),
                reason,
            }),
        }
    }
    built
}

/// A backup job per linkding entry; one with no token is skipped, so the rest still run.
fn build_linkding_backup_jobs(entries: &[&LinkdingAccount], config: &Config) -> Built<BackupJob> {
    let mut built = Built::none();
    for entry in entries {
        match build_linkding_backup_job(entry, config) {
            Ok(job) => built.targets.push(job),
            Err(reason) => built.skipped.push(SkippedTarget {
                label: entry.label(),
                reason,
            }),
        }
    }
    built
}

fn build_linkding_backup_job(entry: &LinkdingAccount, config: &Config) -> Result<BackupJob> {
    let label = entry.label();
    let new_client = || LinkdingClient::new(entry, &config.defaults.linkding);
    let client = naming_destination_sync(&label, new_client)?;
    Ok(BackupJob {
        client: BackupClient::Linkding(client),
        stem: entry.backup_stem(),
        label,
        hook: None,
    })
}

fn build_destination_backup_job(
    destination: &Destination,
    client_of: impl Fn(&Destination) -> Result<DestinationClient>,
) -> Result<BackupJob> {
    let label = destination.label();
    let client = naming_destination_sync(&label, || client_of(destination))?;
    Ok(BackupJob {
        client: BackupClient::Destination(client),
        stem: destination.backup_stem(),
        label,
        hook: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::OutFlag;
    use crate::log_context::expect_source;
    use crate::secrets::FakeSecretEnv;

    fn backup_all() -> BackupCmd {
        BackupCmd {
            all: true,
            dry_run: false,
            out: OutFlag::default(),
            target: None,
        }
    }

    fn reddit_account() -> RedditAccount {
        RedditAccount {
            username: Some("alice".into()),
            cookie: Some("reddit_session=x".into()),
            ..Default::default()
        }
    }

    #[test]
    fn backup_all_takes_the_hook_from_on_auth_failure_env() {
        let _env = crate::secrets::FakeSecretEnv::set(&[(
            "SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE",
            "env-hook",
        )]);
        let config = Config {
            reddit: vec![reddit_account()],
            ..Default::default()
        };
        let plan = build_backup_plan(backup_all(), &config).expect("plans");
        assert_eq!(plan.jobs[0].hook.as_deref(), Some("env-hook"));
    }

    #[tokio::test]
    async fn a_job_names_its_account_as_the_source_or_destination_it_is() {
        let config = Config::parse(
            "[[reddit]]\nusername = \"alice\"\ncookie = \"reddit_session=x\"\n\
             [[pinboard]]\ntoken = \"a:x\"\n\
             [[linkding]]\nurl = \"http://127.0.0.1:1\"\ntoken = \"x\"\n",
        )
        .unwrap();
        let plan = build_backup_plan(backup_all(), &config).expect("plans");
        assert_eq!(plan.jobs.len(), 3);
        for job in &plan.jobs {
            let expect = match job.client {
                BackupClient::Source(_) => expect_source,
                BackupClient::Destination(_) | BackupClient::Linkding(_) => expect_destination,
            };
            job.naming(async { expect() }).await;
        }
    }

    /// A source account that could not be built still makes it a run with sources, so a
    /// missing Pinboard token is counted against it too rather than passing unnoticed.
    #[test]
    fn backup_all_with_only_unbuilt_sources_still_counts_the_missing_pinboard_token() {
        let config = Config {
            github: vec![GitHubAccount {
                name: Some("home".into()),
                ..GitHubAccount::default()
            }],
            ..Default::default()
        };
        let plan = build_backup_plan(backup_all(), &config).expect("plans");
        let skipped: Vec<&str> = plan.skipped.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(skipped, ["github[home]", "pinboard"]);
        assert!(plan.jobs.is_empty(), "nothing could be built");
    }

    #[test]
    fn backup_all_says_what_to_do_with_a_pinboard_token_no_longer_read() {
        let _env = FakeSecretEnv::set(&[("PINBOARD_TOKEN", "user:SECRET")]);
        let hint = "$PINBOARD_TOKEN is set, but only read if the config says";

        let error = build_backup_plan(backup_all(), &Config::default())
            .err()
            .expect("nothing to back up");
        assert!(error.to_string().contains(hint), "{error}");
        assert!(!error.to_string().contains("--pinboard-token"), "{error}");

        let config = Config {
            hackernews: vec![HackerNewsAccount {
                username: Some("alice".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let plan = build_backup_plan(backup_all(), &config).expect("plans");
        assert_eq!(plan.jobs.len(), 1);
        let reasons: Vec<String> = plan.skipped.iter().map(|t| t.reason.to_string()).collect();
        assert!(
            matches!(&reasons[..], [reason] if reason.contains(hint)),
            "{reasons:?}"
        );
    }

    #[test]
    fn backup_all_with_no_account_and_no_pinboard_token_has_nothing_to_back_up() {
        let error = build_backup_plan(backup_all(), &Config::default())
            .err()
            .expect("nothing to back up");
        assert!(
            error
                .to_string()
                .starts_with("backup --all found nothing to back up"),
            "{error}"
        );
    }
}
