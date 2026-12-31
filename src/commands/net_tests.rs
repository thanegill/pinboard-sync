use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use super::*;
use crate::bookmark::Bookmark;
use crate::config::WriteSettings;
use crate::destination::DestinationClient;
use crate::jobs::backup_jobs::BackupClient;
use crate::pinboard::PinboardClient;
use crate::reddit::RedditClient;
use crate::test_support::{FakePinboard, NO_DATING, open_destination, stored_at};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

mod duplicates;
mod imported;
mod long_tags;
mod notes;
mod pinboard_rows;
mod tag_case;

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
        error.to_string().starts_with("Algolia returned 400"),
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
        "1 account(s) failed (hackernews[down]); pinboard: 1 bookmark(s) failed to write"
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
            label: "reddit".into(),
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
        server_answering("must provide title").await,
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
        "pinboard: 1 bookmark(s) failed to write"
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

/// A sync of the stars `github` lists.
fn stars_job(github: &MockServer, config: &Config) -> SyncJob {
    SyncJob {
        client: crate::jobs::SourceClient::GitHub(GitHubClient::with_base_url(
            "tok".into(),
            GitHubConfig::stars_only(),
            github.uri(),
        )),
        label: "github".into(),
        hook: None,
        settings: SourceTiers::new::<GitHubAccount>(WriteSettings::default(), None, config),
    }
}

fn reddit_job(reddit: &MockServer, session: &str, config: &Config) -> SyncJob {
    SyncJob {
        client: crate::jobs::SourceClient::Reddit(RedditClient::with_base_url(
            Some(session.into()),
            "psophis",
            reddit.uri(),
        )),
        label: "reddit".into(),
        hook: None,
        settings: SourceTiers::new::<RedditAccount>(WriteSettings::default(), None, config),
    }
}

/// A star `o/N` for each of `numbers`, newest first, 10 to a page.
async fn github_with_stars(numbers: std::ops::RangeInclusive<usize>) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user/starred"))
        .respond_with(move |request: &wiremock::Request| {
            let mut query = request.url.query_pairs();
            let page: usize = query
                .find(|(key, _)| key == "page")
                .map_or(1, |(_, page)| page.parse().unwrap());
            let stars: Vec<_> = numbers
                .clone()
                .skip((page - 1) * 10)
                .take(10)
                .map(|number| {
                    serde_json::json!({
                        "starred_at": "2024-01-01T00:00:00Z",
                        "repo": {
                            "full_name": format!("o/{number}"),
                            "html_url": format!("https://github.com/o/{number}"),
                        }
                    })
                })
                .collect();
            let answer = ResponseTemplate::new(200).set_body_json(stars);
            if page * 10 >= numbers.clone().count() {
                return answer;
            }
            let next = format!("<https://api.github.com/user/starred?page={}>", page + 1);
            answer.insert_header("Link", format!("{next}; rel=\"next\""))
        })
        .mount(&server)
        .await;
    server
}

/// What a server holds, and when it answers 500.
#[derive(Default)]
struct FlakyStore {
    held: Vec<String>,
    /// Each starts once this many bookmarks are held, and ends after this many requests.
    outages: Vec<(usize, usize)>,
    /// The URLs it never takes.
    broken: Vec<String>,
}

impl FlakyStore {
    fn is_down(&mut self) -> bool {
        let held = self.held.len();
        let outage = self
            .outages
            .iter_mut()
            .find(|(starts_at, failures_left)| *starts_at == held && *failures_left > 0);
        outage.is_some_and(|(_, failures_left)| {
            *failures_left -= 1;
            true
        })
    }

    /// Whether it took `url`.
    fn take(&mut self, url: &str) -> bool {
        assert!(!self.held.iter().any(|held| held == url), "{url} again");
        let is_taken = !self.broken.iter().any(|broken| broken == url);
        if is_taken {
            self.held.push(url.to_owned());
        }
        is_taken
    }

    /// The page of linkding's listing that `request` asks for.
    fn page(&self, request: &wiremock::Request) -> serde_json::Value {
        let number = |key: &str| -> usize {
            let mut query = request.url.query_pairs();
            query.find(|(k, _)| k == key).unwrap().1.parse().unwrap()
        };
        let results: Vec<_> = self
            .held
            .iter()
            .enumerate()
            .skip(number("offset"))
            .take(number("limit"))
            .map(|(id, url)| serde_json::json!({ "id": id, "url": url }))
            .collect();
        serde_json::json!({ "count": self.held.len(), "results": results })
    }
}

/// Pinboard and linkding in one server, keeping what they are sent in `store`.
async fn flaky_server(store: &Arc<Mutex<FlakyStore>>) -> MockServer {
    let server = MockServer::start().await;
    let store = Arc::clone(store);
    let answer = move |request: &wiremock::Request| {
        let mut store = store.lock().unwrap();
        if store.is_down() {
            return ResponseTemplate::new(500);
        }
        let body = match (request.method.as_str(), request.url.path()) {
            (_, "/posts/add") => {
                let mut query = request.url.query_pairs();
                if !store.take(&query.find(|(key, _)| key == "url").unwrap().1) {
                    return ResponseTemplate::new(500);
                }
                serde_json::json!({ "result_code": "done" })
            }
            ("POST", _) => {
                let sent: serde_json::Value = request.body_json().unwrap();
                if !store.take(sent["url"].as_str().unwrap()) {
                    return ResponseTemplate::new(500);
                }
                sent
            }
            (_, "/api/bookmarks/") => store.page(request),
            _ => serde_json::json!({ "count": 0, "results": [] }),
        };
        ResponseTemplate::new(200).set_body_json(body)
    };
    Mock::given(wiremock::matchers::any())
        .respond_with(answer)
        .mount(&server)
        .await;
    server
}

/// A linkding holding `bookmarks` whose requests go to `server`.
fn linkding_at(server: &MockServer, bookmarks: &[Bookmark]) -> OpenDestination {
    let account = crate::config::LinkdingAccount {
        url: server.uri(),
        token: Some("t".into()),
        ..Default::default()
    };
    let client = crate::linkding::LinkdingClient::reusing_connections(&account);
    OpenDestination {
        client: DestinationClient::Linkding(client),
        ..open_destination(bookmarks)
    }
}

type Open = fn(&MockServer, &[Bookmark]) -> OpenDestination;
const OPENS: [Open; 2] = [destination_at, linkding_at];

/// A run of the stars in `numbers`, to the destination `open` makes of `store`'s server.
async fn sync_stars(
    numbers: std::ops::RangeInclusive<usize>,
    store: &Arc<Mutex<FlakyStore>>,
    config: &Config,
    open: Open,
) -> (String, Vec<String>) {
    let github = github_with_stars(numbers).await;
    let server = flaky_server(store).await;
    let held: Vec<_> = {
        let store = store.lock().unwrap();
        store.held.iter().map(|url| stored_at(url)).collect()
    };
    let job = stars_job(&github, config);
    let destination = [open(&server, &held)];
    let run = run_sync_jobs(vec![job], AllRun::default(), &destination, WriteMode::Live);
    let run = Box::pin(crate::http::recording_waits(run));
    let ((result, _), logs) = crate::test_support::capturing_logs(run).await;
    let verdict = result.map_or_else(|e| e.to_string(), |()| "ok".into());
    (verdict, logs)
}

