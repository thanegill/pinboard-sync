//! Bookmarks that would end up at one URL: which settings let `cleanup` merge them, and what
//! `sync` makes of those it left alone.

use serde_json::json;

use super::notes::{pass_for, sources, Thread, GIST, ITEM, POST, REPO};
use super::*;
use crate::config::{Config, HackerNewsAccount, RedditAccount};
use crate::github::GitHubConfig;
use crate::hackernews::{HackerNewsClient, HackerNewsConfig};
use crate::jobs::SourceClient;
use crate::linkding::fake::{held, Fake};
use crate::reddit::RedditClient;
use crate::test_support::complaints;

/// What a run over two pairs of duplicates logs, prints, and sends to a Pinboard and to a
/// linkding, configured with `settings` as `(entry of each, [defaults] of each)`.
async fn cleaning_duplicates(
    [entries, defaults]: [[&str; 2]; 2],
    flag: Option<bool>,
    mode: WriteMode,
) -> (Vec<String>, String, [Vec<String>; 2]) {
    let sources = reddit_and_algolia().await;
    let urls = [
        "https://www.reddit.com/r/rust/comments/abc/x/",
        "https://old.reddit.com/r/rust/comments/abc/x/",
        "https://news.ycombinator.com/item?id=42",
        "https://example.com/x",
    ];
    let fake = Fake::holding((1..).zip(urls).map(|(id, url)| held(id, url)).collect()).await;
    let pinboard = accepting_pinboard().await;
    let config = Config::parse(&format!(
        "[[pinboard]]\n{}\n[[linkding]]\nurl = \"{}\"\n{}\n\
         [defaults.pinboard]\n{}\n[defaults.linkding]\n{}\n",
        entries[0],
        fake.server.uri(),
        entries[1],
        defaults[0],
        defaults[1],
    ))
    .unwrap();
    let destinations = Destination::all(&config);
    let stored = urls.map(stored_at);
    let open = async |destination: &Destination| {
        if destination.kind() == "pinboard" {
            return Ok(destination_at(&pinboard, &stored));
        }
        let client = fake.client();
        Ok(OpenDestination {
            label: destination.label(),
            bookmarks: client.all().await?,
            client,
            ..open_destination(&[])
        })
    };
    let cleanups = [reddit_pass, hackernews_pass].map(|pass| SourceCleanup {
        label: "test".into(),
        hook: HookOnce::new(None),
        passes: destinations.iter().map(|_| pass(&sources)).collect(),
    });
    let run = clean_up_all(
        &destinations,
        open,
        &cleanups,
        AllRun::default(),
        mode,
        flag,
    );
    let run = Box::pin(crate::http::recording_waits(run));
    let run = crate::test_support::capturing_stdout(crate::test_support::capturing_logs(run));
    let (((result, _), logs), printed) = Box::pin(run).await;
    result.unwrap();
    let deleted = [
        urls_sent(&pinboard, "/posts/delete").await,
        fake.changes()
            .into_iter()
            .filter(|change| change.starts_with("DELETE"))
            .collect(),
    ];
    (logs, printed, deleted)
}

/// Each destination by its entry, then its defaults, and the flag over both; off if none says.
#[tokio::test]
async fn cleanup_merges_duplicates_only_where_told_to() {
    const ON: &str = "merge_duplicates = true";
    const OFF: &str = "merge_duplicates = false";
    for (settings, flag, merges) in [
        ([["", ""], ["", ""]], None, [false, false]),
        ([[ON, ""], ["", ""]], None, [true, false]),
        ([["", ON], ["", ""]], None, [false, true]),
        ([["", OFF], [ON, ON]], None, [true, false]),
        ([[OFF, ""], [ON, ON]], None, [false, true]),
        ([["", ""], ["", ""]], Some(true), [true, true]),
        ([[ON, ON], ["", ""]], Some(false), [false, false]),
    ] {
        let (logs, _, deleted) = cleaning_duplicates(settings, flag, WriteMode::Live).await;

        let deletes = deleted.map(|urls| urls.len());
        let wanted = merges.map(|merges| if merges { 2 } else { 0 });
        assert_eq!(deletes, wanted, "{settings:?} {flag:?}");
        let left = logs.iter().filter(|line| line.contains("leaving ")).count();
        assert_eq!(left + deletes[0] + deletes[1], 4, "{logs:#?}");
        assert!(complaints(&logs).is_empty(), "{logs:#?}");
    }
}

