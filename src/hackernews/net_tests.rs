use super::algolia::{ALGOLIA_CHUNK_PAUSE, ITEM_BATCH};
use super::favorites::{FavoritesStream, MAX_FAVORITES_PAGES};
use super::*;
use crate::backup::RawKind;
use crate::source::Halt;
use crate::test_support::{
    ROUND_TRIP_DATINGS, assert_cleanup_changes_nothing, capturing_logs, strings, synced_account,
    warnings,
};
use serde_json::json;
use std::future::Future;
use std::time::Duration;
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn fetch_scrapes_favorites_then_reads_items() {
    let hn = MockServer::start().await;
    // The `comments`-absent matcher keeps this from serving the comments page too.
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .and(query_param("id", "psophis"))
        .and(query_param_is_missing("comments"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"<table><tr class="athing" id="42"><td>x</td></tr></table>"#),
        )
        .mount(&hn)
        .await;
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .and(query_param("comments", "t"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(
                r#"<table><tr class="athing comtr" id="9"><td>c</td></tr></table>"#,
            ),
        )
        .mount(&hn)
        .await;

    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": [
                { "objectID": "42", "title": "Cool", "url": "https://example.com/x",
                  "author": "alice", "_tags": ["story", "author_alice", "story_42"] },
                { "objectID": "9", "comment_text": "hi", "author": "carol",
                  "_tags": ["comment", "author_carol", "story_8"] }
            ]
        })))
        .expect(1) // a single batched query, not one per item
        .mount(&algolia)
        .await;

    let client = hackernews_client(hn.uri(), algolia.uri());
    let drafts = crate::http::recording_waits(client.fetch())
        .await
        .0
        .unwrap();
    assert_eq!(drafts.len(), 2);
    assert_eq!(drafts[0].bookmark.url.as_str(), "https://example.com/x");
    assert_eq!(
        drafts[1].bookmark.url.as_str(),
        "https://news.ycombinator.com/item?id=9"
    );
    let tags = &drafts[1].bookmark.tags;
    assert!(tags.has("hackernews-comment"), "{tags:?}");
}

#[tokio::test]
async fn fetch_errors_when_favorites_markup_breaks() {
    // A page whose favorites structure is gone must fail rather than import nothing.
    let hn = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .and(query_param_is_missing("comments"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"<html op="favorites"><body><table id="hnmain"></table></body></html>"#,
        ))
        .mount(&hn)
        .await;
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .and(query_param("comments", "t"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"<html op="news"><body><div>Site moved.</div></body></html>"#),
        )
        .mount(&hn)
        .await;

    let client = hackernews_client(hn.uri(), UNUSED.into());
    let err = crate::http::recording_waits(client.fetch())
        .await
        .0
        .unwrap_err();
    let SourceError::Other(err) = err else {
        panic!("expected Other, got {err:?}");
    };
    assert!(
        err.to_string().contains("favorites-comments for 'psophis'"),
        "the error names the page whose markup broke: {err:#}"
    );
}

#[tokio::test]
async fn fetch_succeeds_on_genuinely_empty_favorites() {
    // Both pages are empty but carry the favorites marker.
    let hn = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"<html op="favorites"><body><table id="hnmain"></table></body></html>"#,
        ))
        .mount(&hn)
        .await;

    let client = hackernews_client(hn.uri(), UNUSED.into());
    let drafts = crate::http::recording_waits(client.fetch())
        .await
        .0
        .unwrap();
    assert!(drafts.is_empty(), "{drafts:?}");
}

#[tokio::test]
async fn an_item_whose_id_cannot_be_read_is_warned_about() {
    let algolia = MockServer::start().await;
    Mock::given(path("/api/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": [{ "objectID": "x42" }, { "objectID": "43" }]
        })))
        .mount(&algolia)
        .await;
    let client = algolia::AlgoliaClient::with_base_url(algolia.uri());
    let ids = [HackerNewsItemId::from(42), HackerNewsItemId::from(43)];
    let mut sink = RawSink::disabled();

    let (items, logs) = capturing_logs(client.fetch_items(&ids, &mut sink)).await;

    let found: Vec<_> = items.unwrap().into_keys().collect();
    assert_eq!(found, [HackerNewsItemId::from(43)]);
    let warnings = warnings(&logs);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains(r#"objectID "x42""#), "{warnings:?}");
}