/// Each write takes 5 failed attempts to give up on. The store works again after each
/// outage, so a run that went on would write whole pages above what failed, and later runs
/// stop there.
#[tokio::test]
async fn no_star_is_left_out_for_good_by_a_store_that_fails_for_a_while() {
    const ATTEMPTS: usize = 5;
    for (outages, held_after_first, verdict) in [
        (vec![(3, 2 * ATTEMPTS)], 25, "ok"),
        (vec![(3, 3 * ATTEMPTS)], 25, "ok"),
        (
            vec![(3, 4 * ATTEMPTS)],
            3,
            "pinboard: 4 bookmark(s) failed to write, 18 more not written",
        ),
        (
            vec![(3, ATTEMPTS), (4, 4 * ATTEMPTS)],
            4,
            "pinboard: 4 bookmark(s) failed to write, 17 more not written",
        ),
        (
            vec![(3, ATTEMPTS), (20, 4 * ATTEMPTS)],
            20,
            "pinboard: 4 bookmark(s) failed to write, 1 more not written",
        ),
    ] {
        for open in OPENS {
            let store = Arc::new(Mutex::new(FlakyStore {
                outages: outages.clone(),
                ..Default::default()
            }));
            let (first, _) = sync_stars(1..=25, &store, &Config::default(), open).await;
            assert_eq!(first, verdict);
            assert_eq!(store.lock().unwrap().held.len(), held_after_first);

            let (second, _) = sync_stars(1..=25, &store, &Config::default(), open).await;
            assert_eq!(second, "ok");
            let held = distinct_held(&store);
            assert_eq!(held.len(), 25, "after {outages:?}");
        }
    }
}

fn distinct_held(store: &Mutex<FlakyStore>) -> HashSet<String> {
    store.lock().unwrap().held.iter().cloned().collect()
}

/// 3 stars arrive before each run but the first.
#[tokio::test]
async fn stars_a_store_never_takes_hold_up_no_others() {
    for broken in [
        vec![10, 9, 8],
        vec![25, 17, 10],
        vec![25, 24, 17, 16, 10, 9],
    ] {
        for open in OPENS {
            let url = |number: usize| format!("https://github.com/o/{number}");
            let broken: Vec<_> = broken.iter().map(|&number| url(number)).collect();
            let store = Arc::new(Mutex::new(FlakyStore {
                broken: broken.clone(),
                ..Default::default()
            }));
            for newest in [7, 4, 1] {
                let (verdict, logs) =
                    sync_stars(newest..=25, &store, &Config::default(), open).await;
                let failed = broken.len();
                assert_eq!(
                    verdict,
                    format!("pinboard: {failed} bookmark(s) failed to write")
                );
                let mut wanted: HashSet<_> = (newest..=25).map(url).collect();
                for url in &broken {
                    wanted.remove(url);
                    let named = format!("ERROR pinboard: adding bookmark {url}:");
                    assert!(logs.iter().any(|line| line.starts_with(&named)), "{url}");
                }
                assert_eq!(distinct_held(&store), wanted);
            }
        }
    }
}

/// An `all` run repeated as `auto` could stop at a page that was there before it. A number
/// reads every page each time.
#[tokio::test]
async fn a_stopped_run_says_which_limit_to_repeat_it_with_unless_it_was_ordinary() {
    for (limit, advice) in [
        ("\"auto\"", ""),
        ("\"all\"", "; run again with `--limit all`"),
        ("20", "; run again with the same limit"),
    ] {
        let config = Config::parse(&format!("[defaults.github]\nlimit = {limit}")).unwrap();
        let store = Arc::new(Mutex::new(FlakyStore {
            outages: vec![(0, usize::MAX)],
            ..Default::default()
        }));
        let (verdict, _) = sync_stars(1..=20, &store, &config, destination_at).await;
        let stopped = "pinboard: 4 bookmark(s) failed to write, 16 more not written";
        assert_eq!(verdict, format!("{stopped}{advice}"));

        store.lock().unwrap().outages.clear();
        let (verdict, _) = sync_stars(1..=20, &store, &config, destination_at).await;
        assert_eq!(verdict, "ok");
    }
}

/// What makes one of the two destinations fail in
/// [`pinboard_and_linkding_are_written_though_the_other_fails`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Down {
    PinboardRead,
    LinkdingRead,
    LinkdingWrite,
}

#[tokio::test]
async fn pinboard_and_linkding_are_written_though_the_other_fails() {
    for (down, wanted) in [
        (Down::PinboardRead, "couldn't read pinboard"),
        (Down::LinkdingRead, "couldn't read linkding"),
        (
            Down::LinkdingWrite,
            "linkding: 1 bookmark(s) failed to write",
        ),
    ] {
        let (github, linkding) = (github_with_stars(1..=1).await, MockServer::start().await);
        let pinboard = accepting_pinboard().await;
        let read = if down == Down::LinkdingRead {
            ResponseTemplate::new(503)
        } else {
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "count": 0, "results": [] }))
        };
        Mock::given(method("GET"))
            .respond_with(read)
            .mount(&linkding)
            .await;
        Mock::given(method("POST"))
            .respond_with(move |request: &wiremock::Request| {
                if down == Down::LinkdingWrite {
                    return ResponseTemplate::new(400);
                }
                let sent: serde_json::Value = request.body_json().unwrap();
                ResponseTemplate::new(201).set_body_json(sent)
            })
            .mount(&linkding)
            .await;
        let config = Config::parse(&format!(
            "[[linkding]]\nurl = \"{}\"\ntoken = \"t\"\n[[pinboard]]\n",
            linkding.uri()
        ))
        .unwrap();
        let open = async |destination: &Destination| match destination {
            Destination::Linkding { .. } => destination.open(TokenFlag::NotTaken).await,
            Destination::Pinboard { .. } if down == Down::PinboardRead => bail!("down"),
            Destination::Pinboard { .. } => Ok(destination_at(&pinboard, &[])),
        };

        let (result, _) = crate::http::recording_waits(sync_to(
            &Destination::all(&config),
            open,
            vec![stars_job(&github, &config)],
            AllRun::default(),
            WriteMode::Live,
        ))
        .await;

        assert_eq!(result.unwrap_err().to_string(), wanted, "{down:?}");
        let to_pinboard = urls_sent(&pinboard, "/posts/add").await.len();
        let requests = linkding.received_requests().await.unwrap();
        let to_linkding = requests
            .iter()
            .filter(|request| request.method == wiremock::http::Method::POST)
            .count();
        assert_eq!(
            (to_pinboard, to_linkding),
            (
                usize::from(down != Down::PinboardRead),
                usize::from(down != Down::LinkdingRead)
            ),
            "{down:?}"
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
    let twice = stored_at("https://www.reddit.com/r/rust/comments/twice/x/");
    let stored = [stored_at(&post("www.reddit.com")), twice.clone(), twice];
    let cleanup = || SourceCleanup {
        label: "reddit".into(),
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
        let run = async {
            if all {
                let run = AllRun::default();
                clean_up_all(
                    &destinations,
                    open,
                    &[cleanup()],
                    run,
                    WriteMode::Live,
                    Some(true),
                )
                .await
            } else {
                run_cleanup_source(&destinations, open, &cleanup(), WriteMode::Live, Some(true))
                    .await
            }
        };
        let run = Box::pin(crate::http::recording_waits(run));
        let ((result, _), logs) = crate::test_support::capturing_logs(run).await;

        assert_eq!(
            result.unwrap_err().to_string(),
            "couldn't read pinboard[down]",
            "--all: {all}"
        );
        let mut twice = logs.iter().filter(|line| line.contains("more than once"));
        for label in ["pinboard[a]", "pinboard[b]"] {
            let line = twice.next().unwrap();
            assert!(line.starts_with(&format!("WARN {label}: ")), "{line}");
        }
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
        label: "hackernews".into(),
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
        Some(true),
    )
    .await;
    let all = clean_up_all(
        &destinations,
        opening(&a, &b, &stored),
        &[cleanup],
        AllRun::default(),
        WriteMode::Live,
        Some(true),
    )
    .await;

    for result in [source, all] {
        assert_eq!(
            result.unwrap_err().to_string(),
            "1 account(s) failed (hackernews on pinboard[a])"
        );
    }
}