/// The flag, on either side of the source, over the entry's setting, over the default for
/// every entry, as `cleanup` itself reads them.
#[tokio::test]
async fn the_command_takes_the_flag_over_the_entry_over_the_defaults() {
    const ON: &str = "merge_duplicates = true";
    const OFF: &str = "merge_duplicates = false";
    let post = |host: &str| format!("https://{host}/r/rust/comments/abc/x/");
    for (entry, defaults, before, after, merges) in [
        ("", "", "", "", false),
        ("", ON, "", "", true),
        (OFF, ON, "", "", false),
        (ON, OFF, "", "", true),
        ("", "", "--merge-duplicates", "", true),
        ("", "", "", "--merge-duplicates", true),
        (OFF, OFF, "", "--merge-duplicates=true", true),
        (ON, ON, "--merge-duplicates=false", "", false),
        (ON, ON, "", "--merge-duplicates=false", false),
    ] {
        let case = format!("{entry:?} {defaults:?} {before:?} {after:?}");
        let bookmarks = vec![
            held(1, &post("www.reddit.com")),
            held(2, &post("old.reddit.com")),
        ];
        let fake = Fake::holding(bookmarks).await;
        let config = Config::parse(&format!(
            "[[linkding]]\nurl = \"{}\"\ntoken = \"t\"\n{entry}\n[defaults.linkding]\n{defaults}\n",
            fake.server.uri()
        ))
        .unwrap();
        let argv = ["saved-bookmark-sync", "cleanup", before, "reddit", after];
        let argv = argv.into_iter().chain(["--no-nsfw", "--no-titles"]);
        let cli = crate::test_support::parse_cli(argv.filter(|arg| !arg.is_empty())).unwrap();
        let crate::cli::Command::Cleanup(cmd) = cli.command else {
            panic!("{case}");
        };

        Box::pin(run_cleanup(cmd, &config)).await.unwrap();

        let deletes = fake
            .changes()
            .iter()
            .filter(|c| c.starts_with("DELETE"))
            .count();
        assert_eq!(deletes, usize::from(merges), "{case}: {:?}", fake.changes());
    }
}

const GIST_WITHOUT_OWNER: &str = "https://gist.github.com/aa5a315d61ae9438b18d";
const ARTICLE: &str = "https://example.com/x";

