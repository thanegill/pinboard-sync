use super::*;
use crate::bookmark::Bookmark;
use crate::cli::{BackupTarget, Command, RedditCleanupArgs, RedditSyncArgs};
use crate::config::PinboardAccount;
use crate::jobs::build_job;
use crate::test_support::open_destination;

#[test]
fn link_tag_override_rejects_whitespace_and_commas() {
    let refused = |tag: &str| {
        resolve_hackernews_cleanup_config(None, Some(tag.into()))
            .unwrap_err()
            .to_string()
    };
    assert_eq!(
        refused("find hn"),
        "`--tag-link` must not contain whitespace"
    );
    assert_eq!(refused("find,hn"), "`--tag-link` must not contain a comma");
}

#[tokio::test]
async fn a_hackernews_cleanup_refuses_a_bad_link_tag_before_its_pass() {
    let pinboard = crate::test_support::FakePinboard::default();
    let overrides = HackerNewsCleanupOverrides {
        link_tag: Some("find hn".into()),
        ..Default::default()
    };
    let pass = async {
        HackerNewsCleanup::build(None, overrides, crate::test_support::NO_DATING)?
            .run(&pinboard.cleanup_store())
            .await
    };
    let error = pass.await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "`--tag-link` must not contain whitespace"
    );
}

#[test]
fn link_tag_override_accepts_a_bare_tag() {
    let hn_config =
        resolve_hackernews_cleanup_config(None, Some("find-hn".into())).expect("valid tag");
    assert_eq!(hn_config.link_tag, "find-hn");
}

/// Parse `saved-bookmark-sync <subcommand> <extra>` and return the command.
fn parse(subcommand: &str, extra: &[&str]) -> Command {
    let argv = ["saved-bookmark-sync", subcommand]
        .into_iter()
        .chain(extra.iter().copied());
    crate::test_support::parse_cli(argv)
        .expect("parses")
        .command
}

/// Parse `sync <extra>` and return the top-level command.
fn parse_sync(extra: &[&str]) -> SyncCmd {
    let Command::Sync(cmd) = parse("sync", extra) else {
        panic!("expected `sync` command");
    };
    cmd
}

/// The `sync reddit` args of a parsed `sync`.
fn reddit_sync_args(cmd: &mut SyncCmd) -> RedditSyncArgs {
    let Some(SyncSource::Reddit(args)) = cmd.source.take() else {
        panic!("expected `sync reddit` args");
    };
    args
}