/// `/api/info` with one post, and an Algolia with one story, in one server.
async fn reddit_and_algolia() -> MockServer {
    use serde_json::json;
    let sources = MockServer::start().await;
    let post = json!({ "kind": "Listing", "data": { "after": null, "children": [{
        "kind": "t3",
        "data": { "name": "t3_abc", "title": "The post", "subreddit": "rust", "author": "ann",
                  "permalink": "/r/rust/comments/abc/x/", "over_18": true },
    }] } });
    let story = json!({ "hits": [{
        "objectID": "42", "title": "Cool", "url": "https://example.com/x", "author": "alice",
        "_tags": ["story", "author_alice", "story_42"],
    }] });
    for (at, answer) in [("/api/info.json", post), ("/api/v1/search", story)] {
        Mock::given(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .mount(&sources)
            .await;
    }
    sources
}

fn reddit_pass(sources: &MockServer) -> CleanupPass {
    CleanupPass::Reddit(RedditCleanup {
        opts: reddit::cleanup::RedditCleanupOpts {
            mark_nsfw: true,
            fix_titles: true,
            config: RedditConfig::default(),
            dates: NO_DATING,
            configured: Vec::new(),
        },
        client: Some(RedditInfoClient::with_base_url(
            Some("reddit_session=x".into()),
            None,
            sources.uri(),
        )),
    })
}

/// With `--link-discussions`.
fn hackernews_pass(sources: &MockServer) -> CleanupPass {
    CleanupPass::HackerNews(HackerNewsCleanup {
        opts: HackerNewsCleanupOpts {
            link_discussions: true,
            dates: NO_DATING,
            config: HackerNewsConfig {
                link_tag: "to-link".into(),
                ..HackerNewsConfig::default()
            },
        },
        client: AlgoliaClient::with_base_url(sources.uri()),
    })
}

/// A pass, what linkding holds, the changes wanted there, and the bookmark that stays.
type LinkdingCase<'a> = (
    &'a dyn Fn() -> CleanupPass,
    Vec<serde_json::Value>,
    &'a [&'a str],
    i64,
);

/// Each source's own cleanup, over two linkdings and a Pinboard, the first of which takes no
/// writes: the others are cleaned all the same, and a second run finds nothing to do.
#[tokio::test]
async fn reddit_and_hackernews_are_cleaned_up_on_linkding_though_another_destination_fails() {
    use crate::linkding::fake::{Fake, Fault, held, with};
    use serde_json::json;

    let sources = reddit_and_algolia().await;
    let (reddit, hackernews) = (|| reddit_pass(&sources), || hackernews_pass(&sources));
    let reddit_post = || {
        let old = "https://www.reddit.com/r/rust/comments/abc/x/";
        vec![with(held(1, old), &json!({ "title": "www.reddit.com" }))]
    };
    let item_article_and_other = || {
        let tagged = json!({ "tag_names": ["to-link"] });
        vec![
            held(1, "https://news.ycombinator.com/item?id=42"),
            with(held(2, "https://example.com/x"), &tagged),
        ]
    };
    let only_article = || item_article_and_other().split_off(1);

    let cases: [LinkdingCase<'_>; 3] = [
        (&reddit, reddit_post(), &["PATCH 1"], 1),
        (
            &hackernews,
            item_article_and_other(),
            &["PATCH 2", "DELETE 1", "PATCH 2"],
            2,
        ),
        (&hackernews, only_article(), &["PATCH 2"], 2),
    ];
    for (pass, bookmarks, wanted, kept) in cases {
        let failing = Fake::holding(bookmarks.clone()).await;
        failing.fail(Fault::unmade("PATCH", usize::MAX));
        let working = Fake::holding(bookmarks).await;
        let pinboard = accepting_pinboard().await;
        let config = Config::parse(&format!(
            "[[linkding]]\nname = \"a\"\nurl = \"{}\"\ntoken = \"t\"\n\
             [[pinboard]]\n\
             [[linkding]]\nname = \"b\"\nurl = \"{}\"\ntoken = \"t\"\n",
            failing.server.uri(),
            working.server.uri()
        ))
        .unwrap();
        let destinations = Destination::all(&config);
        let client = failing.client();
        let stored = naming_destination("linkding[a]", client.all())
            .await
            .unwrap();
        let open = async |destination: &Destination| {
            let client = match destination.name() {
                "a" => failing.client(),
                "b" => working.client(),
                _ => return Ok(destination_at(&pinboard, &stored)),
            };
            Ok(OpenDestination {
                label: destination.label(),
                bookmarks: client.all().await?,
                client,
                ..open_destination(&[])
            })
        };
        let cleanup = SourceCleanup {
            label: "test".into(),
            hook: HookOnce::new(None),
            passes: destinations.iter().map(|_| pass()).collect(),
        };
        let run = async || {
            let run =
                run_cleanup_source(&destinations, open, &cleanup, WriteMode::Live, Some(true));
            Box::pin(crate::http::recording_waits(run)).await.0
        };

        let error = run().await.unwrap_err().to_string();

        assert_eq!(error, "1 account(s) failed (test on linkding[a])");
        assert_eq!(failing.changes(), [""; 0]);
        let changes = working.changes();
        let made: Vec<&str> = changes
            .iter()
            .map(|change| change.split(" {").next().unwrap())
            .collect();
        assert_eq!(made, wanted, "{changes:?}");
        assert_ne!(urls_sent(&pinboard, "/posts/add").await, [""; 0]);
        let bookmark = working.bookmark(kept);
        if wanted == ["PATCH 1"] {
            assert_eq!(bookmark["title"], "The post");
            assert_eq!(
                bookmark["url"],
                "https://old.reddit.com/r/rust/comments/abc/x/"
            );
            let tags = bookmark["tag_names"].to_string();
            assert!(tags.contains("nsfw"), "{tags}");
        } else {
            let note = bookmark["notes"].as_str().unwrap();
            assert!(note.contains("HN Link: "), "{note}");
        }

        run().await.unwrap_err();
        assert_eq!(working.changes(), changes, "a second run");
    }
}