/// [`sources`], each listing one thing as saved, for `sync` to read, and knowing two former
/// names of the repo and two stories linking the article.
async fn saved_at_sources() -> MockServer {
    let server = sources("said", Thread::Given, true).await;
    let repo = json!({ "full_name": "o/r", "html_url": REPO });
    let post = json!({
        "name": "t3_ghi", "title": "The post", "subreddit": "rust", "author": "ann",
        "permalink": "/r/rust/comments/ghi/x/",
    });
    let story = |id: &str| {
        json!({ "objectID": id, "title": "Cool", "url": ARTICLE, "author": "alice",
                "_tags": ["story", "author_alice", format!("story_{id}")] })
    };
    for (at, answer) in [
        (
            "/user/starred",
            json!([{ "starred_at": "2024-01-01T00:00:00Z", "repo": repo }]),
        ),
        ("/repos/o/old", repo.clone()),
        ("/repos/o/older", repo.clone()),
        (
            "/user/ann/saved.json",
            json!({ "kind": "Listing", "data": { "after": null, "children": [
                { "kind": "t3", "data": post },
            ] } }),
        ),
        (
            "/api/v1/search",
            json!({ "hits": [story("42"), story("43")] }),
        ),
    ] {
        Mock::given(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .with_priority(1)
            .mount(&server)
            .await;
    }
    let favorites = r#"<table><tr class="athing" id="42"><td>x</td></tr></table>"#;
    Mock::given(path("/favorites"))
        .and(wiremock::matchers::query_param_is_missing("comments"))
        .respond_with(ResponseTemplate::new(200).set_body_string(favorites))
        .mount(&server)
        .await;
    let none = r#"<html op="favorites"><body><table id="hnmain"></table></body></html>"#;
    Mock::given(path("/favorites"))
        .and(wiremock::matchers::query_param("comments", "t"))
        .respond_with(ResponseTemplate::new(200).set_body_string(none))
        .mount(&server)
        .await;
    server
}

/// The `sync` of the source that `url` is of.
fn sync_job_for(url: &str, sources: &MockServer) -> SyncJob {
    let config = Config::default();
    let flags = WriteSettings::default();
    let (client, settings) = if url.contains("github.com") {
        let client =
            GitHubClient::with_base_url("t".into(), GitHubConfig::default(), sources.uri());
        let settings = SourceTiers::new::<GitHubAccount>(flags, None, &config);
        (SourceClient::GitHub(client), settings)
    } else if url.contains("reddit.com") {
        let client = RedditClient::with_base_url(None, "ann", sources.uri());
        let settings = SourceTiers::new::<RedditAccount>(flags, None, &config);
        (SourceClient::Reddit(client), settings)
    } else {
        let client = HackerNewsClient::with_base_urls(
            "ann".into(),
            HackerNewsConfig::default(),
            sources.uri(),
            sources.uri(),
        );
        let settings = SourceTiers::new::<HackerNewsAccount>(flags, None, &config);
        (SourceClient::HackerNews(client), settings)
    };
    SyncJob {
        client,
        label: "test".into(),
        hook: None,
        settings,
    }
}

/// The URLs a linkding with `urls` holds, sorted, after a `cleanup` with merging off, if it
/// `cleans`, and a `sync`, both of the source that `of` is of, and how many that took for new.
async fn after_syncing(
    of: &str,
    urls: &[&str],
    cleans: bool,
    sources: &MockServer,
) -> (Vec<String>, usize) {
    let bookmarks = (1..).zip(urls).map(|(id, url)| held(id, url));
    let fake = Fake::holding(bookmarks.collect()).await;
    let client = fake.client();
    if cleans {
        let run = async {
            let view = AccountView::new(client.all().await.unwrap());
            let store = CleanupStore::new(&client, view, WriteMode::Live, OnDuplicate::LeaveAlone);
            let pass = pass_for(of, sources);
            naming_source("test", pass.run(&store)).await.unwrap();
        };
        Box::pin(naming_destination("linkding", run)).await;
        assert!(!fake.changes().iter().any(|c| c.starts_with("DELETE")));
    }
    let bookmarks = naming_destination("linkding", client.all()).await.unwrap();
    let to = [OpenDestination {
        label: "linkding".into(),
        bookmarks,
        client,
        ..open_destination(&[])
    }];
    let jobs = vec![sync_job_for(of, sources)];
    let run = run_sync_jobs(jobs, AllRun::default(), &to, WriteMode::Live);
    let run = Box::pin(crate::http::recording_waits(run));
    let ((result, _), logs) = crate::test_support::capturing_logs(run).await;
    result.unwrap();
    let count = logs
        .iter()
        .find_map(|line| line.strip_suffix(" new after dedup"));
    let new = count.unwrap().rsplit(' ').next().unwrap().parse().unwrap();
    let held = fake.held.lock().unwrap();
    let urls = held.bookmarks.iter();
    let mut urls: Vec<_> = urls
        .map(|b| b["url"].as_str().unwrap().to_owned())
        .collect();
    urls.sort_unstable();
    (urls, new)
}

/// Whether the URL a saved item belongs at is held already, or only one of two bookmarks could
/// move there, `sync` finds it.
#[tokio::test]
async fn sync_adds_no_third_copy_of_duplicates_left_alone() {
    let sources = saved_at_sources().await;
    let hosts = ["www", "new"].map(|host| POST.replace("old.", &format!("{host}.")));
    for (target, [one, other]) in [
        (
            REPO,
            ["https://github.com/o/old", "https://github.com/o/older"],
        ),
        (
            GIST,
            [
                GIST_WITHOUT_OWNER,
                "https://gist.github.com/former/aa5a315d61ae9438b18d",
            ],
        ),
        (POST, [&hosts[0], &hosts[1]]),
        (ARTICLE, [ITEM, "https://news.ycombinator.com/item?id=43"]),
    ] {
        // `sync github` brings the starred repo and the starred gist, so hold the other.
        let github = [REPO, GIST]
            .into_iter()
            .filter(|_| target.contains("github.com"));
        let also: Vec<&str> = github.filter(|url| *url != target).collect();
        let check = async |bookmarks: &[&str], cleans, wanted: &[&str], wanted_new| {
            let bookmarks = [bookmarks, &also].concat();
            let mut wanted = [wanted, &also].concat();
            wanted.sort_unstable();
            let (held, new) = after_syncing(one, &bookmarks, cleans, &sources).await;
            assert_eq!(held, wanted);
            assert_eq!(new, wanted_new, "{bookmarks:?}");
        };
        check(&[], false, &[target], 1).await;
        check(&[one, target], true, &[one, target], 0).await;
        check(&[one, other], true, &[other, target], 0).await;
    }
}