/// A scraped row id that isn't a number is dropped before it reaches Algolia's
/// `objectID:` filter, where it could widen the query.
#[tokio::test]
async fn fetch_drops_a_non_numeric_favorite_id() {
    let hn = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .and(query_param_is_missing("comments"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"<html op="favorites"><body><table>
                 <tr class="athing" id="42"><td>x</td></tr>
                 <tr class="athing" id="1 OR author:x"><td>y</td></tr>
               </table></body></html>"#,
        ))
        .mount(&hn)
        .await;
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .and(query_param("comments", "t"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"<html op="favorites"><body><table id="hnmain"></table></body></html>"#,
        ))
        .mount(&hn)
        .await;
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .and(query_param("filters", "objectID:42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": [{ "objectID": "42", "title": "Cool", "url": "https://example.com/x",
                       "_tags": ["story", "story_42"] }]
        })))
        .expect(1)
        .mount(&algolia)
        .await;

    let client = hackernews_client(hn.uri(), algolia.uri());
    let ((drafts, _), logs) =
        crate::test_support::capturing_logs(Box::pin(crate::http::recording_waits(client.fetch())))
            .await;
    let drafts = drafts.unwrap();
    assert_eq!(drafts.len(), 1, "{drafts:?}");
    assert_eq!(drafts[0].bookmark.url.as_str(), "https://example.com/x");
    let warned = crate::test_support::warnings(&logs);
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(
        warned[0].contains(r#"non-numeric id "1 OR author:x""#),
        "{warned:?}"
    );
}

/// A page of rows none of which has a numeric id is changed markup, not an empty page.
#[tokio::test]
async fn fetch_errors_when_no_favorite_id_is_numeric() {
    let hn = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"<html op="favorites"><body><table>
                 <tr class="athing" id="item-42"><td>x</td></tr>
               </table></body></html>"#,
        ))
        .mount(&hn)
        .await;

    let client = hackernews_client(hn.uri(), UNUSED.into());
    let err = crate::http::recording_waits(client.fetch())
        .await
        .0
        .unwrap_err();
    let SourceError::Other(err) = err else {
        panic!("expected Other, got {err:?}");
    };
    assert!(
        err.to_string().contains("had no numeric item ids"),
        "{err:#}"
    );
}

/// A client reading favorites from `hn` and items from `algolia`, as `psophis`.
fn hackernews_client(hn: String, algolia: String) -> HackerNewsClient {
    HackerNewsClient::with_base_urls("psophis".into(), HackerNewsConfig::default(), hn, algolia)
}

/// A base URL for the half of a client a test never reaches.
const UNUSED: &str = "http://unused.invalid";