/// What `pass` makes of `bookmark`, the only one on a linkding that keeps notes in the
/// description now: its description and notes, once a second run changed nothing.
async fn after_moving_notes(pass: &CleanupPass, bookmark: serde_json::Value) -> (String, String) {
    use crate::config::{LinkdingAccount, NoteField};
    use crate::linkding::fake::Fake;

    let fake = Fake::holding(vec![bookmark]).await;
    let run = async || {
        let client = fake.client_with(LinkdingAccount {
            note_field: Some(NoteField::Description),
            ..LinkdingAccount::default()
        });
        let run = async {
            let view = AccountView::new(client.all().await.unwrap());
            let store = CleanupStore::new(&client, view, WriteMode::Live, OnDuplicate::Merge);
            naming_source("test", pass.run(&store)).await.unwrap();
        };
        naming_destination("linkding", run).await;
        fake.changes()
    };
    let changes = run().await;
    assert_eq!(run().await, changes, "a second run");
    let stored = fake.bookmark(1);
    let text = |field: &str| stored[field].as_str().unwrap().to_owned();
    (text("description"), text("notes"))
}

/// An article's date is its own, not the story's, so converting its note leaves even one that
/// `stale_to_now` would replace.
#[tokio::test]
async fn converting_an_articles_note_keeps_its_date() {
    use crate::linkding::fake::{Fake, held, with};
    use serde_json::json;

    let sources = reddit_and_algolia().await;
    let note = "HN Link: https://news.ycombinator.com/item?id=42";
    let texts = json!({ "notes": "", "description": note });
    let fake = Fake::holding(vec![with(held(1, "https://example.com/x"), &texts)]).await;
    let pass = CleanupPass::HackerNews(HackerNewsCleanup {
        opts: HackerNewsCleanupOpts {
            link_discussions: false,
            dates: crate::timefmt::DateOpts {
                use_post_date: true,
                max_age_days: 1,
                stale_to_now: true,
            },
            config: HackerNewsConfig::default(),
        },
        client: AlgoliaClient::with_base_url(sources.uri()),
    });
    let client = fake.client();
    let run = async {
        let view = AccountView::new(client.all().await.unwrap());
        let store = CleanupStore::new(&client, view, WriteMode::Live, OnDuplicate::Merge);
        naming_source("hackernews", pass.run(&store)).await.unwrap();
    };
    naming_destination("linkding", run).await;

    let sent = json!({ "description": "", "notes": note });
    assert_eq!(fake.changes(), [format!("PATCH 1 {sent}")]);
}

/// The link is new text, so it goes to the field in use; the note in the other one may be the
/// user's, or another source's, so it stays, and one that has the link gets no second.
#[tokio::test]
async fn link_discussions_adds_only_the_link_beside_a_note_in_the_other_field() {
    use crate::linkding::fake::{held, with};
    use serde_json::json;

    const LINK: &str = "HN Link: https://news.ycombinator.com/item?id=42";
    let sources = reddit_and_algolia().await;
    let annotated = format!("{LINK}\n\nmine");
    for (notes, wanted) in [
        ("> a star's", (LINK, "> a star's")),
        ("mine", (LINK, "mine")),
        ("", (LINK, "")),
        (LINK, (LINK, "")),
        (&annotated, ("", &annotated)),
    ] {
        let fields = json!({ "notes": notes, "tag_names": ["to-link"] });
        let bookmark = with(held(1, "https://example.com/x"), &fields);
        let (description, kept) = after_moving_notes(&hackernews_pass(&sources), bookmark).await;
        assert_eq!((description.as_str(), kept.as_str()), wanted, "{notes}");
    }
}

