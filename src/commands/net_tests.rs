use super::*;
use crate::bookmark::Bookmark;
use crate::config::WriteSettings;
use crate::destination::DestinationClient;
use crate::pinboard::PinboardClient;
use crate::test_support::{open_destination, stored_at, FakePinboard, NO_DATING};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A destination holding `bookmarks` whose writes go to `server`.
fn destination_at(server: &MockServer, bookmarks: &[Bookmark]) -> OpenDestination {
    OpenDestination {
        client: DestinationClient::Pinboard(
            PinboardClient::with_base_url("user:tok".into(), server.uri()).unwrap(),
        ),
        ..open_destination(bookmarks)
    }
}

#[tokio::test]
async fn a_hackernews_cleanup_fails_when_algolia_refuses_its_items() {
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .respond_with(ResponseTemplate::new(400))
        .expect(1)
        .mount(&algolia)
        .await;
    let pinboard = FakePinboard {
        all: vec![stored_at("https://news.ycombinator.com/item?id=42")],
        ..Default::default()
    };
    let cleanup = HackerNewsCleanup {
        opts: HackerNewsCleanupOpts {
            link_discussions: false,
            dates: NO_DATING,
            config: HackerNewsConfig::default(),
        },
        client: AlgoliaClient::with_base_url(algolia.uri()),
    };

    let error = cleanup
        .run(&pinboard.cleanup_store())
        .await
        .unwrap_err()
        .into_anyhow();
    assert!(
        error.to_string().starts_with("hn algolia returned 400"),
        "{error}"
    );
}

#[tokio::test]
async fn a_sync_run_reports_failed_writes_beside_a_failed_account() {
    let hn = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .and(wiremock::matchers::query_param_is_missing("comments"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"<html op="favorites"><body><table>
                 <tr class="athing" id="1"><td>x</td></tr>
               </table></body></html>"#,
        ))
        .mount(&hn)
        .await;
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .and(wiremock::matchers::query_param("comments", "t"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"<html op="favorites"><body><table id="hnmain"></table></body></html>"#,
        ))
        .mount(&hn)
        .await;
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "hits": [{ "objectID": "1", "title": "Ask HN: one", "author": "a",
                       "_tags": ["story"] }]
        })))
        .mount(&algolia)
        .await;
    let no_favorites = MockServer::start().await;
    let pinboard_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/posts/add"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "result_code": "something went wrong" })),
        )
        .expect(1)
        .mount(&pinboard_server)
        .await;

    let job = |label: &str, hn: String| SyncJob {
        client: crate::jobs::SourceClient::HackerNews(
            crate::hackernews::HackerNewsClient::with_base_urls(
                "u".into(),
                HackerNewsConfig::default(),
                hn,
                algolia.uri(),
            ),
        ),
        label: label.into(),
        hook: None,
        settings: SourceTiers::new::<HackerNewsAccount>(
            WriteSettings::default(),
            None,
            &Config::default(),
        ),
    };
    let jobs = vec![
        job("hackernews[ok]", hn.uri()),
        job("hackernews[down]", no_favorites.uri()),
    ];
    let destination = destination_at(&pinboard_server, &[]);

    let (result, _) = crate::http::recording_waits(run_sync_jobs(
        jobs,
        AllRun::default(),
        &[destination],
        WriteMode::Live,
    ))
    .await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "1 account(s) failed; 1 bookmark(s) failed to write"
    );
}

/// What one Reddit endpoint answers in
/// [`a_reddit_cleanup_fires_the_hook_only_for_a_refused_cookie`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RedditAnswer {
    Ok,
    Block,
    RefusedCookie,
}

impl RedditAnswer {
    fn response(self, ok_body: &serde_json::Value) -> ResponseTemplate {
        match self {
            Self::Ok => ResponseTemplate::new(200).set_body_json(ok_body),
            Self::Block => ResponseTemplate::new(403).set_body_raw(
                "<html><body><h1>You've been blocked by network security.</h1></body></html>",
                "text/html; charset=utf-8",
            ),
            Self::RefusedCookie => ResponseTemplate::new(403).set_body_string("denied"),
        }
    }
}