fn favorites_page(ids: &[u64], more: Option<&str>) -> ResponseTemplate {
    let rows: String = ids
        .iter()
        .map(|id| format!(r#"<tr class="athing" id="{id}"><td>x</td></tr>"#))
        .collect();
    let more = more
        .map(|href| format!(r#"<tr><td><a class="morelink" href="{href}">More</a></td></tr>"#))
        .unwrap_or_default();
    ResponseTemplate::new(200).set_body_string(format!(
        r#"<html op="favorites"><body><table>{rows}{more}</table></body></html>"#
    ))
}

/// Mounts two favorites streams of two pages each, expecting each page `hits` times:
/// stories 1, 2 then 3, comments 11 then 12, 13. Every item exists on Algolia; story 2
/// links to the article `https://example.com/two`, the rest are text posts.
async fn two_page_favorites(hn: &MockServer, algolia: &MockServer, hits: [u64; 4]) {
    let streams = [
        (
            false,
            [
                (&[1, 2][..], Some("favorites?id=psophis&amp;p=2")),
                (&[3][..], None),
            ],
        ),
        (
            true,
            [
                (
                    &[11][..],
                    Some("favorites?id=psophis&amp;comments=t&amp;p=2"),
                ),
                (&[12, 13][..], None),
            ],
        ),
    ];
    let mut hits = hits.into_iter();
    for (comments, pages) in streams {
        for (page, (ids, more)) in pages.into_iter().enumerate() {
            let stream = if comments {
                Mock::given(query_param("comments", "t"))
            } else {
                Mock::given(query_param_is_missing("comments"))
            };
            let numbered = match page {
                0 => stream.and(query_param_is_missing("p")),
                _ => stream.and(query_param("p", "2")),
            };
            numbered
                .and(method("GET"))
                .and(path("/favorites"))
                .respond_with(favorites_page(ids, more))
                .expect(hits.next().unwrap())
                .mount(hn)
                .await;
        }
    }
    let hits: Vec<_> = [1, 2, 3, 11, 12, 13]
        .iter()
        .map(|id| {
            let article = (*id == 2).then_some("https://example.com/two");
            json!({ "objectID": id.to_string(), "title": format!("Item {id}"),
                    "url": article, "author": "alice", "_tags": ["story"] })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "hits": hits })))
        .mount(algolia)
        .await;
}

#[tokio::test]
async fn incremental_fetch_stops_each_stream_at_a_synced_page() {
    let (hn, algolia) = (MockServer::start().await, MockServer::start().await);
    two_page_favorites(&hn, &algolia, [1, 0, 1, 1]).await;
    let client = hackernews_client(hn.uri(), algolia.uri());
    let existing: Vec<Bookmark> = [
        ("https://news.ycombinator.com/item?id=1", ""),
        ("https://example.com/two", ""),
        ("https://news.ycombinator.com/item?id=12", ""),
        ("https://news.ycombinator.com/item?id=13", ""),
    ]
    .into_iter()
    .map(|(url, note)| Bookmark {
        note: note.into(),
        ..crate::test_support::stored_at(url)
    })
    .collect();

    let drafts =
        crate::http::recording_waits(client.fetch_incremental(&client.synced_keys(&existing)))
            .await
            .0
            .unwrap();

    let fetched: Vec<String> = drafts.iter().map(|d| d.bookmark.url.to_string()).collect();
    let permalink = |id| format!("https://news.ycombinator.com/item?id={id}");
    assert_eq!(
        fetched,
        [
            permalink(1),
            "https://example.com/two".into(),
            permalink(11),
            permalink(12),
            permalink(13),
        ],
        "stories stop after page 1, whose article story was saved by hand; comments \
         page 1 has a new favorite, so page 2 is read"
    );
}

#[tokio::test]
async fn incremental_fetch_reads_every_page_when_nothing_is_synced() {
    let (hn, algolia) = (MockServer::start().await, MockServer::start().await);
    two_page_favorites(&hn, &algolia, [1, 1, 1, 1]).await;
    let client = hackernews_client(hn.uri(), algolia.uri());

    let (drafts, waits) =
        crate::http::recording_waits(client.fetch_incremental(&HashSet::new())).await;

    assert_eq!(drafts.unwrap().len(), 6);
    assert_eq!(
        waits, [FAVORITES_PAGE_PAUSE; 3],
        "one pause before each of the three pages after the first, none after the last"
    );
}

#[tokio::test]
async fn backup_reads_every_favorites_page() {
    let (hn, algolia) = (MockServer::start().await, MockServer::start().await);
    two_page_favorites(&hn, &algolia, [1, 1, 1, 1]).await;
    let client = hackernews_client(hn.uri(), algolia.uri());

    let dump = crate::http::recording_waits(client.dump()).await.0.unwrap();

    let pages = |stream: &str| dump.raw.iter().filter(|p| p.stream == stream).count();
    assert_eq!(pages("favorites"), 2);
    assert_eq!(pages("favorites-comments"), 2);
    assert_eq!(pages(""), 1, "one batched Algolia lookup, not one per page");
}

#[tokio::test]
async fn a_favorites_429_without_retry_after_is_not_retried() {
    let hn = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .respond_with(ResponseTemplate::new(429))
        .expect(1)
        .mount(&hn)
        .await;

    let err = hackernews_client(hn.uri(), UNUSED.into())
        .fetch()
        .await
        .unwrap_err();

    let SourceError::Halted(Halt::RateLimited(message)) = err else {
        panic!("expected RateLimited, got {err:?}");
    };
    assert!(
        message.starts_with("Hacker News rate limit hit: favorites for"),
        "{message}"
    );
    assert!(message.contains("429"), "{message}");
}

#[tokio::test]
async fn a_favorites_429_with_a_long_retry_after_is_not_retried() {
    let hn = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "3600"))
        .expect(1)
        .mount(&hn)
        .await;

    let err = hackernews_client(hn.uri(), UNUSED.into())
        .fetch()
        .await
        .unwrap_err();

    let SourceError::Halted(Halt::RateLimited(message)) = err else {
        panic!("expected RateLimited, got {err:?}");
    };
    assert!(message.contains("Retry-After: 3600"), "{message}");
}

#[tokio::test]
async fn a_favorites_429_with_a_short_retry_after_is_retried_once() {
    let hn = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .and(query_param_is_missing("comments"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "30"))
        .up_to_n_times(1)
        .expect(1)
        .mount(&hn)
        .await;
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"<html op="favorites"><body><table id="hnmain"></table></body></html>"#,
        ))
        .expect(2)
        .mount(&hn)
        .await;

    let (drafts, waits) =
        crate::http::recording_waits(hackernews_client(hn.uri(), UNUSED.into()).fetch()).await;

    let drafts = drafts.unwrap();
    assert!(drafts.is_empty(), "{drafts:?}");
    assert_eq!(
        waits,
        [Duration::from_secs(30), FAVORITES_PAGE_PAUSE],
        "the retry waits out the Retry-After, not the linear backoff, then pauses once \
         before the comments page, and not after it"
    );
}