/// The notes of 250 articles: one request per 100 to convert them, and none for notes that are
/// converted already or that no conversion could be for.
#[tokio::test]
async fn hackernews_looks_up_only_the_notes_it_may_convert() {
    use crate::config::{LinkdingAccount, NoteField};
    use crate::linkding::fake::{Fake, held, with};
    use serde_json::json;

    let algolia = MockServer::start().await;
    Mock::given(path("/api/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "hits": [] })))
        .mount(&algolia)
        .await;
    let mut asked = 0;
    for (field, added, wanted) in [
        ("notes", "", 3),
        ("notes", "\n\n> said", 3),
        ("notes", "\r\n\r\n> said", 3),
        ("notes", "\n\nmine", 0),
        ("notes", "\n\n> said\n\nmine", 0),
        ("notes", "\nmine", 0),
        ("description", "", 0),
        ("description", "\n\n> said", 0),
    ] {
        let bookmarks = (1..=250).map(|id| {
            let note = format!("HN Link: https://news.ycombinator.com/item?id={id}{added}");
            let mut texts = json!({ "notes": "", "description": "" });
            texts[field] = json!(note);
            texts["date_added"] = json!("2020-01-01T00:00:00Z");
            with(held(id, &format!("https://example.com/{id}")), &texts)
        });
        let fake = Fake::holding(bookmarks.collect()).await;
        let client = fake.client_with(LinkdingAccount {
            note_field: Some(NoteField::Description),
            ..LinkdingAccount::default()
        });
        let run = async {
            let view = AccountView::new(client.all().await.unwrap());
            let store = CleanupStore::new(&client, view, WriteMode::Live, OnDuplicate::Merge);
            let pass = hackernews_pass(&algolia);
            naming_source("hackernews", pass.run(&store)).await.unwrap();
        };
        crate::http::recording_waits(naming_destination("linkding", run)).await;

        let now = algolia.received_requests().await.unwrap().len();
        assert_eq!(now - asked, wanted, "{field} {added:?}");
        assert_eq!(fake.changes(), [""; 0]);
        asked = now;
    }

    let pinboard = FakePinboard {
        all: vec![Bookmark {
            note: "HN Link: https://news.ycombinator.com/item?id=1".into(),
            ..stored_at("https://example.com/1")
        }],
        ..Default::default()
    };
    let store = pinboard.cleanup_store();
    let pass = hackernews_pass(&algolia);
    let run = naming_source("hackernews", pass.run(&store));
    naming_destination("pinboard", run).await.unwrap();
    let now = algolia.received_requests().await.unwrap().len();
    assert_eq!(now, asked, "Pinboard has no setting to convert to");
}

/// With several destinations, a dry run says which one its lines are about, and one that
/// stopped working gets no further source's pass.
#[tokio::test]
async fn cleanup_all_names_each_destination_and_leaves_one_given_up_on() {
    use crate::linkding::fake::{Fake, Fault, held};

    let sources = reddit_and_algolia().await;
    let stored = || {
        vec![
            held(1, "https://www.reddit.com/r/rust/comments/abc/x/"),
            held(2, "https://news.ycombinator.com/item?id=42"),
        ]
    };
    let refusing = Fake::holding(stored()).await;
    refusing.fail(Fault::unmade("PATCH", usize::MAX).answering(401));
    let working = Fake::holding(stored()).await;
    let config = Config::parse(
        "[[linkding]]\nname = \"a\"\nurl = \"http://127.0.0.1:1\"\ntoken = \"t\"\n\
         [[linkding]]\nname = \"b\"\nurl = \"http://127.0.0.1:1\"\ntoken = \"t\"\n",
    )
    .unwrap();
    let destinations = Destination::all(&config);
    let open = async |destination: &Destination| {
        let client = match destination.name() {
            "a" => refusing.client(),
            _ => working.client(),
        };
        Ok(OpenDestination {
            label: destination.label(),
            bookmarks: client.all().await?,
            client,
            ..open_destination(&[])
        })
    };
    let cleanups = [reddit_pass, hackernews_pass].map(|pass| SourceCleanup {
        label: "reddit".into(),
        hook: HookOnce::new(None),
        passes: destinations.iter().map(|_| pass(&sources)).collect(),
    });
    let run = |mode| {
        clean_up_all(
            &destinations,
            open,
            &cleanups,
            AllRun::default(),
            mode,
            Some(true),
        )
    };

    let dry_run = crate::test_support::capturing_stdout(run(WriteMode::DryRun));
    let (result, printed) = Box::pin(dry_run).await;
    result.unwrap();
    let [first, second] = ["linkding[a]:\n", "linkding[b]:\n"].map(|name| printed.find(name));
    assert!(first == Some(0) && second > first, "{printed}");

    let alone = clean_up_all(
        &destinations[1..],
        open,
        &cleanups,
        AllRun::default(),
        WriteMode::DryRun,
        Some(true),
    );
    let (result, printed) = Box::pin(crate::test_support::capturing_stdout(alone)).await;
    result.unwrap();
    assert!(printed.starts_with("linkding[b]:\n"), "{printed}");

    let live = crate::test_support::capturing_stdout(run(WriteMode::Live));
    let (result, printed) = Box::pin(live).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "1 account(s) failed (reddit on linkding[a])"
    );
    assert_eq!(printed, "");
    assert_eq!(working.changes().len(), 2);
}

/// What becomes of the linkding in a run over it and two Pinboards that work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Linkding {
    Works,
    RefusesWrites,
    IsDown,
    IsPreviewed,
}

impl Linkding {
    const ALL: [Self; 4] = [
        Self::Works,
        Self::RefusesWrites,
        Self::IsDown,
        Self::IsPreviewed,
    ];

    fn mode(self) -> WriteMode {
        WriteMode::from(self == Self::IsPreviewed)
    }
}

fn two_pinboards_and_linkding(linkding: &MockServer) -> Config {
    Config::parse(&format!(
        "[[pinboard]]\n[[pinboard]]\nname = \"work\"\n\
         [[linkding]]\nname = \"home\"\nurl = \"{}\"\ntoken = \"t\"\n",
        linkding.uri()
    ))
    .unwrap()
}

/// The messages about each account, by the labels before them.
type Messages<'l> = std::collections::HashMap<String, Vec<&'l str>>;

const DESTINATIONS: [&str; 4] = [
    "pinboard",
    "pinboard[work]",
    "linkding[home]",
    "linkding[away]",
];
const SOURCES: [&str; 3] = ["github", "github[work]", "reddit[alice]"];

/// The messages of `logs` by what each names: a destination, a source account, or both in
/// that order, each once. Only a line starting with one of `of_the_run` names nothing.
fn by_account<'l>(logs: &'l [String], of_the_run: &[&str]) -> Messages<'l> {
    let mut messages = Messages::new();
    for line in logs {
        let (_, text) = line.split_once(' ').unwrap();
        if of_the_run.iter().any(|start| text.starts_with(start)) {
            continue;
        }
        let (mut named, mut message) = (Vec::new(), text);
        for labels in [&DESTINATIONS[..], &SOURCES[..]] {
            if let Some((label, rest)) = message.split_once(": ") {
                if labels.contains(&label) {
                    named.push(label);
                    message = rest;
                }
            }
        }
        assert!(!named.is_empty(), "{line}");
        for label in DESTINATIONS.into_iter().chain(SOURCES) {
            assert!(!message.contains(&format!("{label}: ")), "{line}");
        }
        messages.entry(named.join(": ")).or_default().push(message);
    }
    messages
}

#[track_caller]
fn assert_says(messages: &Messages<'_>, named: &str, wanted: &str) {
    let said = messages.get(named);
    let found = said.is_some_and(|said| said.iter().any(|message| message.starts_with(wanted)));
    assert!(found, "no {wanted:?} by {named} in {messages:#?}");
}

/// How GitHub answers one of a run's accounts.
#[derive(Clone, Copy, Debug)]
enum GitHubAnswer {
    IsDown,
    LimitsTheRate,
    RefusesTheToken,
}

impl GitHubAnswer {
    const ALL: [Self; 3] = [Self::IsDown, Self::LimitsTheRate, Self::RefusesTheToken];

    async fn server(self) -> MockServer {
        let answer = match self {
            Self::IsDown => ResponseTemplate::new(502),
            Self::LimitsTheRate => {
                ResponseTemplate::new(403).insert_header("x-ratelimit-remaining", "0")
            }
            Self::RefusesTheToken => ResponseTemplate::new(401),
        };
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(answer)
            .mount(&server)
            .await;
        server
    }

    /// The end of the run's error for it, `endpoint` being what was asked for.
    fn error(self, endpoint: &str) -> String {
        match self {
            Self::IsDown => format!("{endpoint} returned 502 Bad Gateway"),
            Self::LimitsTheRate => "GitHub rate limit exhausted".into(),
            Self::RefusesTheToken => "GitHub returned 401".into(),
        }
    }

