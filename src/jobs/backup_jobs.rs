//! `backup` jobs, one per target: a client that can [`dump`](BackupSource::dump) and the
//! stem its files are named by. Built through [`SourceAccount`] as `sync` jobs are, so
//! account selection and the secret ladder match, with Pinboard and linkding as more targets.

use std::future::Future;
use std::path::Path;

use anyhow::{Context, Result, bail};
use log::warn;

use super::{
    Built, Selection, SkippedTarget, SourceAccount, SourceClient, SyncJob, SyncOverrides,
    build_every, build_job, build_selected, refuse_secret_flag_for_several,
};
use crate::backup::{self, BackupSource};
use crate::bookmark::WriteMode;
use crate::cli::{BackupCmd, BackupTarget};
use crate::config::{self, Config, GitHubAccount, HackerNewsAccount, RedditAccount};
use crate::destination::{Destination, DestinationClient, TokenFlag};
use crate::hook::on_auth_failure_from_env;
use crate::log_context::{
    expect_destination, naming_destination, naming_destination_sync, naming_source,
};
use crate::secrets::SecretRung;
use crate::source::SourceError;

/// One backup target: which client to dump and what to name its files.
pub struct BackupJob {
    pub client: BackupClient,
    /// Filename stem, e.g. `reddit-main` or `pinboard`.
    pub stem: String,
    pub label: String,
    pub hook: Option<String>,
    /// Why a flag may name another user than the account's, whose files the job writes.
    pub user_doubt: Option<String>,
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
    Source(Box<SourceClient>),
    Destination(Box<DestinationClient>),
}