/// Both `--all` forms must carry the accounts they could not build out in
/// `SyncPlan::skipped`, or a run that synced only the healthy ones exits 0.
#[test]
fn sync_all_counts_the_accounts_it_could_not_build() {
    let config = Config {
        github: vec![
            GitHubAccount {
                name: Some("main".into()),
                token: Some("ghp_test".into()),
                ..Default::default()
            },
            GitHubAccount {
                name: Some("tokenless".into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    for argv in [&["github", "--all"][..], &["--all"]] {
        let plan = build_sync_plan(parse_sync(argv), &config).expect("plans");
        assert_eq!(
            (plan.jobs.len(), plan.skipped.len()),
            (1, 1),
            "sync {argv:?}"
        );
    }
}

#[tokio::test]
async fn a_dry_sync_reports_no_write_tally() {
    let (result, logs) = crate::test_support::capturing_logs(run_sync_jobs(
        Vec::new(),
        AllRun::default(),
        &[open_destination(&[])],
        WriteMode::DryRun,
    ))
    .await;

    result.unwrap();
    assert!(
        logs.contains(&"INFO pinboard: 0 new bookmark(s) to write (dry run)".to_owned()),
        "{logs:?}"
    );
    assert!(!logs.iter().any(|line| line.contains("wrote")), "{logs:?}");
}

#[tokio::test]
async fn run_sync_jobs_fails_the_run_for_accounts_it_could_not_build() {
    let error = run_sync_jobs(
        Vec::new(),
        AllRun {
            failed: vec![crate::jobs::FailedAccounts {
                on: None,
                accounts: vec!["github[a]".into()],
            }],
            ..AllRun::default()
        },
        &[open_destination(&[])],
        WriteMode::Live,
    )
    .await
    .expect_err("an unbuilt account fails the run");
    assert_eq!(error.to_string(), "1 account(s) failed (github[a])");
}

/// A config with one Reddit account that builds, for the `sync --all` plans.
fn one_reddit_account() -> Config {
    Config {
        reddit: vec![RedditAccount {
            username: Some("alice".into()),
            cookie: Some("reddit_session=x".into()),
            ..RedditAccount::default()
        }],
        ..Config::default()
    }
}

#[test]
fn top_level_all_threads_on_auth_failure_into_the_hook() {
    // The `sync --all` path builds `SyncOverrides` itself (not from the source args),
    // so the hook must be carried explicitly from the top-level flag.
    let cmd = parse_sync(&["--all", "--on-auth-failure", "refresh-cookie"]);
    let plan = build_sync_plan(cmd, &one_reddit_account()).expect("plans");
    assert_eq!(plan.jobs[0].hook.as_deref(), Some("refresh-cookie"));
}

#[test]
fn sync_all_falls_back_to_on_auth_failure_env_when_flag_absent() {
    // The NixOS service supplies the hook only through
    // `SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE`, which the top-level flag doesn't bind, so
    // the `--all` arm must read it.
    let _env =
        crate::secrets::FakeSecretEnv::set(&[("SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE", "env-hook")]);
    let plan = build_sync_plan(parse_sync(&["--all"]), &one_reddit_account()).expect("plans");
    assert_eq!(plan.jobs[0].hook.as_deref(), Some("env-hook"));
}

#[test]
fn top_level_on_auth_failure_reaches_single_source_hook() {
    // Placed before the source, the flag must still reach the job: the source args alone
    // only see the per-source flag.
    let mut cmd = parse_sync(&[
        "--on-auth-failure",
        "top-hook",
        "reddit",
        "--reddit-username",
        "alice",
        "--reddit-cookie",
        "reddit_session=x",
    ]);
    let args = reddit_sync_args(&mut cmd);
    assert_eq!(args.on_auth_failure, None);

    let overrides = SyncOverrides::from(args).with_top_level_hook(cmd.on_auth_failure);
    let job = build_job::<RedditAccount>(None, &overrides, &Config::default()).expect("builds");
    assert_eq!(job.hook.as_deref(), Some("top-hook"));
}

#[test]
fn per_source_on_auth_failure_falls_back_when_no_top_level() {
    let mut cmd = parse_sync(&[
        "reddit",
        "--reddit-username",
        "alice",
        "--reddit-cookie",
        "reddit_session=x",
        "--on-auth-failure",
        "source-hook",
    ]);
    assert_eq!(cmd.on_auth_failure, None);
    let args = reddit_sync_args(&mut cmd);

    let overrides = SyncOverrides::from(args).with_top_level_hook(cmd.on_auth_failure);
    let job = build_job::<RedditAccount>(None, &overrides, &Config::default()).expect("builds");
    assert_eq!(job.hook.as_deref(), Some("source-hook"));
}

/// Parse `cleanup <extra>` and return the top-level command.
fn parse_cleanup(extra: &[&str]) -> CleanupCmd {
    let Command::Cleanup(cmd) = parse("cleanup", extra) else {
        panic!("expected `cleanup` command");
    };
    cmd
}

/// The `cleanup reddit` args of a parsed `cleanup`.
fn reddit_cleanup_args(cmd: &mut CleanupCmd) -> RedditCleanupArgs {
    let Some(CleanupSource::Reddit(args)) = cmd.source.take() else {
        panic!("expected `cleanup reddit` args");
    };
    args
}

#[test]
fn top_level_use_post_date_reaches_single_source_cleanup() {
    // `--use-post-date` placed before the source subcommand must reach the
    // cleanup pass; the per-source `dates` alone only sees a flag placed after.
    let mut cmd = parse_cleanup(&["--use-post-date", "reddit", "alice"]);
    assert_eq!(cmd.dates.use_post_date, Some(true));
    let args = reddit_cleanup_args(&mut cmd);
    assert_eq!(args.dates.use_post_date, None);

    let overrides = args.dates.with_top_level(&cmd.dates);
    assert_eq!(overrides.use_post_date, Some(true));
}

#[test]
fn per_source_cleanup_date_flag_falls_back_when_no_top_level() {
    let mut cmd = parse_cleanup(&["reddit", "alice", "--use-post-date=false"]);
    assert_eq!(cmd.dates.use_post_date, None);
    let args = reddit_cleanup_args(&mut cmd);
    assert_eq!(args.dates.use_post_date, Some(false));

    let overrides = args.dates.with_top_level(&cmd.dates);
    assert_eq!(overrides.use_post_date, Some(false));
}

/// The `dry_run` field of a parsed per-source cleanup args struct.
fn source_dry_run(source: &CleanupSource) -> bool {
    match source {
        CleanupSource::Reddit(args) => args.dry_run,
        CleanupSource::Github(args) => args.dry_run,
        CleanupSource::Hackernews(args) => args.dry_run,
    }
}

#[test]
fn top_level_dry_run_reaches_single_source_cleanup() {
    // Honoring only `args.dry_run`, false by default, would make a `--dry-run` before the
    // subcommand write for real.
    for name in ["reddit", "github", "hackernews"] {
        let cmd = parse_cleanup(&["--dry-run", name]);
        assert!(cmd.dry_run, "top-level --dry-run parsed for {name}");
        let source = cmd.source.expect("a source subcommand");
        assert!(
            !source_dry_run(&source),
            "per-source dry_run defaults off for {name}"
        );
        assert_eq!(
            WriteMode::from(cmd.dry_run).or(source_dry_run(&source).into()),
            WriteMode::DryRun,
            "`cleanup --dry-run {name}`"
        );
    }
}

#[test]
fn per_source_dry_run_still_applies_without_top_level() {
    let cmd = parse_cleanup(&["github", "--dry-run"]);
    assert!(!cmd.dry_run);
    let source = cmd.source.expect("a source subcommand");
    assert!(source_dry_run(&source));
    assert_eq!(
        WriteMode::from(cmd.dry_run).or(source_dry_run(&source).into()),
        WriteMode::DryRun
    );
}

/// Parse `backup <extra>` and return the parsed command.
fn parse_backup(extra: &[&str]) -> BackupCmd {
    let Command::Backup(cmd) = parse("backup", extra) else {
        panic!("expected `backup` args");
    };
    cmd
}

#[tokio::test]
async fn run_sync_refuses_all_with_no_configured_account() {
    let error = run_sync(parse_sync(&["--all"]), &Config::default())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "--all requires a --config with at least one configured account"
    );
}

/// It would sync one account once for each entry, under each entry's settings.
#[tokio::test]
async fn a_secret_flag_with_several_accounts_is_refused_by_sync_all() {
    let config = Config::parse(
        "[[github]]\nname = \"work\"\ntoken = \"a\"\n[[github]]\nname = \"home\"\ntoken = \"b\"\n",
    )
    .unwrap();
    let plan = |args: &[&str]| build_sync_plan(parse_sync(args), &config);
    let error = plan(&["github", "--all", "--github-token", "SECRET"]).err();
    assert_eq!(
        error.expect("refused").to_string(),
        "--github-token is for one account, and there are 2 `[[github]]` entries; name the one \
         it is for, like `github NAME`"
    );
    plan(&["github", "--github-token", "SECRET"]).expect("the first account's settings");
    plan(&["github", "home", "--github-token", "SECRET"]).expect("plans");
}

/// `sync <source> --all` names the source it found no account of, as `backup` does.
#[tokio::test]
async fn run_sync_refuses_a_source_all_with_no_account_of_that_source() {
    for source in ["reddit", "github", "hackernews"] {
        let error = run_sync(parse_sync(&[source, "--all"]), &Config::default())
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("--all requires a --config with at least one configured {source} account")
        );
    }
}

#[tokio::test]
async fn run_backup_refuses_an_empty_out() {
    let cmd = parse_backup(&["pinboard", "--pinboard-token", "u:x", "--out", ""]);
    let error = run_backup(cmd, &Config::default()).await.unwrap_err();
    assert_eq!(error.to_string(), "`--out` must not be empty");
}

/// `--dry-run` before the target counts as much as after it. The run still fails over its
/// skipped targets, but writes nothing, the manifest included.
#[tokio::test]
async fn a_backup_dry_run_given_before_the_target_writes_no_manifest() {
    let scratch = crate::test_support::scratch_dir("backup-top-dry-run");
    let out = scratch.path().to_str().unwrap();
    let config = Config {
        github: vec![GitHubAccount::default()],
        ..Default::default()
    };

    let result = run_backup(parse_backup(&["--dry-run", "--out", out, "--all"]), &config).await;

    assert!(result.is_err(), "the skipped targets fail the run");
    assert!(!scratch.path().join("manifest.json").exists());
}

#[test]
fn backup_accepts_out_before_or_after_the_target() {
    let cmd = parse_backup(&["--all", "--out", "/snap"]);
    assert!(cmd.all);
    assert_eq!(cmd.out.out.as_deref(), Some("/snap"));

    // `--out` after the target is honored too, as `--dry-run` is on `sync`.
    let cmd = parse_backup(&["reddit", "main", "--out", "/snap"]);
    match cmd.target {
        Some(BackupTarget::Reddit(args)) => {
            assert_eq!(args.account.as_deref(), Some("main"));
            assert_eq!(args.out.out.as_deref(), Some("/snap"));
        }
        _ => panic!("expected the reddit target"),
    }

    // Backing up a source never contacts Pinboard, so it takes no token.
    assert!(
        crate::test_support::parse_cli([
            "saved-bookmark-sync",
            "backup",
            "reddit",
            "--pinboard-token",
            "x"
        ])
        .is_err()
    );
    // Pinboard is a target, not a positional path.
    assert!(matches!(
        parse_backup(&["pinboard"]).target,
        Some(BackupTarget::Pinboard(_))
    ));
}

#[test]
fn backup_all_conflicts_with_a_target_and_a_bare_backup_is_rejected() {
    let config = Config::default();

    let cmd = parse_backup(&["--all", "pinboard"]);
    let err = build_backup_plan(cmd, &config)
        .err()
        .expect("should be rejected");
    assert!(
        err.to_string().contains("--all cannot be combined"),
        "{err}"
    );

    let cmd = parse_backup(&[]);
    let err = build_backup_plan(cmd, &config)
        .err()
        .expect("should be rejected");
    assert!(err.to_string().contains("specify a target"), "{err}");
}

#[test]
fn backup_pinboard_without_a_token_names_every_setting_it_can_come_from() {
    let error = build_backup_plan(parse_backup(&["pinboard"]), &Config::default())
        .err()
        .expect("no token is set");
    assert_eq!(
        format!("{error:#}"),
        "pinboard: missing Pinboard token (set --pinboard-token, or a `[[pinboard]]` \
         entry's `token`, `token_env` or `token_file`)"
    );
}

#[test]
fn backup_dir_prefers_the_flag_then_the_config_then_errors() {
    let mut config = Config::default();
    resolve_backup_dir([None, None], &config).unwrap_err();

    config.backup.directory = Some("/from-config".into());
    assert_eq!(
        resolve_backup_dir([None, None], &config).unwrap(),
        PathBuf::from("/from-config")
    );
    assert_eq!(
        resolve_backup_dir([Some("/from-flag".into()), None], &config).unwrap(),
        PathBuf::from("/from-flag")
    );
    let refused = |flags: [Option<&str>; 2]| {
        resolve_backup_dir(flags.map(|flag| flag.map(String::from)), &config)
            .unwrap_err()
            .to_string()
    };
    assert_eq!(
        resolve_backup_dir([Some("/after".into()), Some("/before".into())], &config).unwrap(),
        PathBuf::from("/after"),
        "the `--out` after the target comes first, though the command line gives only one"
    );
    for blank in ["", " "] {
        for flags in [
            [Some(blank), None],
            [None, Some(blank)],
            [Some("/y"), Some(blank)],
        ] {
            assert_eq!(refused(flags), "`--out` must not be empty", "{flags:?}");
        }
    }
}

/// Each source's name reaches its jobs' labels and backup file stems, which are part of
/// the snapshot an operator keeps: a renamed source would orphan its earlier files.
#[test]
fn backup_all_names_each_source_in_its_labels_and_stems() {
    let config = Config {
        reddit: vec![RedditAccount {
            name: Some("main".into()),
            username: Some("alice".into()),
            cookie: Some("reddit_session=x".into()),
            ..Default::default()
        }],
        github: vec![GitHubAccount {
            name: Some("main".into()),
            token: Some("token".into()),
            ..Default::default()
        }],
        hackernews: vec![HackerNewsAccount {
            name: Some("main".into()),
            username: Some("bob".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let plan = build_backup_plan(parse_backup(&["--all"]), &config).expect("plans");
    let named: Vec<(&str, &str)> = plan
        .jobs
        .iter()
        .map(|job| (job.label.as_str(), job.stem.as_str()))
        .collect();
    assert_eq!(
        named,
        [
            ("reddit[main]", "reddit-main"),
            ("github[main]", "github-main"),
            ("hackernews[main]", "hackernews-main"),
        ]
    );
    assert_eq!(
        skipped_labels(&plan.skipped),
        ["pinboard"],
        "no Pinboard token in this test"
    );
}

fn skipped_labels(skipped: &[SkippedTarget]) -> Vec<&str> {
    skipped.iter().map(|target| target.label.as_str()).collect()
}

/// One account that can't be built must not cost the rest of `backup --all` its snapshot;
/// the run records the failure in the manifest and exits non-zero.
#[tokio::test]
async fn backup_all_backs_up_the_rest_when_one_account_cannot_be_built() {
    let config = Config {
        reddit: vec![RedditAccount {
            username: Some("alice".into()),
            cookie: Some("reddit_session=x".into()),
            ..Default::default()
        }],
        github: vec![GitHubAccount::default()],
        pinboard: vec![PinboardAccount {
            token: Some("user:tok".into()),
            ..Default::default()
        }],
        ..Default::default()
    };

    let plan = build_backup_plan(parse_backup(&["--all"]), &config).expect("plans");
    let labels: Vec<&str> = plan.jobs.iter().map(|job| job.label.as_str()).collect();
    assert_eq!(labels, ["reddit[alice]", "pinboard"]);
    assert_eq!(skipped_labels(&plan.skipped), ["github"]);

    // No jobs, so nothing is contacted: only the unbuilt target's accounting is under test.
    let scratch = crate::test_support::scratch_dir("backup-skipped-account");
    let dir = scratch.path().join("snapshot");
    let result = back_up(Vec::new(), plan.skipped, &dir, WriteMode::Live).await;

    let err = result.expect_err("a skipped account fails the run");
    assert_eq!(err.to_string(), "1 account(s) failed (github)");
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["complete"], false);
    assert_eq!(manifest["failed"], serde_json::json!(["github"]));
}

#[test]
fn backup_source_all_backs_up_the_rest_when_one_account_cannot_be_built() {
    let config = Config {
        github: vec![
            GitHubAccount {
                name: Some("tokenless".into()),
                ..Default::default()
            },
            GitHubAccount {
                name: Some("main".into()),
                token: Some("token".into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let plan = build_backup_plan(parse_backup(&["github", "--all"]), &config).expect("plans");
    let labels: Vec<&str> = plan.jobs.iter().map(|job| job.label.as_str()).collect();
    assert_eq!(labels, ["github[main]"]);
    assert_eq!(skipped_labels(&plan.skipped), ["github[tokenless]"]);
}

/// `cleanup <argv>`'s error against `config_text`, with no Pinboard token: the first
/// refusal it hits, else the missing Pinboard token `posts/all` would need.
async fn cleanup_error(config_text: &str, argv: &[&str]) -> String {
    let config = Config::parse(config_text).expect("valid config");
    let error = run_cleanup(parse_cleanup(argv), &config)
        .await
        .expect_err("no Pinboard token");
    format!("{error:#}")
}

#[tokio::test]
async fn cleanup_refuses_a_zero_cap_with_stale_to_now_before_reading_pinboard() {
    let refused = |pass: &str, cap_from: &str, stale_from: &str| {
        format!(
            "{pass} resolves `post_date_max_age_days` to 0 (from {cap_from}) with \
             `cleanup_stale_to_now` on (from {stale_from}), so cleanup would re-date its \
             stale bookmarks on every run; raise the cap or turn `cleanup_stale_to_now` off"
        )
    };
    let flags = |pass: &str| {
        refused(
            pass,
            "`--post-date-max-age-days`",
            "`--cleanup-stale-to-now`",
        )
    };
    let both = ["--post-date-max-age-days", "0", "--cleanup-stale-to-now"];
    for source in ["github", "reddit", "hackernews"] {
        let pass = format!("pinboard: {source}: `cleanup {source}`");
        assert_eq!(
            cleanup_error("", &[&[source][..], &both].concat()).await,
            flags(&pass)
        );
        assert_eq!(
            cleanup_error("", &[&both[..], &[source]].concat()).await,
            flags(&pass)
        );
        assert_eq!(
            cleanup_error(
                "[[pinboard]]\ncleanup_stale_to_now = true\n",
                &[source, "--post-date-max-age-days", "0"]
            )
            .await,
            refused(
                &pass,
                "`--post-date-max-age-days`",
                "the `[[pinboard]]` entry"
            )
        );
    }

    let every_source = "[[github]]\nname = \"a\"\ntoken = \"t\"\n[[reddit]]\nusername = \"u\"\n\
                        [[hackernews]]\nusername = \"u\"\n";
    assert_eq!(
        cleanup_error(every_source, &[&["--all"][..], &both].concat()).await,
        flags("pinboard: github[a]: `cleanup --all`")
    );
    assert_eq!(
        cleanup_error(
            &format!("[defaults.reddit]\npost_date_max_age_days = 0\n{every_source}"),
            &["--all", "--cleanup-stale-to-now"]
        )
        .await,
        refused(
            "pinboard: reddit[u]: `cleanup --all`",
            "`[defaults.reddit]`",
            "`--cleanup-stale-to-now`"
        )
    );

    for argv in [
        &["github", "--post-date-max-age-days", "0"][..],
        &["--all", "--cleanup-stale-to-now"],
    ] {
        let error = cleanup_error(every_source, argv).await;
        assert!(
            error.starts_with("pinboard: missing Pinboard token"),
            "{argv:?}: {error}"
        );
    }
}

#[tokio::test]
async fn cleanup_refuses_a_bad_source_input_before_reading_pinboard() {
    // With no Pinboard token either, reaching `posts/all` first would fail on that token
    // instead, so each source's own error proves the rate-limited read was never made.
    for (argv, missing) in [
        (&["github"][..], "github: missing GitHub token"),
        (&["reddit"], "reddit: missing Reddit cookie"),
        (&["reddit", "--no-nsfw"], "reddit: missing Reddit cookie"),
        (&["reddit", "--no-titles"], "reddit: missing Reddit cookie"),
        (
            &["reddit", "--no-nsfw", "--no-titles", "--use-post-date"],
            "reddit: missing Reddit cookie",
        ),
        (
            &["reddit", "--no-nsfw", "--no-titles"],
            "pinboard: missing Pinboard token",
        ),
    ] {
        let error = cleanup_error("", argv).await;
        assert!(error.starts_with(missing), "{argv:?}: {error}");
    }
    assert_eq!(
        cleanup_error("", &["hackernews", "--tag-link", "find hn"]).await,
        "hackernews: `--tag-link` must not contain whitespace"
    );
}

#[tokio::test]
async fn a_cleanup_that_cannot_be_built_names_its_account_in_the_warning() {
    let config = "[[github]]\nname = \"work\"\ntoken_env = \"WORK_TOKEN\"\n";
    let run = cleanup_error(config, &["github"]);
    let (error, logs) = crate::test_support::capturing_logs(run).await;
    assert!(
        error.starts_with("github[work]: missing GitHub token"),
        "{error}"
    );
    assert_eq!(
        logs,
        [
            "WARN github[work]: the variable that the config's `token_env` names is not set, or is \
             blank"
        ]
    );
}

/// Two entries with no token: neither can be read, and each is named.
const TWO_TOKENLESS: &str = "[[pinboard]]\n[[pinboard]]\nname = \"second\"\n\
                             [[hackernews]]\nusername = \"u\"\n";

#[tokio::test]
async fn a_run_names_every_destination_it_could_not_read() {
    let config = Config::parse(TWO_TOKENLESS).unwrap();
    let error = run_sync(parse_sync(&["--all"]), &config).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "couldn't read pinboard, pinboard[second]"
    );
    for argv in [&["--all"][..], &["hackernews"]] {
        assert_eq!(
            cleanup_error(TWO_TOKENLESS, argv).await,
            "couldn't read pinboard, pinboard[second]"
        );
    }
}

/// On either side of the source, for `sync` and `cleanup` alike.
#[tokio::test]
async fn destination_narrows_a_run_to_one() {
    let config = Config::parse(TWO_TOKENLESS).unwrap();
    for argv in [
        &["--all", "--destination", "third"][..],
        &["--destination", "third", "hackernews"],
        &["hackernews", "--destination", "third"],
    ] {
        let unknown = "no destination named 'third' configured";
        let error = run_sync(parse_sync(argv), &config).await.unwrap_err();
        assert_eq!(error.to_string(), unknown, "sync {argv:?}");
        assert_eq!(
            cleanup_error(TWO_TOKENLESS, argv).await,
            unknown,
            "cleanup {argv:?}"
        );
    }
    for argv in [
        &["--all", "--destination", "second"][..],
        &["hackernews", "--destination", "second"],
    ] {
        let error = run_sync(parse_sync(argv), &config).await.unwrap_err();
        assert!(
            format!("{error:#}").starts_with("pinboard[second]: missing Pinboard token"),
            "{error:#}"
        );
        let error = cleanup_error(TWO_TOKENLESS, argv).await;
        assert!(
            error.starts_with("pinboard[second]: missing Pinboard token"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn sync_and_cleanup_take_a_linkding_destination() {
    const CONFIG: &str = "[[pinboard]]\n[[linkding]]\nname = \"home\"\n\
                          url = \"http://127.0.0.1:1\"\n[[hackernews]]\nusername = \"v\"\n";
    let config = Config::parse(CONFIG).unwrap();
    let argv = ["--all", "--destination", "home"];
    let error = run_sync(parse_sync(&argv), &config).await.unwrap_err();
    assert!(
        format!("{error:#}").starts_with("linkding[home]: missing linkding token"),
        "{error:#}"
    );
    let error = cleanup_error(CONFIG, &argv).await;
    assert!(
        error.starts_with("linkding[home]: missing linkding token"),
        "{error}"
    );
    let argv = [
        "hackernews",
        "--destination",
        "home",
        "--pinboard-token",
        "u:SECRET",
    ];
    let error = run_sync(parse_sync(&argv), &config).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "--pinboard-token is given, but this run writes to no Pinboard account"
    );
}

/// The flag outranks each entry's own token, so it would send both to one account.
#[tokio::test]
async fn a_token_flag_for_several_destinations_refuses_the_run() {
    let config = Config::parse(TWO_TOKENLESS).unwrap();
    let argv = ["hackernews", "--pinboard-token", "u:SECRET"];
    let refusal = "--pinboard-token is one account's token, and there are 2";
    let error = run_sync(parse_sync(&argv), &config).await.unwrap_err();
    assert!(error.to_string().starts_with(refusal), "{error}");
    let error = cleanup_error(TWO_TOKENLESS, &argv).await;
    assert!(error.starts_with(refusal), "{error}");
}

/// Each destination's own dates reach its own pass.
#[test]
fn a_cleanup_resolves_its_dates_for_each_destination() {
    let config = Config::parse(
        "[[pinboard]]\nuse_post_date = true\n[[pinboard]]\nname = \"second\"\n\
         override = { hackernews = { post_date_max_age_days = 5 } }\n",
    )
    .unwrap();
    let target = source_cleanup_target::<HackerNewsAccount>(
        None,
        &DateFlags::default(),
        &Destination::all(&config),
        &config,
    )
    .unwrap();
    let dates: Vec<_> = target
        .dates
        .iter()
        .map(|dates| (dates.use_post_date, dates.max_age_days))
        .collect();
    assert_eq!(dates, [(true, 30), (false, 5)]);
}

#[tokio::test]
async fn a_refused_cleanup_names_the_destination() {
    let zero_cap = ["hackernews", "--post-date-max-age-days", "0"];
    let one = "[[pinboard]]\nname = \"second\"\ncleanup_stale_to_now = true\n";
    let error = cleanup_error(one, &zero_cap).await;
    assert!(
        error.starts_with("pinboard[second]: hackernews: `cleanup hackernews` resolves"),
        "{error}"
    );
    let error = cleanup_error(&format!("[[pinboard]]\n{one}"), &zero_cap).await;
    assert!(
        error.starts_with("pinboard[second]: hackernews: `cleanup hackernews` resolves"),
        "{error}"
    );
}

#[test]
fn backup_covers_every_pinboard_unless_one_is_named() {
    let config = Config::parse(
        "[[pinboard]]\ntoken = \"a:x\"\n[[pinboard]]\nname = \"second\"\ntoken = \"b:x\"\n\
         [[pinboard]]\nname = \"tokenless\"\n",
    )
    .unwrap();
    let stems = |argv: &[&str]| {
        let plan = build_backup_plan(parse_backup(argv), &config).expect("plans");
        let stems: Vec<String> = plan.jobs.into_iter().map(|job| job.stem).collect();
        let skipped: Vec<String> = plan.skipped.into_iter().map(|t| t.label).collect();
        (stems, skipped)
    };
    let every = (
        vec!["pinboard".to_owned(), "pinboard-second".to_owned()],
        vec!["pinboard[tokenless]".to_owned()],
    );
    assert_eq!(stems(&["--all"]), every);
    assert_eq!(stems(&["pinboard"]), every);
    assert_eq!(
        stems(&["pinboard", "second"]),
        (vec!["pinboard-second".to_owned()], vec![])
    );
}

#[test]
fn backup_covers_every_linkding_unless_one_is_named() {
    const HOME: &str = "[[linkding]]\nurl = \"http://127.0.0.1:1\"\ntoken = \"t\"\n";
    const WORK: &str = "[[linkding]]\nname = \"work\"\nurl = \"http://127.0.0.1:1\"\n";
    let targets = |config: &str, argv: &[&str]| {
        let plan = build_backup_plan(parse_backup(argv), &Config::parse(config).unwrap())
            .map_err(|e| format!("{e:#}"))?;
        let stems: Vec<String> = plan.jobs.into_iter().map(|job| job.stem).collect();
        let skipped: Vec<String> = plan.skipped.into_iter().map(|t| t.label).collect();
        Ok::<_, String>((stems, skipped))
    };
    let both = format!("{HOME}{WORK}");
    let every = Ok((
        vec!["linkding".to_owned()],
        vec!["linkding[work]".to_owned()],
    ));
    assert_eq!(targets(&both, &["linkding"]), every);
    assert_eq!(targets(&both, &["--all"]), every, "no Pinboard is meant");
    let with_pinboard = format!("[[pinboard]]\ntoken = \"u:x\"\n{HOME}");
    assert_eq!(
        targets(&with_pinboard, &["--all"]),
        Ok((vec!["pinboard".to_owned(), "linkding".to_owned()], vec![]))
    );
    assert_eq!(
        targets(&both, &["linkding", "linkding"]),
        Ok((vec!["linkding".to_owned()], vec![]))
    );
    let error = targets(&both, &["linkding", "work"]).unwrap_err();
    assert!(
        error.starts_with("linkding[work]: missing linkding token"),
        "{error}"
    );
    let error = targets(&both, &["linkding", "other"]).unwrap_err();
    assert_eq!(error, "no linkding account named 'other' configured");
    let error = targets("", &["linkding"]).unwrap_err();
    assert_eq!(error, "no `[[linkding]]` entry is configured");
}

/// Two entries for one account cost `backup --all` only the destinations.
#[test]
fn backup_all_still_covers_the_sources_when_the_destinations_are_refused() {
    let config = Config::parse(
        "[[pinboard]]\ntoken = \"u:x\"\n[[pinboard]]\nname = \"b\"\ntoken = \"u:x\"\n\
         [[hackernews]]\nusername = \"v\"\n",
    )
    .unwrap();
    let plan = build_backup_plan(parse_backup(&["--all"]), &config).expect("plans");
    assert_eq!(plan.jobs.len(), 1);
    let [refused] = plan.skipped.as_slice() else {
        panic!("{} skipped", plan.skipped.len());
    };
    assert_eq!(refused.label, "pinboard");
    let reason = refused.reason.to_string();
    assert!(reason.contains("same Pinboard account"), "{reason}");
}

/// `cleanup --all`'s Reddit overrides turn on every fix, the ones `--no-nsfw` and
/// `--no-titles` turn off.
#[test]
fn reddit_cleanup_overrides_default_runs_every_fix() {
    let account = RedditAccount {
        cookie: Some("reddit_session=x".into()),
        ..RedditAccount::default()
    };
    let reddit = RedditCleanup::build(
        Some(&account),
        RedditCleanupOverrides::default(),
        crate::test_support::NO_DATING,
        &Config::default(),
    )
    .expect("builds");
    assert!(reddit.opts.mark_nsfw && reddit.opts.fix_titles);
    assert!(reddit.client.is_some(), "the fixes read /api/info");
}

/// The `/api/info` client reads the saved listing of the username the account sets, the one
/// the fallback for a blocked `/api/info` needs.
#[tokio::test]
async fn a_reddit_cleanup_client_carries_the_username_for_its_fallback() {
    let username_of = |username: Option<&str>, username_env: Option<&str>| {
        let account = RedditAccount {
            cookie: Some("reddit_session=x".into()),
            username: username.map(String::from),
            username_env: username_env.map(String::from),
            ..RedditAccount::default()
        };
        let reddit = RedditCleanup::build(
            Some(&account),
            RedditCleanupOverrides::default(),
            crate::test_support::NO_DATING,
            &Config::default(),
        )
        .expect("builds");
        reddit.client.unwrap().username().map(String::from)
    };
    assert_eq!(username_of(Some("alice"), None).as_deref(), Some("alice"));
    let _env = crate::secrets::FakeSecretEnv::set(&[("REDDIT_USERNAME", "bob")]);
    let (username, logs) =
        crate::test_support::capturing_logs(async { username_of(None, None) }).await;
    assert_eq!(username, None);
    assert!(
        logs.iter()
            .any(|log| log.starts_with("WARN no Reddit username: $REDDIT_USERNAME is set")),
        "{logs:?}"
    );
    assert_eq!(
        username_of(None, Some("REDDIT_USERNAME")).as_deref(),
        Some("bob")
    );
}

#[tokio::test]
async fn a_reddit_cleanup_without_post_info_still_normalizes_urls() {
    let overrides = RedditCleanupOverrides {
        cookie: None,
        mark_nsfw: false,
        fix_titles: false,
    };
    let reddit = RedditCleanup::build(
        None,
        overrides,
        crate::test_support::NO_DATING,
        &Config::default(),
    )
    .expect("needs no cookie");
    let pinboard = crate::test_support::FakePinboard {
        all: vec![crate::test_support::stored_at(
            "https://www.reddit.com/r/rust/comments/abc123/a_post/",
        )],
        ..Default::default()
    };

    reddit.run(&pinboard.cleanup_store()).await.expect("runs");

    assert_eq!(
        pinboard.updated_urls(),
        ["https://old.reddit.com/r/rust/comments/abc123/a_post/"]
    );
}

/// Includes the write and dating flags and `--dry-run`.
#[test]
fn sync_source_flags_reach_the_overrides() {
    let overrides = |source: &str, credential: &[&str]| {
        let argv: Vec<&str> = [source, "--dry-run", "--limit", "3"]
            .into_iter()
            .chain(credential.iter().copied())
            .collect();
        match parse_sync(&argv).source.expect("a source") {
            SyncSource::Reddit(args) => SyncOverrides::from(args),
            SyncSource::Github(args) => SyncOverrides::from(args),
            SyncSource::Hackernews(args) => SyncOverrides::from(args),
        }
    };
    let reddit = overrides("reddit", &["--reddit-username", "alice"]);
    let github = overrides("github", &["--github-token", "tok"]);
    let hackernews = overrides("hackernews", &["--hn-username", "bob"]);

    assert_eq!(reddit.reddit_username.as_deref(), Some("alice"));
    assert_eq!(github.github_token.as_deref(), Some("tok"));
    assert_eq!(hackernews.hackernews_username.as_deref(), Some("bob"));
    for (source, overrides) in [
        ("reddit", reddit),
        ("github", github),
        ("hackernews", hackernews),
    ] {
        assert_eq!(overrides.mode, WriteMode::DryRun, "{source}");
        assert_eq!(
            overrides.flags.limit,
            Some(crate::config::SyncLimit::Max(
                std::num::NonZeroUsize::new(3).unwrap()
            )),
            "{source}"
        );
    }
}

mod net_tests {
    use super::*;
    use crate::test_support::{FakePinboard, NO_DATING, stored_at, tag_list};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// `cleanup github` runs as one account but must refresh the stars of every
    /// `[[github]]` account, so all of their tag configs have to reach the pass.
    #[tokio::test]
    async fn cleanup_github_refreshes_another_accounts_star_by_its_tags() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "full_name": "o/r",
                "html_url": "https://github.com/o/r",
                "language": "Rust"
            })))
            .mount(&server)
            .await;
        let config = Config::parse(
            "[[github]]\nname = \"home\"\n\
             [[github]]\nname = \"work\"\ntags = [\"work-star\"]\n\
             tag_lang_prefix = \"language:\"\ntag_author_prefix = \"owner:\"\n",
        )
        .unwrap();
        let pinboard = FakePinboard {
            all: vec![Bookmark {
                tags: tag_list(&["work-star"]),
                ..stored_at("https://github.com/o/r")
            }],
            ..Default::default()
        };
        let home = &config.github[0];
        let client = GitHubClient::with_base_url(
            "tok".into(),
            GitHubConfig::resolve(Some(home), &config.defaults.github),
            server.uri(),
        );

        GitHubCleanup::with_client(client, NO_DATING, &config)
            .run(&pinboard.cleanup_store())
            .await
            .unwrap();

        let updated = pinboard.updated.borrow();
        assert_eq!(updated.len(), 1, "{updated:?}");
        assert_eq!(updated[0].description, "o/r");
        assert_eq!(updated[0].tags, ["work-star", "language:rust", "owner:o"]);
    }
    /// Each destination has its own pass, and both hold the same repo.
    #[tokio::test]
    async fn github_is_asked_once_for_a_repo_two_destinations_hold() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "full_name": "o/r", "html_url": "https://github.com/o/r",
                "description": "A repo", "language": null, "homepage": null
            })))
            .expect(1)
            .mount(&server)
            .await;
        let lookups = Lookups::default();
        for _ in 0..2 {
            let pinboard = FakePinboard {
                all: vec![stored_at("https://github.com/o/r")],
                ..Default::default()
            };
            let config = GitHubConfig::default();
            let client = GitHubClient::with_base_url("tok".into(), config, server.uri());
            GitHubCleanup::with_client(client.sharing(&lookups), NO_DATING, &Config::default())
                .run(&pinboard.cleanup_store())
                .await
                .unwrap();
            let updated = pinboard.updated.borrow();
            assert_eq!(updated[0].extended, "<blockquote>A repo</blockquote>");
        }
    }
}