    /// Check that the hook, which [`FAILING_HOOK`] is, ran and failed for `label` only when
    /// the token was refused.
    #[track_caller]
    fn assert_hook_named(self, messages: &Messages<'_>, label: &str) {
        let hook: Vec<_> = messages
            .iter()
            .flat_map(|(named, said)| said.iter().map(move |message| (named.as_str(), *message)))
            .filter(|(_, message)| message.contains("hook"))
            .collect();
        let wanted = [
            (label, "running the --on-auth-failure hook"),
            (
                label,
                "the --on-auth-failure hook exited with exit status: 3",
            ),
        ];
        let ran = matches!(self, Self::RefusesTheToken);
        assert_eq!(hook, wanted[..if ran { 2 } else { 0 }], "{self:?}");
    }
}

const FAILING_HOOK: &str = "exit 3";

/// A job for the second account, [`stars_job`]'s being `github`.
fn second_job(github: &MockServer, config: &Config) -> SyncJob {
    SyncJob {
        label: "github[work]".into(),
        hook: Some(FAILING_HOOK.into()),
        ..stars_job(github, config)
    }
}

/// An empty linkding, as `state` has it.
async fn linkding_in(state: Linkding) -> MockServer {
    let linkding = MockServer::start().await;
    let read = ResponseTemplate::new(if state == Linkding::IsDown { 503 } else { 200 });
    Mock::given(method("GET"))
        .respond_with(read.set_body_json(serde_json::json!({ "count": 0, "results": [] })))
        .mount(&linkding)
        .await;
    Mock::given(method("POST"))
        .respond_with(move |request: &wiremock::Request| {
            if state == Linkding::RefusesWrites {
                return ResponseTemplate::new(400);
            }
            let sent: serde_json::Value = request.body_json().unwrap();
            ResponseTemplate::new(201).set_body_json(sent)
        })
        .mount(&linkding)
        .await;
    linkding
}

/// A sync of `jobs` to an empty Pinboard, one with the star `o/1`, and `linkding`: its
/// verdict and its log.
async fn sync_logging(
    linkding: &MockServer,
    jobs: impl FnOnce(&Config) -> Vec<SyncJob>,
    mode: WriteMode,
) -> (String, Vec<String>) {
    let pinboard = accepting_pinboard().await;
    let config = two_pinboards_and_linkding(linkding);
    let destinations = Destination::all(&config);
    let open = async |destination: &Destination| match destination {
        Destination::Linkding { .. } => destination.open(TokenFlag::NotTaken).await,
        Destination::Pinboard { .. } => {
            let star = stored_at("https://github.com/o/1");
            let held = usize::from(destination.name() == "work");
            Ok(OpenDestination {
                label: destination.label(),
                ..destination_at(&pinboard, &[star][..held])
            })
        }
    };
    let run = sync_to(&destinations, open, jobs(&config), AllRun::default(), mode);
    let run = Box::pin(crate::http::recording_waits(run));
    let ((result, _), logs) = crate::test_support::capturing_logs(run).await;
    let verdict = result.map_or_else(|e| format!("{e:#}"), |()| "ok".into());
    (verdict, logs)
}

#[tokio::test]
async fn every_line_of_a_sync_names_its_destination() {
    for state in Linkding::ALL {
        let (github, second) = (
            github_with_stars(1..=1).await,
            github_with_stars(1..=2).await,
        );
        let linkding = linkding_in(state).await;
        let jobs = |config: &Config| vec![stars_job(&github, config), second_job(&second, config)];

        let (verdict, logs) = sync_logging(&linkding, jobs, state.mode()).await;

        let messages = by_account(&logs, &["syncing 2 account(s)"]);
        let (wanted_verdict, wanted) = match state {
            Linkding::Works => ("ok", "wrote 2, failed 0"),
            Linkding::RefusesWrites => (
                "linkding[home]: 2 bookmark(s) failed to write",
                "adding bookmark https://github.com/o/1: ",
            ),
            Linkding::IsDown => ("couldn't read linkding[home]", "listing its bookmarks: "),
            Linkding::IsPreviewed => ("ok", "2 new bookmark(s) to write (dry run)"),
        };
        assert_eq!(verdict, wanted_verdict, "{state:?}");
        assert_says(&messages, "linkding[home]", wanted);
        for (named, wanted) in [
            ("github", "127.0.0.1 answered over HTTP/1.1"),
            ("github[work]", "127.0.0.1 answered over HTTP/1.1"),
            ("pinboard: github", "fetched 1, 1 new after dedup"),
            ("pinboard: github[work]", "fetched 2, 2 new after dedup"),
            ("pinboard[work]: github", "fetched 1, 0 new after dedup"),
            (
                "pinboard[work]: github[work]",
                "fetched 2, 1 new after dedup",
            ),
        ] {
            assert_says(&messages, named, wanted);
        }
        if state != Linkding::IsDown {
            for (named, wanted) in [
                ("linkding[home]: github", "fetched 1, 1 new after dedup"),
                (
                    "linkding[home]: github[work]",
                    "fetched 2, 2 new after dedup",
                ),
            ] {
                assert_says(&messages, named, wanted);
            }
        }
    }
}

/// One fetch serves every destination, so its lines name none.
#[tokio::test]
async fn every_line_of_a_failed_fetch_names_its_account_alone() {
    for answer in GitHubAnswer::ALL {
        let (github, second) = (github_with_stars(1..=1).await, answer.server().await);
        let linkding = linkding_in(Linkding::Works).await;
        let jobs = |config: &Config| vec![stars_job(&github, config), second_job(&second, config)];

        let (verdict, logs) = sync_logging(&linkding, jobs, WriteMode::Live).await;

        let messages = by_account(&logs, &["syncing 2 account(s)"]);
        assert_eq!(verdict, "1 account(s) failed (github[work])");
        assert_says(&messages, "github[work]", &answer.error("starred repos"));
        answer.assert_hook_named(&messages, "github[work]");
        assert_says(&messages, "linkding[home]: github", "fetched 1, 1 new");
        assert!(
            !messages
                .keys()
                .any(|named| named.ends_with(": github[work]")),
            "{messages:#?}"
        );
    }
}