#[tokio::test]
async fn a_second_favorites_429_stops_the_fetch() {
    let hn = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "1"))
        .expect(2)
        .mount(&hn)
        .await;

    let (result, waits) =
        crate::http::recording_waits(hackernews_client(hn.uri(), UNUSED.into()).fetch()).await;

    let err = result.unwrap_err();
    assert!(
        matches!(err, SourceError::Halted(Halt::RateLimited(_))),
        "got {err:?}"
    );
    assert_eq!(waits, [Duration::from_secs(1)]);
}

#[tokio::test]
async fn collect_ids_stops_at_the_page_cap() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::{Request, Respond};

    // Every page advertises a fresh "More" link, so only the page cap can stop
    // the walk. `recording_waits` skips the inter-page pauses.
    struct PagingFavorites {
        hits: Arc<AtomicUsize>,
    }
    impl Respond for PagingFavorites {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let n = self.hits.fetch_add(1, Ordering::SeqCst);
            let body = format!(
                r#"<html op="favorites"><table>
                         <tr class="athing" id="{n}"><td>x</td></tr>
                         <tr><td><a class="morelink" href="favorites?id=u&amp;p={next}">More</a></td></tr>
                       </table></html>"#,
                next = n + 2,
            );
            ResponseTemplate::new(200).set_body_string(body)
        }
    }

    let hits = Arc::new(AtomicUsize::new(0));
    let hn = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .respond_with(PagingFavorites {
            hits: Arc::clone(&hits),
        })
        .mount(&hn)
        .await;

    let client = HackerNewsClient::with_base_urls(
        "u".into(),
        HackerNewsConfig::default(),
        hn.uri(),
        UNUSED.into(),
    );
    let read = crate::http::recording_waits(client.collect_ids(
        FavoritesStream::Stories,
        None,
        &mut RawSink::disabled(),
    ))
    .await
    .0
    .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), MAX_FAVORITES_PAGES);
    assert_eq!(read.ids.len(), MAX_FAVORITES_PAGES);
}

#[tokio::test]
async fn fetch_items_pauses_only_between_algolia_chunks() {
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "hits": [] })))
        .expect(2)
        .mount(&algolia)
        .await;
    let client = HackerNewsClient::with_base_urls(
        "u".into(),
        HackerNewsConfig::default(),
        UNUSED.into(),
        algolia.uri(),
    );
    let ids: Vec<HackerNewsItemId> = (0..=u64::try_from(ITEM_BATCH).unwrap())
        .map(HackerNewsItemId::from)
        .collect();

    let (items, waits) =
        crate::http::recording_waits(client.algolia.fetch_items(&ids, &mut RawSink::disabled()))
            .await;

    let items = items.unwrap();
    assert!(items.is_empty(), "{items:?}");
    assert_eq!(waits, [ALGOLIA_CHUNK_PAUSE]);
}

