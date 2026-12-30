use super::*;
use crate::config::WriteSettings;
use std::num::NonZeroUsize;

/// Each value differs from the others and from the `Config::default()` globals, so a flag
/// wired into the wrong `SyncJob` field fails.
fn wiring_overrides() -> SyncOverrides {
    SyncOverrides {
        flags: SyncFlags {
            limit: Some(SyncLimit::Max(NonZeroUsize::new(7).unwrap())),
            toread: Some(true),        // global default is false
            public: Some(false),       // distinct from toread, so a swap is caught
            use_post_date: Some(true), // global default is false
            max_age_days: Some(99),    // global default is 30
            ..Default::default()
        },
        ..Default::default()
    }
}

fn assert_wired(job: &SyncJob) {
    let settings = job
        .settings
        .on(&crate::test_support::open_destination(&[]).tiers)
        .job_settings();
    assert_eq!(
        settings.limit,
        SyncLimit::Max(NonZeroUsize::new(7).unwrap()),
        "limit"
    );
    assert!(settings.read_later, "read_later");
    assert!(!settings.public, "public (from --public=false)");
    assert!(settings.dates.use_post_date, "use_post_date");
    assert_eq!(settings.dates.max_age_days, 99, "max_age_days");
}

/// The settings of a job a test only fetches through: none but `limit`.
pub(super) fn fetch_only(limit: Option<SyncLimit>) -> SourceTiers {
    let flags = WriteSettings {
        limit,
        ..WriteSettings::default()
    };
    SourceTiers::new::<RedditAccount>(flags, None, &Config::default())
}

#[test]
fn build_job_wires_reddit_overrides_to_job_fields() {
    let overrides = SyncOverrides {
        reddit_username: Some("alice".into()),
        reddit_cookie: Some("reddit_session=x".into()),
        ..wiring_overrides()
    };
    let job = build_job::<RedditAccount>(None, &overrides, &Config::default()).expect("builds");
    assert_wired(&job);
}

#[test]
fn build_job_wires_github_overrides_to_job_fields() {
    let overrides = SyncOverrides {
        github_token: Some("ghp_test".into()),
        ..wiring_overrides()
    };
    let job = build_job::<GitHubAccount>(None, &overrides, &Config::default()).expect("builds");
    assert_wired(&job);
}

/// With no flag or env hook, a GitHub job takes the account's own `on_auth_failure`.
#[test]
fn a_github_job_takes_its_accounts_hook() {
    let account = GitHubAccount {
        token: Some("ghp_test".into()),
        on_auth_failure: Some("refresh-token".into()),
        ..GitHubAccount::default()
    };
    let job = build_job(
        Some(&account),
        &SyncOverrides::default(),
        &Config::default(),
    )
    .expect("builds");
    assert_eq!(job.hook.as_deref(), Some("refresh-token"));
}

#[test]
fn build_job_wires_hackernews_overrides_to_job_fields() {
    let overrides = SyncOverrides {
        hackernews_username: Some("alice".into()),
        ..wiring_overrides()
    };
    let job = build_job::<HackerNewsAccount>(None, &overrides, &Config::default()).expect("builds");
    assert_wired(&job);
}