impl BackupClient {
    const fn is_destination(&self) -> bool {
        match self {
            Self::Source(_) => false,
            Self::Destination(_) => true,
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
            let mut user_doubt = None;
            if let (Some(token), [only]) = (token_flag, destinations.as_slice()) {
                user_doubt = only.refuse_another_users_token(token)?;
            }
            let Built {
                mut targets,
                skipped,
            } = build_selected_destinations(&destinations, TokenFlag::Taken(token_flag))?;
            for job in &mut targets {
                job.user_doubt.clone_from(&user_doubt);
            }
            Ok(BackupPlan {
                jobs: targets,
                skipped,
                out: args.out.out,
                mode: args.dry_run.into(),
            })
        }
        (false, Some(BackupTarget::Linkding(args))) => {
            let destinations = Destination::select_linkding(config, args.account.as_deref())?;
            let Built { targets, skipped } =
                build_selected_destinations(&destinations, TokenFlag::NotTaken)?;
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
    let mut destinations = if config.means_pinboard() {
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
    destinations.extend(Destination::linkding(config));
    let built = build_destination_backup_jobs(&destinations, TokenFlag::NotTaken);
    let nothing_configured = config.pinboard.is_empty() && config.linkding.is_empty();
    if nothing_configured
        && plan.jobs.is_empty()
        && plan.skipped.is_empty()
        && let Some(SkippedTarget { reason, .. }) = built.skipped.first()
    {
        bail!("backup --all found nothing to back up: no account is configured, and {reason}");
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
    if selection == Selection::One(None) {
        refuse_secret_flag_for_several::<A>(overrides, config)?;
    }
    let Built { targets, skipped } =
        build_selected(selection, overrides, config, build_backup_job::<A>)?;
    Ok(BackupPlan {
        jobs: targets,
        skipped,
        out,
        mode,
    })
}

/// Error if a flag names another user than `account`, whose files the backup would write. If
/// that can't be told, why, for [`BackupJob::user_doubt`].
fn refuse_another_username<A: SourceAccount>(
    account: &A,
    overrides: &SyncOverrides,
) -> Result<Option<String>> {
    for (spec, flag) in A::secret_flags(overrides) {
        let given = flag.unwrap_or_default().trim();
        if !spec.is_username() || !spec.accepts(given) {
            continue;
        }
        let own = match account.username() {
            Ok(Some(own)) => own,
            Ok(None) => continue,
            Err(e) => {
                return Ok(Some(format!(
                    "can't tell whether {} is this account's `username`: {e:#}",
                    spec.source(SecretRung::Flag)
                )));
            }
        };
        if !A::is_same_user(given, &own) {
            bail!(
                "{} is not this account's `username`, so another user's bookmarks would be \
                 written to its files; give that user a `[[{}]]` entry",
                spec.source(SecretRung::Flag),
                A::SOURCE
            );
        }
    }
    Ok(None)
}

/// Error if a job that may be for another user than its account's would write over files
/// already in `dir`, and a warning if there are none yet.
pub async fn refuse_files_of_a_doubtful_user(jobs: &[BackupJob], dir: &Path) -> Result<()> {
    for job in jobs {
        let Some(doubt) = &job.user_doubt else {
            continue;
        };
        if backup::has_files_of(dir, &job.stem) {
            bail!(
                "{}: {doubt}; its snapshot is in {}, so make that setting readable, or give \
                 `--out` another directory",
                job.label,
                dir.display()
            );
        }
        job.naming(async { warn!("{doubt}") }).await;
    }
    Ok(())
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
    let user_doubt = account
        .map(|account| refuse_another_username(account, overrides))
        .transpose()?
        .flatten();
    Ok(BackupJob {
        user_doubt,
        stem: config::source_backup_stem(account),
        label,
        hook,
        client: BackupClient::Source(Box::new(client)),
    })
}

/// A backup job per one of `destinations`, a target's selection: the only one failing is an
/// error, and one of several is skipped.
fn build_selected_destinations(
    destinations: &[Destination],
    token_flag: TokenFlag,
) -> Result<Built<BackupJob>> {
    match destinations {
        [only] => build_destination_backup_job(only, token_flag)
            .map(Built::one)
            .with_context(|| only.label()),
        several => Ok(build_destination_backup_jobs(several, token_flag)),
    }
}

/// A backup job per destination; one with no token is skipped, so the rest still run.
fn build_destination_backup_jobs(
    destinations: &[Destination],
    token_flag: TokenFlag,
) -> Built<BackupJob> {
    let mut built = Built::none();
    for destination in destinations {
        match build_destination_backup_job(destination, token_flag) {
            Ok(job) => built.targets.push(job),
            Err(reason) => built.skipped.push(SkippedTarget {
                label: destination.label(),
                reason,
            }),
        }
    }
    built
}

fn build_destination_backup_job(
    destination: &Destination,
    token_flag: TokenFlag,
) -> Result<BackupJob> {
    let label = destination.label();
    let client = naming_destination_sync(&label, || destination.client(token_flag))?;
    Ok(BackupJob {
        client: BackupClient::Destination(Box::new(client)),
        user_doubt: None,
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

    const ACCOUNTS: &str = "[[reddit]]\nname = \"main\"\nusername = \"Alice\"\ncookie = \"a\"\n\
                            [[github]]\nname = \"work\"\ntoken = \"a\"\n\
                            [[hackernews]]\nusername = \"alice\"\n\
                            [[pinboard]]\ntoken = \"alice:a\"\n";

    fn backup_cmd(args: &str) -> BackupCmd {
        let argv = ["saved-bookmark-sync", "backup"];
        let argv = argv.into_iter().chain(args.split(' '));
        let crate::cli::Command::Backup(cmd) =
            crate::test_support::parse_cli(argv).unwrap().command
        else {
            panic!("not a backup");
        };
        cmd
    }

    /// The file stems `backup <args>` plans for, or its error.
    fn plan(config: &str, args: &str) -> Result<Vec<String>> {
        let mut plan = build_backup_plan(backup_cmd(args), &Config::parse(config)?)?;
        if let Some(skipped) = plan.skipped.pop() {
            return Err(skipped.reason);
        }
        Ok(plan.jobs.into_iter().map(|job| job.stem).collect())
    }

    #[test]
    fn a_flag_for_another_user_never_takes_an_accounts_files() {
        for args in [
            "reddit --reddit-username bob",
            "reddit main --reddit-username bob",
            "reddit --all --reddit-username bob",
            "hackernews --hn-username bob",
            "hackernews --hn-username Alice",
            "pinboard --pinboard-token bob:b",
            "pinboard pinboard --pinboard-token bob:b",
        ] {
            let error = format!("{:#}", plan(ACCOUNTS, args).unwrap_err());
            assert!(error.contains("written to its files"), "{args}: {error}");
        }
        for (args, stem) in [
            ("reddit --reddit-username alice", "reddit-main"),
            ("reddit --reddit-cookie b", "reddit-main"),
            ("github --github-token b", "github-work"),
            ("github --all --github-token b", "github-work"),
            ("hackernews --hn-username alice", "hackernews-alice"),
            ("pinboard --pinboard-token Alice:b", "pinboard"),
        ] {
            assert_eq!(plan(ACCOUNTS, args).unwrap(), [stem], "{args}");
        }
    }

    #[tokio::test]
    async fn a_flag_whose_user_cannot_be_checked_never_takes_an_accounts_files() {
        let reddit = "[[reddit]]\nname = \"main\"\nusername_file = \"/no/such/file\"\n\
                      cookie = \"a\"\n";
        let pipe = "[[pinboard]]\ntoken_file = \"/dev/null\"\n";
        let env = "[[pinboard]]\ntoken_env = \"WORK_TOKEN\"\n";
        let unset = "[[pinboard]]\ntoken_env = \"UNSET_TOKEN\"\n";
        let _env = FakeSecretEnv::set_not_unicode("WORK_TOKEN");
        for (config, args, problem) in [
            (reddit, "reddit --reddit-username bob", "/no/such/file"),
            (
                pipe,
                "pinboard --pinboard-token bob:b",
                "isn't a regular one",
            ),
            (env, "pinboard --pinboard-token bob:b", "not valid UTF-8"),
            (unset, "pinboard --pinboard-token bob:b", "is not set"),
        ] {
            let config = Config::parse(config).unwrap();
            let plan = build_backup_plan(backup_cmd(args), &config).unwrap();
            let stem = plan.jobs[0].stem.clone();
            let scratch = crate::test_support::scratch_dir("backup-user-doubt");
            let check = || refuse_files_of_a_doubtful_user(&plan.jobs, scratch.path());

            let (checked, logs) = crate::test_support::capturing_logs(check()).await;
            checked.unwrap();
            let warnings = crate::test_support::warnings(&logs);
            let [warning] = warnings.as_slice() else {
                panic!("{args}: expected one warning, got {warnings:?}");
            };
            assert!(warning.contains("can't tell whether"), "{warning}");
            assert!(warning.contains(problem), "{warning}");

            for file in [
                format!("raw/{stem}.json"),
                format!("raw/{stem}-favorites.html"),
                format!("raw/{stem}-favorites-comments.html"),
                format!("normalized/{stem}.json"),
                format!("incomplete/raw/{stem}.json"),
                format!("incomplete/normalized/{stem}.json"),
            ] {
                let path = scratch.path().join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, "[1]").unwrap();
                let error = format!("{:#}", check().await.unwrap_err());
                for wanted in ["can't tell whether", problem, "`--out`"] {
                    assert!(error.contains(wanted), "{error}");
                }
                let dir = scratch.path().display().to_string();
                assert!(error.contains(&dir), "{error}");
                std::fs::remove_file(path).unwrap();
            }
        }
    }

    /// The entry's own token is then used, so there is no other user.
    #[test]
    fn a_blank_flag_raises_no_doubt_about_its_user() {
        let two = "[[pinboard]]\ntoken = \"u:a\"\n[[pinboard]]\nname = \"work\"\n\
                    token_file = \"/no/such/file\"\n";
        let config = Config::parse(two).unwrap();
        for (account, is_doubtful) in [("work", true), ("pinboard", false)] {
            let destinations = Destination::select_pinboard(&config, Some(account), None).unwrap();
            let doubt = |token| destinations[0].refuse_another_users_token(token).unwrap();
            assert_eq!(doubt("u:b").is_some(), is_doubtful, "{account}");
            assert_eq!(doubt("  "), None, "{account}");
        }
    }

    #[test]
    fn flags_alone_back_up_with_no_config() {
        for (args, stem) in [
            (
                "reddit --reddit-username bob --reddit-cookie b",
                "reddit-default",
            ),
            ("github --github-token b", "github-default"),
            ("hackernews --hn-username bob", "hackernews-default"),
            ("pinboard --pinboard-token bob:b", "pinboard"),
        ] {
            assert_eq!(plan("", args).unwrap(), [stem], "{args}");
        }
    }

    #[test]
    fn a_secret_flag_with_several_accounts_needs_the_one_it_is_for() {
        let two = format!(
            "{ACCOUNTS}[[reddit]]\nname = \"alt\"\nusername = \"bob\"\ncookie = \"b\"\n\
             [[github]]\nname = \"home\"\ntoken = \"b\"\n\
             [[hackernews]]\nusername = \"bob\"\n"
        );
        for args in [
            "github --github-token c",
            "github --all --github-token c",
            "reddit --reddit-cookie c",
            "reddit --all --reddit-cookie c",
            "hackernews --hn-username bob",
        ] {
            let error = plan(&two, args).unwrap_err().to_string();
            assert!(error.contains("is for one account"), "{args}: {error}");
        }
        for (args, stem) in [
            ("github", "github-work"),
            ("github home --github-token c", "github-home"),
            ("reddit alt --reddit-username bob", "reddit-alt"),
            ("hackernews bob --hn-username bob", "hackernews-bob"),
        ] {
            assert_eq!(plan(&two, args).unwrap(), [stem], "{args}");
        }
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
                BackupClient::Destination(_) => expect_destination,
            };
            job.naming(async { expect() }).await;
        }
    }

    #[tokio::test]
    async fn a_linkding_backup_keeps_its_labels_files_and_messages() {
        const URL: &str = "url = \"http://127.0.0.1:1\"";
        const UNREAD: &str = "WARN linkding: a `[[linkding]]` entry's `token_file` names a file \
                              that can't be read: /no/such/file: No such file or directory (os \
                              error 2)";
        const NOT_COVERED: &str = "WARN linkding: NOT in this `backup --all` snapshot";
        let config = Config::parse(&format!(
            "[[linkding]]\nname = \"Home One\"\n{URL}\ntoken = \"x\"\n\
             [[linkding]]\n{URL}\ntoken_file = \"/no/such/file\"\n"
        ))
        .unwrap();
        let backup_linkding = || {
            let argv = ["saved-bookmark-sync", "backup", "linkding"];
            let cli = crate::test_support::parse_cli(argv).unwrap();
            let crate::cli::Command::Backup(cmd) = cli.command else {
                panic!("not a backup");
            };
            cmd
        };
        for (cmd, warnings) in [
            (backup_linkding(), &[UNREAD][..]),
            (backup_all(), &[UNREAD, NOT_COVERED]),
        ] {
            let planning = async { build_backup_plan(cmd, &config).expect("plans") };
            let (plan, logs) = crate::test_support::capturing_logs(planning).await;
            assert_eq!(logs, warnings);
            let [job] = plan.jobs.as_slice() else {
                panic!("{} jobs", plan.jobs.len());
            };
            assert_eq!(job.label, "linkding[Home One]");
            assert_eq!(job.stem, "linkding-home-one");
            assert_eq!(job.hook, None);
            let [skipped] = plan.skipped.as_slice() else {
                panic!("{} skipped", plan.skipped.len());
            };
            assert_eq!(skipped.label, "linkding");
            assert_eq!(
                format!("{:#}", skipped.reason),
                "missing linkding token (set a `[[linkding]]` entry's `token`, `token_env` or \
                 `token_file`)"
            );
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