#[tokio::test]
async fn dump_captures_both_scraped_pages_and_the_algolia_response() {
    let hn = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .and(query_param_is_missing("comments"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(
                r#"<table><tr class="athing" id="42"><td>story</td></tr></table>"#,
            ),
        )
        .mount(&hn)
        .await;
    Mock::given(method("GET"))
        .and(path("/favorites"))
        .and(query_param("comments", "t"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"<table><tr class="athing comtr" id="9"><td>comment</td></tr></table>"#,
        ))
        .mount(&hn)
        .await;

    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": [
                { "objectID": "42", "title": "Cool", "url": "https://example.com/x",
                  "author": "alice", "_tags": ["story", "author_alice", "story_42"],
                  // `HackerNewsItem` keeps none of these.
                  "points": 271, "num_comments": 88 },
                { "objectID": "9", "comment_text": "hi", "author": "carol",
                  "_tags": ["comment", "author_carol", "story_8"] }
            ]
        })))
        .mount(&algolia)
        .await;

    let client = hackernews_client(hn.uri(), algolia.uri());
    let dump = crate::http::recording_waits(client.dump()).await.0.unwrap();

    let by_stream = |s: &str| -> Vec<&crate::backup::RawPage> {
        dump.raw.iter().filter(|p| p.stream == s).collect()
    };
    assert_eq!(by_stream("favorites").len(), 1);
    assert_eq!(by_stream("favorites-comments").len(), 1);
    assert_eq!(by_stream("").len(), 1);
    let favorites = &by_stream("favorites")[0].body;
    assert!(favorites.contains(r#"id="42""#), "{favorites}");
    assert_eq!(by_stream("favorites")[0].kind, RawKind::Html);

    // The Algolia fields the typed item drops are still in the captured body.
    let raw: serde_json::Value = serde_json::from_str(&by_stream("")[0].body).unwrap();
    assert_eq!(raw["hits"][0]["points"], 271);
    assert_eq!(raw["hits"][0]["num_comments"], 88);

    // Each stream becomes its own file; only the HTML ones are non-JSON.
    let files = crate::backup::layout("hackernews-psophis", &dump).unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "raw/hackernews-psophis.json",
            "raw/hackernews-psophis-favorites.html",
            "raw/hackernews-psophis-favorites-comments.html",
            "normalized/hackernews-psophis.json",
        ]
    );

    let scratch = crate::test_support::scratch_dir("hn-backup-e2e");
    let dir = scratch.path();
    crate::http::recording_waits(crate::backup::run_job(
        &client,
        "hackernews-psophis",
        dir,
        crate::bookmark::WriteMode::Live,
    ))
    .await
    .0
    .unwrap();

    let raw_json = std::fs::read_to_string(dir.join("raw/hackernews-psophis.json")).unwrap();
    let raw: serde_json::Value = serde_json::from_str(&raw_json).unwrap();
    assert_eq!(
        raw[0]["hits"][0]["points"], 271,
        "a dropped Algolia field survives all the way to disk"
    );

    let normalized =
        std::fs::read_to_string(dir.join("normalized/hackernews-psophis.json")).unwrap();
    let records: serde_json::Value = serde_json::from_str(&normalized).unwrap();
    assert_eq!(records[0]["title"], "Cool");
    assert!(records[0]["dedup_key"].is_string());

    let html = std::fs::read_to_string(dir.join("raw/hackernews-psophis-favorites.html")).unwrap();
    assert!(html.contains(r#"id="42""#), "{html:?}");
}

async fn algolia_answering_with_a_long_error_page() -> (MockServer, AlgoliaClient) {
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .respond_with(
            ResponseTemplate::new(400).set_body_string(crate::test_support::long_error_page()),
        )
        .mount(&algolia)
        .await;
    let client = AlgoliaClient::build(algolia.uri()).unwrap();
    (algolia, client)
}

#[tokio::test]
async fn algolia_item_error_quotes_a_capped_one_line_excerpt() {
    let (_algolia, client) = algolia_answering_with_a_long_error_page().await;
    let err = client
        .fetch_items(&[HackerNewsItemId::from(1)], &mut RawSink::disabled())
        .await
        .unwrap_err();
    crate::test_support::assert_quotes_capped_excerpt(
        &err.to_string(),
        "Algolia returned 400 Bad Request",
    );
}

#[tokio::test]
async fn algolia_url_search_error_quotes_a_capped_one_line_excerpt() {
    let (_algolia, client) = algolia_answering_with_a_long_error_page().await;
    let err = client
        .search_by_url(&Url::parse("https://example.com/a").unwrap())
        .await
        .unwrap_err();
    crate::test_support::assert_quotes_capped_excerpt(
        &err.to_string(),
        "Algolia's URL search returned 400 Bad Request",
    );
}

#[tokio::test]
async fn a_story_linking_github_is_not_re_added_after_cleanup_github_canonicalizes_it() {
    use crate::github::{GitHubClient, GitHubConfig};
    use crate::test_support::{FakePinboard, NO_DATING, replay};

    let github = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/Owner/Repo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "full_name": "Owner/Repo",
            "html_url": "https://github.com/Owner/Repo"
        })))
        .mount(&github)
        .await;

    let client = HackerNewsClient::new("u".into(), HackerNewsConfig::default()).unwrap();
    let drafts = [client.story_draft("https://www.github.com/Owner/Repo.git")];
    let synced = client.sync_once(&drafts, &[]).await;
    assert_eq!(synced.len(), 1);

    let pinboard = FakePinboard {
        all: synced.clone(),
        ..Default::default()
    };
    let github_client =
        GitHubClient::with_base_url("tok".into(), GitHubConfig::default(), github.uri());
    crate::github::cleanup::run(&pinboard.cleanup_store(), &github_client, NO_DATING, &[])
        .await
        .unwrap();
    let cleaned = replay(&synced, &pinboard.ops.borrow());
    assert_eq!(cleaned[0].url.as_str(), "https://github.com/Owner/Repo");

    assert_eq!(client.sync_once(&drafts, &cleaned).await, cleaned);
}

#[tokio::test]
async fn a_favorites_page_cut_off_mid_body_is_a_read_error() {
    let hn = crate::test_support::truncated_body_server(
        "200 OK",
        "text/html",
        r#"<table><tr class="athing" id="42"><td>x</td></tr>"#,
    );
    let client = hackernews_client(hn, UNUSED.into());
    let err = crate::http::recording_waits(client.fetch())
        .await
        .0
        .unwrap_err();
    let SourceError::Other(error) = &err else {
        panic!("a cut-off body is a transient failure: {err:?}");
    };
    let message = format!("{error:#}");
    assert!(
        message.starts_with("reading favorites page 1: "),
        "{message}"
    );
}