#[test]
fn a_hackernews_job_keys_articles_on_a_configured_reddit_domain_as_reddit() {
    let config = Config {
        reddit: vec![RedditAccount {
            reddit_domain: Some("reddit.mirror.example".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let overrides = SyncOverrides {
        hackernews_username: Some("alice".into()),
        ..Default::default()
    };
    let job = build_job::<HackerNewsAccount>(None, &overrides, &config).expect("builds");
    assert_eq!(
        job.client.dedup_key(&crate::test_support::url(
            "https://reddit.mirror.example/r/rust/comments/abc/title/"
        )),
        Some("/comments/abc".into())
    );
}

/// Another account's sync, or a `cleanup reddit` run as it, leaves a save on that
/// account's mirror; this account's sync must still see it as the same save.
#[test]
fn a_save_on_another_reddit_accounts_mirror_is_not_re_added() {
    use crate::test_support::stored_at;

    let account = |name: &str, domain: &str| RedditAccount {
        username: Some(name.into()),
        cookie: Some("reddit_session=x".into()),
        reddit_domain: Some(domain.into()),
        ..Default::default()
    };
    let config = Config {
        reddit: vec![
            account("alice", "www.reddit.com"),
            account("bob", "reddit.mirror.example"),
        ],
        ..Default::default()
    };
    let alices_save = BookmarkDraft {
        bookmark: stored_at("https://www.reddit.com/r/rust/comments/abc/title/"),
        dedup_key: "/comments/abc".into(),
    };
    let stored = [stored_at(
        "https://reddit.mirror.example/r/rust/comments/abc/title/",
    )];

    let alices =
        build_job(Some(&config.reddit[0]), &SyncOverrides::default(), &config).expect("builds");
    let new = crate::sync::prepare_new_drafts(
        &alices.client,
        vec![alices_save],
        &stored,
        &fetch_only(Some(SyncLimit::All))
            .on(&crate::test_support::open_destination(&[]).tiers)
            .job_settings(),
        time::OffsetDateTime::UNIX_EPOCH,
    );
    assert!(new.is_empty(), "re-added: {:?}", new[0].bookmark.url);
}

/// Paging stops by `synced_keys` and `filter_new` leaves out drafts: were the two to differ,
/// a page would look synced while one of its items never is.
#[test]
fn paging_and_the_filter_agree_on_what_is_synced_on_every_reddit_domain() {
    use crate::source::page_is_caught_up;
    use crate::sync::filter_new;
    use crate::test_support::stored_at;

    let account = |name: &str, domain: Option<&str>| RedditAccount {
        username: Some(name.into()),
        cookie: Some("reddit_session=x".into()),
        reddit_domain: domain.map(Into::into),
        ..Default::default()
    };
    let config = Config {
        reddit: vec![
            account("alice", Some("own.example")),
            account("bob", Some("mirror.example")),
            account("carol", None),
        ],
        ..Default::default()
    };
    let overrides = SyncOverrides {
        hackernews_username: Some("alice".into()),
        ..Default::default()
    };
    let clients = [
        RedditAccount::client(config.reddit.first(), &overrides, &config).expect("builds"),
        HackerNewsAccount::client(None, &overrides, &config).expect("builds"),
    ];
    let draft = BookmarkDraft {
        bookmark: stored_at("https://own.example/r/rust/comments/abc/title/"),
        dedup_key: "/comments/abc".into(),
    };
    for (stored, is_synced) in [
        ("https://own.example/r/rust/comments/abc/title/", true),
        ("https://mirror.example/r/Rust/comments/abc/other/", true),
        ("https://old.reddit.com/comments/abc", true),
        ("https://redd.it/abc", true),
        ("https://own.example/r/rust/comments/abd/title/", false),
        ("https://unknown.example/r/rust/comments/abc/title/", false),
        ("https://github.com/rust-lang/rust", false),
    ] {
        let existing = [stored_at("https://example.com/"), stored_at(stored)];
        for client in &clients {
            let page = [draft.clone()];
            let synced_keys = client.synced_keys(&existing);
            assert_eq!(
                page_is_caught_up(page.len(), &page, &synced_keys),
                is_synced,
                "paging past {stored}"
            );
            let new = filter_new(client, page.to_vec(), &existing);
            assert_eq!(new.is_empty(), is_synced, "filtering {stored}");
        }
    }
}

/// With no token a GitHub account fails to build; `sync --all` counts it and goes on.
#[test]
fn build_all_jobs_isolates_a_failing_account() {
    let config = Config {
        reddit: vec![RedditAccount {
            username: Some("alice".into()),
            cookie: Some("reddit_session=x".into()),
            ..Default::default()
        }],
        github: vec![GitHubAccount::default()],
        ..Default::default()
    };
    let Built {
        targets: jobs,
        skipped,
    } = build_all_jobs(&config, &SyncOverrides::default());
    assert_eq!(jobs.len(), 1, "healthy reddit account still builds");
    assert_eq!(jobs[0].label, "reddit[alice]");
    let skipped: Vec<&str> = skipped.iter().map(|target| target.label.as_str()).collect();
    assert_eq!(
        skipped,
        ["github"],
        "the tokenless github account is skipped, not aborted"
    );
}

#[test]
fn build_jobs_for_every_account_of_a_source_isolates_a_failing_account() {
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
    let Built {
        targets: jobs,
        skipped,
    } = build_jobs::<GitHubAccount>(Selection::All, &SyncOverrides::default(), &config)
        .expect("a failing account does not abort the source");
    let labels: Vec<&str> = jobs.iter().map(|job| job.label.as_str()).collect();
    assert_eq!(labels, ["github[main]"]);
    let skipped: Vec<&str> = skipped.iter().map(|target| target.label.as_str()).collect();
    assert_eq!(skipped, ["github[tokenless]"]);
}

#[test]
fn a_selection_is_every_account_or_one_never_both() {
    assert_eq!(Selection::new(None, true).unwrap(), Selection::All);
    assert_eq!(Selection::new(None, false).unwrap(), Selection::One(None));
    assert_eq!(
        Selection::new(Some("main"), false).unwrap(),
        Selection::One(Some("main"))
    );
    assert_eq!(
        Selection::new(Some("main"), true).unwrap_err().to_string(),
        "--all cannot be combined with an account name"
    );
}

/// A variable no config names is nobody's, however many accounts there are.
#[test]
fn a_variable_reaches_only_the_account_that_names_it() {
    let _env = crate::secrets::FakeSecretEnv::set(&[
        ("GITHUB_TOKEN", "tok"),
        ("GITHUB_TOKEN_FILE", "/nonexistent"),
        ("WORK_TOKEN", "tok"),
    ]);
    let config = Config::parse(
        "[[github]]\nname = \"home\"\n[[github]]\nname = \"work\"\ntoken_env = \"WORK_TOKEN\"\n",
    )
    .unwrap();
    let built = build_all_jobs(&config, &SyncOverrides::default());
    let labels: Vec<&str> = built.targets.iter().map(|job| job.label.as_str()).collect();
    assert_eq!(labels, ["github[work]"]);
    let skipped: Vec<&str> = built.skipped.iter().map(|t| t.label.as_str()).collect();
    assert_eq!(skipped, ["github[home]"]);
}

#[tokio::test]
async fn one_account_that_cannot_be_built_is_named_in_its_warning_and_error() {
    let config =
        Config::parse("[[github]]\nname = \"work\"\ntoken_env = \"WORK_TOKEN\"\n").unwrap();
    let build = async {
        let one = Selection::One(Some("work"));
        build_jobs::<GitHubAccount>(one, &SyncOverrides::default(), &config).err()
    };
    let (error, logs) = crate::test_support::capturing_logs(build).await;
    let error = format!("{:#}", error.unwrap());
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

#[test]
fn each_skipped_target_counts_as_a_failed_account() {
    let skipped = |label: &str| SkippedTarget {
        label: label.into(),
        reason: anyhow::anyhow!("no token"),
    };
    let mut run = AllRun::default();
    let labels = run.record_skipped(
        vec![skipped("github[a]"), skipped("reddit[b]")],
        "could not be built",
    );
    assert_eq!(labels, ["github[a]", "reddit[b]"]);
    let error = run.finish().expect_err("a skipped target fails the run");
    assert_eq!(
        error.to_string(),
        "2 account(s) failed (github[a], reddit[b])"
    );
}

/// Failed writes after a failed account are reported beside it, not instead of it or
/// dropped behind it.
#[test]
fn all_run_reports_failed_accounts_and_failed_writes() {
    let mut run = AllRun::default();
    run.record("reddit[a]", Err(anyhow::anyhow!("fetching reddit[a]")));
    run.record_unwritten("pinboard", 3, 0);
    run.record_unwritten("linkding[b]", 0, 0);
    let error = run.finish().expect_err("both fail the run");
    assert_eq!(
        error.to_string(),
        "1 account(s) failed (reddit[a]); pinboard: 3 bookmark(s) failed to write"
    );

    let mut run = AllRun::default();
    run.record_unwritten("pinboard", 2, 0);
    let error = run.finish().expect_err("failed writes alone fail the run");
    assert_eq!(error.to_string(), "pinboard: 2 bookmark(s) failed to write");

    let mut run = AllRun::default();
    run.record_unwritten("pinboard", 3, 40);
    run.record_unwritten("linkding[b]", 1, 0);
    let error = run.finish().expect_err("so does stopping early");
    assert_eq!(
        error.to_string(),
        "pinboard: 3 bookmark(s) failed to write, 40 more not written; \
         linkding[b]: 1 bookmark(s) failed to write"
    );
}

/// Each destination is named once, whatever number of passes failed on it.
#[test]
fn a_run_names_each_destination_its_cleanup_failed_on() {
    let mut run = AllRun::default();
    let failure = || Err(anyhow::anyhow!("no answer"));
    run.record_on(Some("linkding[a]"), "github", failure());
    run.record_on(Some("linkding[a]"), "reddit", failure());
    run.record_on(Some("pinboard"), "github", Ok(()));
    run.record_on(Some("pinboard"), "reddit", failure());
    let error = run.finish().expect_err("a failed pass fails the run");
    assert_eq!(
        error.to_string(),
        "3 account(s) failed (github, reddit on linkding[a]; reddit on pinboard)"
    );
}

/// An `--all` run reports each account's failure through the logger, as a single-account
/// run reports its one failure, so both read the same on stderr.
#[tokio::test]
async fn an_all_run_logs_each_failure_as_an_error() {
    let (failed, logs) = crate::test_support::capturing_logs(async {
        let mut run = AllRun::default();
        run.record("reddit[a]", Ok(()));
        let error = anyhow::anyhow!("no token").context("github[a]: could not be built");
        run.record("github[a]", Err(error));
        run.failed
    })
    .await;
    let [group] = failed.as_slice() else {
        panic!("{} groups", failed.len());
    };
    assert_eq!(
        (&group.on, group.accounts.as_slice()),
        (&None, &["github[a]".to_owned()][..])
    );
    assert_eq!(logs, ["ERROR github[a]: could not be built: no token"]);
}

/// Every setting a secret is read from is one an operator can use, so a "missing X"
/// message names all of them.
#[test]
fn a_missing_secret_names_every_setting_it_can_come_from() {
    let config = Config::default();
    let overrides = SyncOverrides::default();
    let error = |job: Result<SyncJob>| format!("{:#}", job.err().expect("no secret is set"));
    assert_eq!(
        error(build_job::<RedditAccount>(None, &overrides, &config)),
        "missing Reddit username (set --reddit-username, or the config's `username`, \
         `username_env` or `username_file`)"
    );
    assert_eq!(
        error(build_job::<HackerNewsAccount>(None, &overrides, &config)),
        "missing HackerNews username (set --hn-username, or the config's `username`, \
         `username_env` or `username_file`)"
    );
    assert_eq!(
        error(build_job::<GitHubAccount>(None, &overrides, &config)),
        "missing GitHub token (set --github-token, or the config's `token`, `token_env` \
         or `token_file`)"
    );
}