/// `cleanup reddit` fires the auth-failure hook when `/api/info`, or the saved listing
/// standing in for it, refuses the cookie. A saved listing standing in for a blocked
/// `/api/info` is a run that succeeds.
#[tokio::test]
async fn a_reddit_cleanup_fires_the_hook_only_for_a_refused_cookie() {
    use crate::test_support::scratch_dir;
    use RedditAnswer::{Block, RefusedCookie};

    let listing = serde_json::json!({
        "kind": "Listing",
        "data": { "after": null, "children": [
            { "kind": "t3", "data": { "name": "t3_abc", "subreddit": "rust",
              "permalink": "/r/rust/comments/abc/x/", "title": "Real Title" } }
        ] }
    });
    let cases = [
        (RefusedCookie, None, true),
        (Block, Some(RedditAnswer::Ok), false),
        (Block, Some(RefusedCookie), true),
        (Block, Some(Block), false),
    ];
    for (info, saved, fires) in cases {
        let scratch = scratch_dir("reddit-cleanup-hook");
        let marker = scratch.path().join("fired");
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/info.json"))
            .respond_with(info.response(&listing))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/user/psophis/saved.json"))
            .respond_with(saved.unwrap_or(RedditAnswer::Ok).response(&listing))
            .expect(u64::from(saved.is_some()))
            .mount(&server)
            .await;
        let pinboard = FakePinboard {
            all: vec![stored_at("https://www.reddit.com/r/rust/comments/abc/x/")],
            ..Default::default()
        };
        let pass = RedditCleanup {
            opts: reddit::cleanup::RedditCleanupOpts {
                mark_nsfw: true,
                fix_titles: true,
                config: RedditConfig::default(),
                dates: NO_DATING,
                configured: Vec::new(),
            },
            client: Some(RedditInfoClient::with_base_url(
                Some("reddit_session=synthetic".into()),
                Some("psophis"),
                server.uri(),
            )),
        };
        let cleanup = SourceCleanup {
            hook: HookOnce::new(Some(format!("touch {}", marker.display()))),
            passes: vec![CleanupPass::Reddit(pass)],
        };

        let (result, _) =
            crate::http::recording_waits(cleanup.run(0, "pinboard", &pinboard.cleanup_store()))
                .await;

        let case = format!("{info:?} then {saved:?}");
        assert_eq!(marker.exists(), fires, "{case}");
        assert_eq!(
            result.is_ok(),
            saved == Some(RedditAnswer::Ok),
            "{case}: {result:?}"
        );
    }
}