/// Answers an Algolia `objectID:<id> OR ...` item search with the hits of its pool the
/// filter names, as Algolia does, and with a 400 when it names one the pool lacks, so a
/// test can't pass on lookups that found nothing.
struct AlgoliaAnswers(Vec<serde_json::Value>);

impl wiremock::Respond for AlgoliaAnswers {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let filters: String = request
            .url
            .query_pairs()
            .find(|(key, _)| key == "filters")
            .map(|(_, filters)| filters.into_owned())
            .unwrap_or_default();
        let asked: Vec<&str> = filters
            .split(" OR ")
            .filter_map(|clause| clause.strip_prefix("objectID:"))
            .collect();
        let hits: Vec<&serde_json::Value> = self
            .0
            .iter()
            .filter(|hit| {
                hit["objectID"]
                    .as_str()
                    .is_some_and(|id| asked.contains(&id))
            })
            .collect();
        if hits.len() < asked.len() {
            return ResponseTemplate::new(400);
        }
        ResponseTemplate::new(200).set_body_json(json!({ "hits": hits }))
    }
}

/// `psophis`'s favorites on Algolia: a Show HN story linking an article, an Ask HN text
/// post and a comment. Those made at `recent` fall within the default 30-day dating cap,
/// the one at `stale` long before it. `cleanup hackernews` reshapes only bookmarks still
/// at an HN item URL, so the story is there to show it leaves one at its article alone.
fn round_trip_favorites(recent: i64, stale: i64) -> Vec<serde_json::Value> {
    vec![
        json!({ "objectID": "101", "title": "Show HN: A   thing &amp; more",
                "url": "https://example.com/thing", "author": "alice",
                "_tags": ["story", "author_alice", "story_101", "show_hn"],
                "created_at_i": recent }),
        json!({ "objectID": "102", "title": "Ask HN: How do you back up?", "url": null,
                "story_text": "<p>I use <i>rsync</i>.<p>And you?",
                "author": "bob", "_tags": ["story", "author_bob", "story_102", "ask_hn"],
                "created_at_i": stale }),
        json!({ "objectID": "201",
                "comment_text": "Great <a href=\"https://x.example/\">point</a>.",
                "author": "carol", "_tags": ["comment", "author_carol", "story_100"],
                "created_at_i": recent }),
    ]
}

/// The defaults, and a config that adds a base tag, renames the author tag and turns off
/// the comment and special-type tags.
fn round_trip_configs() -> [HackerNewsConfig; 2] {
    let custom = HackerNewsConfig {
        tags: strings(&["hackernews", "saved"]),
        comment: String::new(),
        author_prefix: "by:".into(),
        special_prefix: String::new(),
        ..HackerNewsConfig::default()
    };
    [HackerNewsConfig::default(), custom]
}

#[tokio::test]
async fn cleanup_leaves_what_sync_wrote_as_it_is() {
    use super::cleanup::{HackerNewsCleanupOpts, run};

    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let favorites = round_trip_favorites(now - 2 * 86_400, 1_600_000_000);
    for config in round_trip_configs() {
        for dates in ROUND_TRIP_DATINGS {
            let (hn, algolia) = (MockServer::start().await, MockServer::start().await);
            Mock::given(method("GET"))
                .and(path("/favorites"))
                .and(query_param_is_missing("comments"))
                .respond_with(favorites_page(&[101, 102], None))
                .expect(1)
                .mount(&hn)
                .await;
            Mock::given(method("GET"))
                .and(path("/favorites"))
                .and(query_param("comments", "t"))
                .respond_with(favorites_page(&[201], None))
                .expect(1)
                .mount(&hn)
                .await;
            Mock::given(method("GET"))
                .and(path("/api/v1/search"))
                .respond_with(AlgoliaAnswers(favorites.clone()))
                .expect(2)
                .mount(&algolia)
                .await;
            let client = HackerNewsClient::with_base_urls(
                "psophis".into(),
                config.clone(),
                hn.uri(),
                algolia.uri(),
            );

            let account = synced_account(&client, dates).await;
            assert_eq!(account.len(), favorites.len(), "{config:?} {dates:?}");
            let opts = HackerNewsCleanupOpts {
                link_discussions: false,
                dates,
                config: config.clone(),
            };
            let cleanup_client = AlgoliaClient::with_base_url(algolia.uri());
            assert_cleanup_changes_nothing(account, async |store| {
                run(store, &cleanup_client, &opts).await
            })
            .await;
        }
    }
}