#[tokio::test]
async fn every_line_of_a_cleanup_names_its_destination_and_source() {
    use crate::linkding::fake::{Fake, Fault, held};

    let post = "https://www.reddit.com/r/rust/comments/abc/x/";
    let repo = "https://github.com/o/r";
    let sources = reddit_and_algolia().await;
    let states = Linkding::ALL
        .into_iter()
        .zip(GitHubAnswer::ALL.into_iter().cycle());
    for (state, answer) in states {
        let linkding = Fake::holding(vec![held(1, post), held(2, repo)]).await;
        match state {
            Linkding::RefusesWrites => {
                linkding.fail(Fault::unmade("PATCH", usize::MAX));
            }
            Linkding::IsDown => linkding.fail(Fault::unmade("GET", usize::MAX)),
            Linkding::Works | Linkding::IsPreviewed => {}
        }
        let pinboard = accepting_pinboard().await;
        let config = two_pinboards_and_linkding(&linkding.server);
        let destinations = Destination::all(&config);
        let open = async |destination: &Destination| match destination {
            Destination::Linkding { .. } => destination.open(TokenFlag::NotTaken).await,
            Destination::Pinboard { .. } => {
                let stored = [stored_at(post), stored_at(post), stored_at(repo)];
                let held = if destination.name() == "work" { 0 } else { 3 };
                Ok(OpenDestination {
                    label: destination.label(),
                    ..destination_at(&pinboard, &stored[..held])
                })
            }
        };
        let github = answer.server().await;
        let github_pass = |_| {
            let stars_only = GitHubConfig::stars_only();
            let client = GitHubClient::with_base_url("tok".into(), stars_only, github.uri());
            CleanupPass::GitHub(GitHubCleanup::with_client(client, NO_DATING, &config))
        };
        let cleanups = [
            SourceCleanup {
                label: "reddit[alice]".into(),
                hook: HookOnce::new(None),
                passes: destinations.iter().map(|_| reddit_pass(&sources)).collect(),
            },
            SourceCleanup {
                label: "github[work]".into(),
                hook: HookOnce::new(Some(FAILING_HOOK.into())),
                passes: destinations.iter().map(github_pass).collect(),
            },
        ];
        let run = clean_up_all(
            &destinations,
            open,
            &cleanups,
            AllRun::default(),
            state.mode(),
            Some(true),
        );
        let run = Box::pin(crate::http::recording_waits(run));
        let ((_, _), logs) = crate::test_support::capturing_logs(run).await;

        let messages = by_account(&logs, &[]);
        let (named, wanted) = match state {
            Linkding::Works => (
                "linkding[home]: reddit[alice]",
                "done: updated 1 bookmark(s)",
            ),
            Linkding::RefusesWrites => (
                "linkding[home]: reddit[alice]",
                "cleaning up: 1 bookmark(s) failed to write",
            ),
            Linkding::IsDown => ("linkding[home]", "listing its bookmarks: "),
            Linkding::IsPreviewed => (
                "linkding[home]: reddit[alice]",
                "[dry-run] scanning 1 reddit bookmark(s)",
            ),
        };
        assert_says(&messages, named, wanted);
        assert_says(
            &messages,
            "pinboard",
            &format!("the account holds {post} more"),
        );
        let empty = "scanning 0 reddit bookmark(s)";
        let empty = match state.mode() {
            WriteMode::Live => empty.to_owned(),
            WriteMode::DryRun => format!("[dry-run] {empty}"),
        };
        assert_says(&messages, "pinboard[work]: reddit[alice]", &empty);
        let error = match answer {
            GitHubAnswer::IsDown => format!("looking up bookmark {repo}: "),
            GitHubAnswer::LimitsTheRate | GitHubAnswer::RefusesTheToken => {
                format!("cleaning up: {}", answer.error("repo"))
            }
        };
        assert_says(&messages, "pinboard: github[work]", &error);
        answer.assert_hook_named(&messages, "github[work]");
    }
}

/// A repo GitHub refuses is asked about once, and said to be left as it is on each
/// destination that holds it.
#[tokio::test]
async fn a_refused_lookup_is_logged_for_each_destination() {
    let github = MockServer::start().await;
    let blocked = r#"{"message":"Repository access blocked","block":{"reason":"dmca"}}"#;
    for (at, status) in [
        ("/repos/o/blocked", 451),
        ("/gists/aa5a315d61ae9438b18d", 403),
    ] {
        Mock::given(path(at))
            .respond_with(ResponseTemplate::new(status).set_body_string(blocked))
            .expect(1)
            .mount(&github)
            .await;
    }
    Mock::given(path("/gists/starred"))
        .respond_with(ResponseTemplate::new(200).set_body_string("[]"))
        .mount(&github)
        .await;
    let config = Config::parse("[[pinboard]]\nname = \"a\"\n[[pinboard]]\nname = \"b\"\n").unwrap();
    let destinations = Destination::all(&config);
    let lookups = Lookups::default();
    let pass = || {
        let client = GitHubClient::with_base_url("t".into(), GitHubConfig::default(), github.uri());
        CleanupPass::GitHub(GitHubCleanup::with_client(
            client.sharing(&lookups),
            NO_DATING,
            &config,
        ))
    };
    let cleanup = SourceCleanup {
        label: "github".into(),
        hook: HookOnce::new(None),
        passes: vec![pass(), pass()],
    };
    let (a, b) = (accepting_pinboard().await, accepting_pinboard().await);
    let stored = [
        stored_at("https://github.com/o/blocked"),
        stored_at("https://github.com/o/blocked/"),
        stored_at("https://gist.github.com/o/aa5a315d61ae9438b18d"),
    ];
    let open = opening(&a, &b, &stored);

    let run = run_cleanup_source(&destinations, open, &cleanup, WriteMode::Live, Some(true));
    let (result, logs) = crate::test_support::capturing_logs(Box::pin(run)).await;

    result.unwrap();
    let refusals: Vec<_> = logs
        .iter()
        .filter(|line| line.contains("blocked by"))
        .collect();
    let wanted = ["a", "b"].map(|name| {
        [
            format!(
                "WARN pinboard[{name}]: github: repo o/blocked is blocked by GitHub (451); \
                 keeping its stored title, notes and tags"
            ),
            format!(
                "WARN pinboard[{name}]: github: gist aa5a315d61ae9438b18d is blocked by GitHub \
                 (403); keeping its stored URL, title, notes and tags"
            ),
        ]
    });
    assert_eq!(
        refusals,
        wanted.iter().flatten().collect::<Vec<_>>(),
        "{logs:#?}"
    );
}