/// One fetch serves both destinations: each is written only what it lacks, with its own
/// settings, and a failed write to one leaves the other's alone.
#[tokio::test]
async fn a_sync_writes_each_destination_what_it_lacks_with_its_own_settings() {
    let hn = MockServer::start().await;
    let favorites = r#"<html op="favorites"><body><table>
        <tr class="athing" id="1"><td>x</td></tr>
        <tr class="athing" id="2"><td>x</td></tr></table></body></html>"#;
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .respond_with(ResponseTemplate::new(200).set_body_string(favorites))
        .expect(2)
        .mount(&hn)
        .await;
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "hits": [
            { "objectID": "1", "title": "Ask HN: one", "author": "a", "_tags": ["story"] },
            { "objectID": "2", "title": "Ask HN: two", "author": "a", "_tags": ["story"] },
        ] })),
        )
        .mount(&algolia)
        .await;
    let server_answering = async |result: &str| {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/posts/add"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "result_code": result })),
            )
            .mount(&server)
            .await;
        server
    };
    let (first, second) = (
        server_answering("something went wrong").await,
        server_answering("done").await,
    );
    let mut public = destination_at(&second, &[]);
    public.label = "pinboard[second]".into();
    public.tiers.overrides.public = Some(true);
    let destinations = [
        destination_at(
            &first,
            &[stored_at("https://news.ycombinator.com/item?id=1")],
        ),
        public,
    ];
    let job = SyncJob {
        client: crate::jobs::SourceClient::HackerNews(
            crate::hackernews::HackerNewsClient::with_base_urls(
                "u".into(),
                HackerNewsConfig::default(),
                hn.uri(),
                algolia.uri(),
            ),
        ),
        label: "hackernews[u]".into(),
        hook: None,
        settings: SourceTiers::new::<HackerNewsAccount>(
            WriteSettings::default(),
            None,
            &Config::default(),
        ),
    };

    let (result, _) = crate::http::recording_waits(run_sync_jobs(
        vec![job],
        AllRun::default(),
        &destinations,
        WriteMode::Live,
    ))
    .await;

    let written = async |server: &MockServer| {
        let mut added: Vec<(String, String)> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| {
                let of = |key: &str| {
                    let mut pairs = request.url.query_pairs();
                    pairs.find(|(k, _)| k == key).unwrap().1.into_owned()
                };
                (of("url"), of("shared"))
            })
            .collect();
        added.sort();
        added
    };
    let item = |id: u8| format!("https://news.ycombinator.com/item?id={id}");
    assert_eq!(written(&first).await, [(item(2), "no".to_owned())]);
    assert_eq!(
        written(&second).await,
        [(item(1), "yes".to_owned()), (item(2), "yes".to_owned())]
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        "1 bookmark(s) failed to write"
    );
}

/// A Pinboard that takes every write.
async fn accepting_pinboard() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "result_code": "done" })),
        )
        .mount(&server)
        .await;
    server
}

/// The `url` of every request to `endpoint` on `server`, in order.
async fn urls_sent(server: &MockServer, endpoint: &str) -> Vec<String> {
    let requests = server.received_requests().await.unwrap();
    requests
        .iter()
        .filter(|request| request.url.path() == endpoint)
        .map(|request| {
            let mut pairs = request.url.query_pairs();
            pairs.find(|(key, _)| key == "url").unwrap().1.into_owned()
        })
        .collect()
}

/// Three destinations, for a run whose `pinboard[down]` can't be read.
const ONE_DOWN: &str = "[[pinboard]]\nname = \"a\"\n[[pinboard]]\nname = \"down\"\n\
                        [[pinboard]]\nname = \"b\"\n";

/// Opens `pinboard[a]` and `pinboard[b]` at their servers, each holding `bookmarks`.
fn opening<'a>(
    a: &'a MockServer,
    b: &'a MockServer,
    bookmarks: &'a [Bookmark],
) -> impl AsyncFn(&Destination) -> Result<OpenDestination> + 'a {
    async move |destination: &Destination| {
        let server = match destination.name() {
            "a" => a,
            "b" => b,
            other => bail!("{other} is down"),
        };
        Ok(OpenDestination {
            label: destination.label(),
            ..destination_at(server, bookmarks)
        })
    }
}

#[tokio::test]
async fn a_sync_still_writes_the_destinations_it_could_read() {
    let gist = "https://gist.github.com/u/1";
    let github = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gists/starred"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&github)
        .await;
    Mock::given(method("GET"))
        .and(path("/user/starred"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                "starred_at": "2024-01-01T00:00:00Z",
                "repo": { "full_name": "o/r", "html_url": "https://github.com/o/r" }
            }])),
        )
        .mount(&github)
        .await;
    let config = Config::parse(ONE_DOWN).unwrap();
    let (a, b) = (accepting_pinboard().await, accepting_pinboard().await);
    let job = SyncJob {
        client: crate::jobs::SourceClient::GitHub(GitHubClient::with_base_url(
            "tok".into(),
            GitHubConfig::default(),
            github.uri(),
        )),
        label: "github".into(),
        hook: None,
        settings: SourceTiers::new::<GitHubAccount>(WriteSettings::default(), None, &config),
    };

    let (result, _) = crate::http::recording_waits(sync_to(
        &Destination::all(&config),
        opening(&a, &b, &[stored_at(gist)]),
        vec![job],
        AllRun::default(),
        WriteMode::Live,
    ))
    .await;

    assert_eq!(
        result.unwrap_err().to_string(),
        "couldn't read pinboard[down]"
    );
    for server in [&a, &b] {
        assert_eq!(
            urls_sent(server, "/posts/add").await,
            ["https://github.com/o/r"]
        );
    }
}