/// Stories on one site's pages that differ only in the query are each saved, and none is
/// added again once `cleanup github` has gone over them. The server answers every repo
/// lookup 404, as GitHub does for a page that is no repo's.
#[tokio::test]
async fn stories_linking_github_pages_are_each_saved_and_not_re_added_after_cleanup_github() {
    use crate::github::{GitHubClient, GitHubConfig, cleanup};
    use crate::test_support::{FakePinboard, NO_DATING, replay};

    let server = MockServer::start().await;
    let github = GitHubClient::with_base_url("tok".into(), GitHubConfig::default(), server.uri());
    let client = hackernews_client(UNUSED.into(), UNUSED.into());
    let drafts = [
        "https://www.github.com/O/R.git/?tab=readme-ov-file#readme",
        "https://github.com/topics/rust?l=go&s=stars",
        "https://github.com/topics/rust?l=zig&s=stars",
        "https://github.com/o/r/issues?q=is%3Aopen+label%3Abug",
        "https://github.com/topics/cobol.git",
        "https://github.com/o/r/issues?q=is%3Aclosed",
        "https://github.com/search?q=rust&type=repositories",
        "https://github.com/search?q=zig&type=repositories",
        "https://example.com/paper.cfm?id=1#!page/2",
        "https://example.com/paper.cfm?id=1#!page/3",
    ]
    .map(|article| client.story_draft(article));

    let synced = client.sync_once(&drafts, &[]).await;
    assert_eq!(synced.len(), drafts.len(), "{synced:?}");

    let pinboard = FakePinboard {
        all: synced.clone(),
        ..Default::default()
    };
    cleanup::run(&pinboard.cleanup_store(), &github, NO_DATING, &[])
        .await
        .unwrap();
    let cleaned = replay(&synced, &pinboard.ops.borrow());
    assert_eq!(client.sync_once(&drafts, &cleaned).await, cleaned);
}

/// Two stories pages, 1 and 2 then 3, no comments, and an Algolia that answers with `hits`.
async fn stories_answered_with(hits: serde_json::Value) -> (MockServer, MockServer) {
    let (hn, algolia) = (MockServer::start().await, MockServer::start().await);
    for (stream, ids, more) in [
        (
            Mock::given(query_param_is_missing("comments")).and(query_param_is_missing("p")),
            &[1, 2][..],
            Some("favorites?id=psophis&amp;p=2"),
        ),
        (Mock::given(query_param("p", "2")), &[3][..], None),
        (Mock::given(query_param("comments", "t")), &[][..], None),
    ] {
        stream
            .and(path("/favorites"))
            .respond_with(favorites_page(ids, more))
            .expect(1)
            .mount(&hn)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(hits))
        .mount(&algolia)
        .await;
    (hn, algolia)
}

/// The output of `read` and the warnings it logged, its pauses skipped.
fn with_warnings<T>(read: impl Future<Output = T>) -> impl Future<Output = (T, Vec<String>)> {
    let read = Box::pin(read);
    async move {
        let ((output, _), logs) =
            crate::test_support::capturing_logs(crate::http::recording_waits(read)).await;
        let warnings = crate::test_support::warnings(&logs);
        (output, warnings.into_iter().map(str::to_owned).collect())
    }
}

fn text_post(id: u32) -> serde_json::Value {
    json!({ "objectID": id.to_string(), "title": "T", "author": "a", "_tags": ["story"] })
}

#[tokio::test]
async fn a_favorite_algolia_lacks_is_left_out_with_a_warning() {
    let answer = json!({ "hits": [text_post(1), text_post(3)] });

    let (hn, algolia) = stories_answered_with(answer.clone()).await;
    let client = hackernews_client(hn.uri(), algolia.uri());
    let (drafts, incremental) = with_warnings(client.fetch_incremental(&HashSet::new())).await;
    assert_eq!(drafts.unwrap().len(), 2);

    let (hn, algolia) = stories_answered_with(answer).await;
    let client = hackernews_client(hn.uri(), algolia.uri());
    let (dump, full) = with_warnings(client.dump()).await;
    assert_eq!(dump.unwrap().records.unwrap().len(), 2);

    for (warnings, total) in [(incremental, 2), (full, 3)] {
        let [warning] = warnings.as_slice() else {
            panic!("expected one warning, got {warnings:?}");
        };
        let named = format!("left out 1 of {total} that Algolia has no item for: 2.");
        assert!(warning.contains(&named), "{warning}");
        assert!(warning.contains("--limit all"), "{warning}");
    }
}

/// An outage's empty answer: a page of which nothing came back doesn't end the read, and
/// `sync` writes nothing without failing, as a user whose only favorite was deleted would
/// fail for ever.
#[tokio::test]
async fn algolia_returning_no_favorite_only_warns_in_sync() {
    let (hn, algolia) = stories_answered_with(json!({ "hits": [] })).await;
    let client = hackernews_client(hn.uri(), algolia.uri());
    let (drafts, warnings) = with_warnings(client.fetch_incremental(&HashSet::new())).await;
    let drafts = drafts.unwrap();
    assert!(drafts.is_empty(), "{drafts:?}");
    assert_eq!(warnings.len(), 2, "one a page: {warnings:?}");
}