/// `backup` and `doctor` read each account, whose lines and secrets' warnings name it.
#[tokio::test]
async fn every_line_of_a_backup_and_a_doctor_run_names_its_account() {
    use crate::linkding::fake::{Fake, Fault};
    use crate::test_support::{capturing_logs, capturing_stdout};

    let linkding = Fake::holding(Vec::new()).await;
    linkding.fail(Fault::unmade("GET", usize::MAX));
    let config = Config::parse(&format!(
        "[[pinboard]]\nname = \"work\"\ntoken_env = \"TOKEN_OF_WORK\"\n\
         [[linkding]]\nname = \"home\"\nurl = \"{}\"\ntoken = \"t\"\n\
         [[linkding]]\nname = \"away\"\nurl = \"http://127.0.0.1:1\"\ntoken_env = \"TOKEN_OF_AWAY\"\n\
         [[github]]\ntoken_env = \"FIRST_TOKEN\"\n\
         [[github]]\nname = \"work\"\ntoken_env = \"SECOND_TOKEN\"\n",
        linkding.server.uri()
    ))
    .unwrap();
    let unset = |messages: &Messages<'_>| {
        for (named, setting) in [
            ("pinboard[work]", "a `[[pinboard]]` entry's"),
            ("linkding[away]", "a `[[linkding]]` entry's"),
            ("github", "the config's"),
            ("github[work]", "the config's"),
        ] {
            let wanted = format!("the variable that {setting} `token_env` names is not set");
            assert_says(messages, named, &wanted);
        }
    };

    let doctor = crate::http::recording_waits(crate::doctor::run_doctor(&config));
    let doctor = Box::pin(capturing_stdout(doctor));
    let (((result, _), printed), logs) = capturing_logs(doctor).await;
    assert_eq!(result.unwrap_err().to_string(), "5 check(s) failed");
    for label in DESTINATIONS
        .iter()
        .skip(1)
        .chain(&["github", "github[work]"])
    {
        assert!(printed.contains(&format!("✗ {label} — ")), "{printed}");
    }
    let messages = by_account(&logs, &[]);
    unset(&messages);
    assert_says(&messages, "linkding[home]", "127.0.0.1 answered");

    let all_plan = || {
        let all = BackupCmd {
            all: true,
            dry_run: false,
            out: crate::cli::OutFlag::default(),
            target: None,
        };
        build_backup_plan(all, &config).unwrap()
    };
    let (_, logs) = capturing_logs(async { all_plan() }).await;
    let messages = by_account(&logs, &[]);
    unset(&messages);
    let left_out = "NOT in this `backup --all` snapshot";
    assert_says(&messages, "pinboard[work]", left_out);
    assert_says(&messages, "linkding[away]", left_out);

    for answer in GitHubAnswer::ALL {
        let (first, second) = (github_with_stars(1..=1).await, answer.server().await);
        let source_job = |job: SyncJob, stem: &str| BackupJob {
            client: BackupClient::Source(Box::new(job.client)),
            stem: stem.into(),
            label: job.label,
            hook: job.hook,
            user_doubt: None,
        };
        let mut plan = all_plan();
        plan.jobs.extend([
            source_job(stars_job(&first, &config), "first"),
            source_job(second_job(&second, &config), "second"),
        ]);
        plan.skipped
            .retain(|target| target.label == "pinboard[work]");
        let scratch = crate::test_support::scratch_dir("backup-names");
        let dir = scratch.path().join("snapshot");
        let run = back_up(plan.jobs, plan.skipped, &dir, WriteMode::Live);
        let run = Box::pin(crate::http::recording_waits(run));
        let ((result, _), logs) = capturing_logs(run).await;

        assert_eq!(
            result.unwrap_err().to_string(),
            "3 account(s) failed (pinboard[work], linkding[home], github[work])"
        );
        let messages = by_account(&logs, &["backed up 4 file(s)"]);
        for (named, wanted) in [
            ("pinboard[work]", "was skipped: missing Pinboard token"),
            ("linkding[home]", "backing up: "),
            ("github", "backing up"),
            ("github", "127.0.0.1 answered"),
            ("github[work]", "127.0.0.1 answered"),
        ] {
            assert_says(&messages, named, wanted);
        }
        let error = format!("backing up: {}", answer.error("starred repos"));
        assert_says(&messages, "github[work]", &error);
        answer.assert_hook_named(&messages, "github[work]");
    }
}

/// `-vvv` shows what every dependency logs too, some of it from work they do on their own.
#[tokio::test]
async fn no_dependency_logs_a_secret_or_a_query() {
    use crate::linkding::fake::Fake;

    let (github, pinboard) = (github_with_stars(1..=1).await, accepting_pinboard().await);
    let linkding = Fake::holding(Vec::new()).await;
    let reddit = MockServer::start().await;
    Mock::given(header("cookie", "reddit_session=REDDITSECRET"))
        .and(path("/user/psophis/saved.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": { "after": null, "children": [
                { "kind": "t3", "data": { "name": "t3_1", "subreddit": "rust", "title": "1",
                  "permalink": "/r/rust/comments/1/x/", "author": "alice" } }
            ] }
        })))
        .expect(1)
        .mount(&reddit)
        .await;
    let config = Config::parse(&format!(
        "[[pinboard]]\n[[linkding]]\nurl = \"{}\"\ntoken = \"LINKDINGSECRET\"\n",
        linkding.server.uri()
    ))
    .unwrap();
    let destinations = Destination::all(&config);
    let open = async |destination: &Destination| match destination {
        Destination::Linkding { .. } => destination.open(TokenFlag::NotTaken).await,
        Destination::Pinboard { .. } => {
            let token = "user:PINBOARDSECRET".to_owned();
            let client = PinboardClient::with_base_url(token, pinboard.uri())?;
            Ok(OpenDestination {
                client: DestinationClient::Pinboard(client),
                ..open_destination(&[])
            })
        }
    };
    let jobs = vec![
        stars_job(&github, &config),
        reddit_job(&reddit, "REDDITSECRET", &config),
    ];
    let run = sync_to(
        &destinations,
        open,
        jobs,
        AllRun::default(),
        WriteMode::Live,
    );
    let run = Box::pin(crate::http::recording_waits(run));
    let (_, logs) = crate::test_support::capturing_all_logs(run).await;

    let connections = logs
        .iter()
        .filter(|line| line.contains("starting new connection"));
    assert!(connections.count() >= 4, "{logs:#?}");
    for line in &logs {
        for leak in ["SECRET", "auth_token", "?"] {
            assert!(!line.contains(leak), "{line}");
        }
    }
}

/// A run killed at any point must not leave the last run's claim to a complete snapshot.
#[tokio::test]
async fn a_backup_takes_back_the_last_manifests_claim_before_it_fetches() {
    let github = MockServer::start().await;
    let scratch = crate::test_support::scratch_dir("backup-claim");
    let manifest = scratch.path().join("manifest.json");
    let claims = Arc::new(Mutex::new(Vec::new()));
    let (seen, read_during_fetch) = (Arc::clone(&claims), manifest.clone());
    Mock::given(method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            let is_claimed = read_during_fetch.exists()
                && std::fs::read_to_string(&read_during_fetch)
                    .unwrap()
                    .contains("\"complete\": true");
            seen.lock().unwrap().push(is_claimed);
            ResponseTemplate::new(200).set_body_json(serde_json::json!([]))
        })
        .mount(&github)
        .await;
    let config = Config::default();
    let backup = async || {
        let job = stars_job(&github, &config);
        let job = BackupJob {
            client: BackupClient::Source(Box::new(job.client)),
            stem: "github-default".into(),
            label: job.label,
            hook: None,
            user_doubt: None,
        };
        back_up(vec![job], Vec::new(), scratch.path(), WriteMode::Live)
            .await
            .unwrap();
        std::fs::read_to_string(&manifest).unwrap()
    };

    assert!(backup().await.contains("\"complete\": true"));
    assert!(backup().await.contains("\"complete\": true"));
    assert_eq!(*claims.lock().unwrap(), [false, false]);
}