/// A Reddit pass moving links to `domain`, with no lookups.
fn moving_to(domain: &str) -> CleanupPass {
    CleanupPass::Reddit(RedditCleanup {
        opts: reddit::cleanup::RedditCleanupOpts {
            mark_nsfw: false,
            fix_titles: false,
            config: RedditConfig {
                domain: domain.into(),
                ..RedditConfig::default()
            },
            dates: NO_DATING,
            configured: Vec::new(),
        },
        client: None,
    })
}

/// Each destination gets its own pass, not another's, and one that can't be read stops
/// neither.
#[tokio::test]
async fn a_cleanup_runs_each_destinations_own_pass() {
    let config = Config::parse(ONE_DOWN).unwrap();
    let destinations = Destination::all(&config);
    let post = |domain: &str| format!("https://{domain}/r/rust/comments/abc/x/");
    let stored = [stored_at(&post("www.reddit.com"))];
    let cleanup = || SourceCleanup {
        hook: HookOnce::new(None),
        passes: vec![
            moving_to("old.reddit.com"),
            moving_to("unused.reddit.com"),
            moving_to("new.reddit.com"),
        ],
    };
    for all in [false, true] {
        let (a, b) = (accepting_pinboard().await, accepting_pinboard().await);
        let open = opening(&a, &b, &stored);
        let (result, _) = crate::http::recording_waits(async {
            if all {
                let run = AllRun::default();
                clean_up_all(&destinations, open, &[cleanup()], run, WriteMode::Live).await
            } else {
                run_cleanup_source(&destinations, open, &cleanup(), WriteMode::Live).await
            }
        })
        .await;

        assert_eq!(
            result.unwrap_err().to_string(),
            "couldn't read pinboard[down]",
            "--all: {all}"
        );
        for (server, domain) in [(&a, "old.reddit.com"), (&b, "new.reddit.com")] {
            assert_eq!(
                urls_sent(server, "/posts/add").await,
                [post(domain)],
                "--all: {all}"
            );
        }
    }
}

#[tokio::test]
async fn a_failed_cleanup_pass_fails_a_run_over_several_destinations() {
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(400))
        .mount(&algolia)
        .await;
    let config = Config::parse("[[pinboard]]\nname = \"a\"\n[[pinboard]]\nname = \"b\"\n").unwrap();
    let destinations = Destination::all(&config);
    let failing = || {
        CleanupPass::HackerNews(HackerNewsCleanup {
            opts: HackerNewsCleanupOpts {
                link_discussions: false,
                dates: NO_DATING,
                config: HackerNewsConfig::default(),
            },
            client: AlgoliaClient::with_base_url(algolia.uri()),
        })
    };
    let cleanup = SourceCleanup {
        hook: HookOnce::new(None),
        passes: vec![failing(), moving_to("old.reddit.com")],
    };
    let (a, b) = (accepting_pinboard().await, accepting_pinboard().await);
    let stored = [stored_at("https://news.ycombinator.com/item?id=42")];

    let source = run_cleanup_source(
        &destinations,
        opening(&a, &b, &stored),
        &cleanup,
        WriteMode::Live,
    )
    .await;
    let all = clean_up_all(
        &destinations,
        opening(&a, &b, &stored),
        &[cleanup],
        AllRun::default(),
        WriteMode::Live,
    )
    .await;

    for result in [source, all] {
        assert_eq!(result.unwrap_err().to_string(), "1 account(s) failed");
    }
}