/// The favorites are still in the scraped pages, so they are kept, but never in place of a
/// good snapshot.
#[tokio::test]
async fn a_backup_with_no_favorite_from_algolia_fails_and_replaces_no_good_one() {
    let back_up = async |hits: serde_json::Value, dir: &std::path::Path| {
        let (hn, algolia) = stories_answered_with(json!({ "hits": hits })).await;
        let client = hackernews_client(hn.uri(), algolia.uri());
        let live = crate::bookmark::WriteMode::Live;
        let job = crate::backup::run_job(&client, "hackernews-psophis", dir, live);
        let (outcome, warnings) = with_warnings(job).await;
        (outcome.unwrap(), warnings)
    };
    let read = |dir: &std::path::Path, half: &str| {
        std::fs::read_to_string(dir.join(half).join("hackernews-psophis.json")).unwrap()
    };
    let assert_fails = |(outcome, warnings): (crate::backup::JobOutcome, Vec<String>)| {
        let failure = outcome.failure.unwrap();
        assert!(failure.contains("returned none"), "{failure}");
        assert!(outcome.written.iter().all(|entry| entry.unusable.is_some()));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    };

    let scratch = crate::test_support::scratch_dir("hn-backup-unanswered");
    let first = scratch.path().join("first");
    assert_fails(back_up(json!([]), &first).await);
    assert_eq!(read(&first, "normalized"), "[]");
    let scraped = first.join("raw/hackernews-psophis-favorites.html");
    assert!(
        std::fs::read_to_string(scraped)
            .unwrap()
            .contains(r#"id="3""#)
    );

    let kept = scratch.path().join("kept");
    let all = json!([text_post(1), text_post(2), text_post(3)]);
    assert!(back_up(all, &kept).await.0.failure.is_none());
    let good = [read(&kept, "raw"), read(&kept, "normalized")];
    assert_fails(back_up(json!([]), &kept).await);
    assert_eq!([read(&kept, "raw"), read(&kept, "normalized")], good);
    assert_eq!(read(&kept, "incomplete/normalized"), "[]");
}

#[tokio::test]
async fn an_algolia_answer_without_hits_is_an_error() {
    let (hn, algolia) = stories_answered_with(json!({ "message": "index moved" })).await;
    // Neither read gets to the second page.
    hn.reset().await;
    Mock::given(path("/favorites"))
        .respond_with(favorites_page(&[1], None))
        .mount(&hn)
        .await;
    let client = hackernews_client(hn.uri(), algolia.uri());
    for read in [
        with_warnings(client.fetch()).await.0,
        with_warnings(client.fetch_incremental(&HashSet::new()))
            .await
            .0,
    ] {
        let error = read.unwrap_err().to_string();
        assert!(error.contains("parsing Algolia's response"), "{error}");
    }
}

/// A favorites walk that ends anywhere but at a last page didn't read them all, so a backup
/// counts it as incomplete. `sync` would never come back for the rest, so it fails.
#[tokio::test]
async fn a_more_link_that_leads_nowhere_new_makes_a_backup_incomplete_and_a_sync_fail() {
    for (more, reason) in [
        ("favorites?id=psophis", "leads back to a page already read"),
        ("https://elsewhere.example/favorites", "can't be followed"),
        ("https://[/favorites", "can't be followed"),
    ] {
        let (hn, algolia) = (MockServer::start().await, MockServer::start().await);
        Mock::given(query_param_is_missing("comments"))
            .and(path("/favorites"))
            .respond_with(favorites_page(&[1], Some(more)))
            .mount(&hn)
            .await;
        Mock::given(query_param("comments", "t"))
            .and(path("/favorites"))
            .respond_with(favorites_page(&[], None))
            .mount(&hn)
            .await;
        Mock::given(path("/api/v1/search"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "hits": [text_post(1)] })),
            )
            .mount(&algolia)
            .await;
        let client = hackernews_client(hn.uri(), algolia.uri());

        for read in [
            with_warnings(client.fetch()).await.0,
            with_warnings(client.fetch_incremental(&HashSet::new()))
                .await
                .0,
        ] {
            let error = read.unwrap_err().to_string();
            assert!(error.contains(reason), "{more}: {error}");
        }
        let (dump, warnings) = with_warnings(client.dump()).await;

        let truncated = dump.unwrap().truncated;
        assert!(
            truncated.as_ref().is_some_and(|why| why.contains(reason)),
            "{more}: {truncated:?}"
        );
        assert_eq!(warnings.len(), 1, "{more}: {warnings:?}");
    }
}
