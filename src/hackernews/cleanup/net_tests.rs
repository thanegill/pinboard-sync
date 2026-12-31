use super::*;
use crate::test_support::{
    capturing_logs, replay, stored_at, strings, tag_list, warnings, FakePinboard, NO_DATING,
};
use serde_json::json;
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn cleanup_merges_a_story_into_a_separately_saved_article() {
    // The story's article is also saved on its own. Pinboard holds one record per URL, so
    // merge rather than overwrite the user's record or leave the item bookmark behind.
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": [
                { "objectID": "42", "title": "Cool", "url": "https://example.com/x",
                  "author": "alice", "_tags": ["story", "author_alice", "story_42"] }
            ]
        })))
        .mount(&algolia)
        .await;

    let stored = |url: &str, title: &str, extended: &str, tags: &str| Bookmark {
        title: title.into(),
        note: extended.into(),
        tags: tags.split_whitespace().map(String::from).collect(),
        timestamp: crate::timefmt::parse_rfc3339("2020-01-01T00:00:00Z"),
        ..stored_at(url)
    };
    let pinboard = FakePinboard {
        all: vec![
            stored(
                "https://news.ycombinator.com/item?id=42",
                "old title",
                "",
                "hackernews",
            ),
            stored(
                "https://example.com/x",
                "My saved article",
                "hand written notes",
                "keepme",
            ),
        ],
        ..Default::default()
    };

    let client = algolia_client(&algolia);
    run(
        &pinboard.cleanup_store(),
        &client,
        &HackerNewsCleanupOpts {
            link_discussions: false,
            dates: NO_DATING,
            config: HackerNewsConfig::default(),
        },
    )
    .await
    .unwrap();

    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    let written = &updated[0];
    assert_eq!(written.url, "https://example.com/x");
    // The resident leads the merge, so the user's own title wins.
    assert_eq!(written.description, "My saved article");
    assert!(
        written.extended.contains("hand written notes"),
        "{written:?}"
    );
    assert!(written.extended.contains("HN Link:"), "{written:?}");
    assert!(written.tags.contains(&"keepme".to_owned()), "{written:?}");
    assert!(
        written.tags.contains(&"hackernews".to_owned()),
        "{written:?}"
    );
    assert_eq!(
        *pinboard.deleted.borrow(),
        strings(&["https://news.ycombinator.com/item?id=42"])
    );
}

#[tokio::test]
async fn cleanup_rewrites_story_url_and_deletes_old() {
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": [
                { "objectID": "42", "title": "Cool", "url": "https://example.com/x",
                  "author": "alice", "_tags": ["story", "author_alice", "story_42"] }
            ]
        })))
        .mount(&algolia)
        .await;

    let pinboard = FakePinboard {
        all: vec![Bookmark {
            title: "old title".into(),
            tags: tag_list(&["hackernews", "mine"]),
            timestamp: crate::timefmt::parse_rfc3339("2020-01-01T00:00:00Z"),
            ..stored_at("https://news.ycombinator.com/item?id=42")
        }],
        ..Default::default()
    };

    let client = algolia_client(&algolia);
    run(
        &pinboard.cleanup_store(),
        &client,
        &HackerNewsCleanupOpts {
            link_discussions: false,
            dates: NO_DATING,
            config: HackerNewsConfig::default(),
        },
    )
    .await
    .unwrap();

    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].url, "https://example.com/x");
    assert_eq!(updated[0].description, "Cool");
    assert!(
        updated[0].tags.contains(&"mine".to_owned()),
        "{:?}",
        updated[0].tags
    );
    assert_eq!(
        pinboard.deleted.borrow().as_slice(),
        &strings(&["https://news.ycombinator.com/item?id=42"])
    );
}

#[tokio::test]
async fn cleanup_preserves_existing_note_on_text_post() {
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": [
                { "objectID": "7", "title": "Ask HN: How?", "story_text": "<p>details</p>",
                  "author": "bob", "_tags": ["story", "author_bob", "story_7"] }
            ]
        })))
        .mount(&algolia)
        .await;

    let stored_note = "my own answer to this question";
    let pinboard = FakePinboard {
        all: vec![Bookmark {
            title: "Ask HN: How?".into(),
            note: stored_note.into(),
            tags: tag_list(&["hackernews"]),
            timestamp: crate::timefmt::parse_rfc3339("2020-01-01T00:00:00Z"),
            ..stored_at("https://news.ycombinator.com/item?id=7")
        }],
        ..Default::default()
    };

    let client = algolia_client(&algolia);
    run(
        &pinboard.cleanup_store(),
        &client,
        &HackerNewsCleanupOpts {
            link_discussions: false,
            dates: NO_DATING,
            config: HackerNewsConfig::default(),
        },
    )
    .await
    .unwrap();

    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    // The tags are added, but the user's note is kept rather than rebuilt.
    assert_eq!(updated[0].url, "https://news.ycombinator.com/item?id=7");
    assert_eq!(updated[0].extended, stored_note);
    assert!(
        updated[0].tags.contains(&"hackernews:ask-hn".to_owned()),
        "{:?}",
        updated[0].tags
    );
    assert!(
        pinboard.deleted.borrow().is_empty(),
        "{:?}",
        pinboard.deleted.borrow()
    );
}

#[tokio::test]
async fn link_discussions_adds_hn_link_to_tagged_article() {
    // The item batch hits the same path, so this matches on the URL search's parameter.
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .and(query_param("restrictSearchableAttributes", "url"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": [
                { "objectID": "99", "url": "https://example.com/x",
                  "_tags": ["story", "author_a", "story_99"] }
            ]
        })))
        .mount(&algolia)
        .await;

    let pinboard = FakePinboard {
        all: vec![Bookmark {
            title: "An article".into(),
            note: "my notes".into(),
            tags: tag_list(&["find-hn", "reading"]),
            timestamp: crate::timefmt::parse_rfc3339("2020-01-01T00:00:00Z"),
            ..stored_at("https://example.com/x")
        }],
        ..Default::default()
    };

    let client = algolia_client(&algolia);
    run(
        &pinboard.cleanup_store(),
        &client,
        &HackerNewsCleanupOpts {
            link_discussions: true,
            dates: NO_DATING,
            config: HackerNewsConfig::default(),
        },
    )
    .await
    .unwrap();

    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].url, "https://example.com/x");
    assert!(
        updated[0].tags.contains(&"hackernews".to_owned()),
        "{:?}",
        updated[0].tags
    );
    assert!(
        !updated[0].tags.contains(&"find-hn".to_owned()),
        "{:?}",
        updated[0].tags
    );
    assert!(
        updated[0].tags.contains(&"reading".to_owned()),
        "{:?}",
        updated[0].tags
    );
    assert!(
        pinboard.deleted.borrow().is_empty(),
        "{:?}",
        pinboard.deleted.borrow()
    );
}

/// Algolia ranks loosely, so its first hit can be a story on another page of the same site.
#[tokio::test]
async fn link_discussions_takes_no_story_on_an_article_with_another_query() {
    let paper = |id: u32| format!("https://papers.ssrn.com/sol3/papers.cfm?abstract_id={id}");
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .and(query_param("restrictSearchableAttributes", "url"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": [
                { "objectID": "98", "url": paper(222), "_tags": ["story"] },
                { "objectID": "99", "url": paper(111), "_tags": ["story"] }
            ]
        })))
        .mount(&algolia)
        .await;
    let tagged = |id: u32| Bookmark {
        tags: tag_list(&["find-hn"]),
        ..stored_at(&paper(id))
    };
    let pinboard = FakePinboard {
        all: vec![tagged(111), tagged(333)],
        ..Default::default()
    };

    run(
        &pinboard.cleanup_store(),
        &algolia_client(&algolia),
        &HackerNewsCleanupOpts {
            link_discussions: true,
            dates: NO_DATING,
            config: HackerNewsConfig::default(),
        },
    )
    .await
    .unwrap();

    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1, "333 has no story: {updated:?}");
    assert_eq!(updated[0].url, paper(111));
    assert_eq!(
        updated[0].extended,
        "HN Link: https://news.ycombinator.com/item?id=99"
    );
}

/// The link pass looks up only articles carrying the marker tag: neither an untagged
/// article nor a tagged HN item costs a URL search.
#[tokio::test]
async fn link_discussions_searches_only_tagged_articles() {
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .and(query_param_is_missing("restrictSearchableAttributes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "hits": [] })))
        .mount(&algolia)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .and(query_param("restrictSearchableAttributes", "url"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "hits": [] })))
        .expect(1)
        .mount(&algolia)
        .await;
    let tagged = |url: &str| Bookmark {
        tags: tag_list(&["find-hn"]),
        ..stored_at(url)
    };
    let pinboard = FakePinboard {
        all: vec![
            tagged("https://example.com/tagged"),
            stored_at("https://example.com/untagged"),
            tagged("https://news.ycombinator.com/item?id=7"),
        ],
        ..Default::default()
    };
    let client = algolia_client(&algolia);
    let opts = HackerNewsCleanupOpts {
        link_discussions: true,
        dates: NO_DATING,
        config: HackerNewsConfig::default(),
    };
    run(&pinboard.cleanup_store(), &client, &opts)
        .await
        .unwrap();

    assert!(
        pinboard.updated.borrow().is_empty(),
        "{:?}",
        pinboard.updated.borrow()
    );
}

/// Two `find-hn` articles and, if `with_item`, an HN story whose rewrite Pinboard refuses.
/// Algolia fails every URL search, so the link pass fails most lookups. Returns the error.
async fn run_with_failing_lookups(with_item: bool) -> String {
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .and(query_param_is_missing("restrictSearchableAttributes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": [
                { "objectID": "42", "title": "Cool", "url": "https://example.com/story",
                  "author": "alice", "_tags": ["story", "author_alice", "story_42"] }
            ]
        })))
        .mount(&algolia)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .and(query_param("restrictSearchableAttributes", "url"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&algolia)
        .await;
    let article = |url: &str| Bookmark {
        tags: tag_list(&["find-hn"]),
        ..stored_at(url)
    };
    let mut all = vec![
        article("https://example.com/a"),
        article("https://example.com/b"),
    ];
    if with_item {
        all.push(stored_at("https://news.ycombinator.com/item?id=42"));
    }
    let pinboard = FakePinboard {
        all,
        fail_update_urls: ["https://example.com/story".to_owned()].into(),
        ..Default::default()
    };
    let client = algolia_client(&algolia);
    let opts = HackerNewsCleanupOpts {
        link_discussions: true,
        dates: NO_DATING,
        config: HackerNewsConfig::default(),
    };
    let (result, _) =
        crate::http::recording_waits(run(&pinboard.cleanup_store(), &client, &opts)).await;
    format!("{:#}", result.expect_err("the run fails"))
}

/// The item pass plans from a prefetched batch and can't fail a lookup, so it must not
/// vouch for the link pass.
#[tokio::test]
async fn cleanup_fails_when_only_the_link_pass_fails() {
    let error = run_with_failing_lookups(false).await;
    assert!(error.contains("2 of 2 lookup(s) failed"), "{error}");
}

/// When both passes fail, the run reports both, so the first can't hide the second.
#[tokio::test]
async fn cleanup_reports_both_passes_when_both_fail() {
    let error = run_with_failing_lookups(true).await;
    assert!(error.contains("1 bookmark(s) failed to write"), "{error}");
    assert!(
        error.contains("; and for discussion links: 2 of 2 lookup(s) failed"),
        "{error}"
    );
}

/// A search hit whose `objectID` isn't a number is no discussion: it is never written into
/// the note, and the article keeps its marker tag for the next run.
#[tokio::test]
async fn link_discussions_ignores_a_non_numeric_object_id() {
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .and(query_param("restrictSearchableAttributes", "url"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": [{ "objectID": "99<script>", "url": "https://example.com/x",
                       "_tags": ["story"] }]
        })))
        .expect(1)
        .mount(&algolia)
        .await;
    let pinboard = FakePinboard {
        all: vec![Bookmark {
            note: "my notes".into(),
            tags: tag_list(&["find-hn"]),
            ..stored_at("https://example.com/x")
        }],
        ..Default::default()
    };
    let client = algolia_client(&algolia);
    let opts = HackerNewsCleanupOpts {
        link_discussions: true,
        dates: NO_DATING,
        config: HackerNewsConfig::default(),
    };
    let (result, logs) =
        crate::test_support::capturing_logs(run(&pinboard.cleanup_store(), &client, &opts)).await;
    result.unwrap();

    assert!(
        pinboard.updated.borrow().is_empty(),
        "{:?}",
        pinboard.updated.borrow()
    );
    let warned = crate::test_support::warnings(&logs);
    assert!(
        warned
            .iter()
            .any(|line| line.contains(r#"non-numeric objectID "99<script>""#)),
        "{warned:?}"
    );
}

/// A non-numeric hit is skipped, not taken as the answer: a later matching hit with a real
/// id is still linked.
#[tokio::test]
async fn link_discussions_looks_past_a_non_numeric_object_id() {
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .and(query_param("restrictSearchableAttributes", "url"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": [
                { "objectID": "99<script>", "url": "https://example.com/x", "_tags": ["story"] },
                { "objectID": "99", "url": "https://example.com/x", "_tags": ["story"] }
            ]
        })))
        .mount(&algolia)
        .await;
    let client = algolia_client(&algolia);
    let pass = HackerNewsLinkPass {
        client: &client,
        config: &HackerNewsConfig::default(),
        tag_case: TagCase::Exact,
    };
    let article = Bookmark {
        tags: tag_list(&["find-hn"]),
        ..stored_at("https://example.com/x")
    };

    let planned = pass.plan(&article).await.unwrap().bookmark().unwrap();
    assert!(
        planned
            .note
            .contains("https://news.ycombinator.com/item?id=99"),
        "{}",
        planned.note
    );
    assert!(!planned.note.contains("script"), "{}", planned.note);
}

/// No discussion is still an answer: `Unchanged`, which counts as reached, not `Skipped`.
#[tokio::test]
async fn link_pass_counts_an_article_without_a_discussion_as_an_answer() {
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .and(query_param("restrictSearchableAttributes", "url"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "hits": [] })))
        .expect(1)
        .mount(&algolia)
        .await;
    let client = algolia_client(&algolia);
    let pass = HackerNewsLinkPass {
        client: &client,
        config: &HackerNewsConfig::default(),
        tag_case: TagCase::Exact,
    };

    let article = Bookmark {
        tags: tag_list(&["find-hn"]),
        ..stored_at("https://example.com/x")
    };
    assert_eq!(pass.plan(&article).await.unwrap(), Plan::Unchanged);
}

#[tokio::test]
async fn link_discussions_keeps_entity_text_in_the_stored_title() {
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .and(query_param("restrictSearchableAttributes", "url"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": [{ "objectID": "99", "url": "https://example.com/x",
                       "_tags": ["story", "story_99"] }]
        })))
        .mount(&algolia)
        .await;
    let pinboard = FakePinboard {
        all: vec![Bookmark {
            title: "Use  &amp;amp; to escape".into(),
            tags: tag_list(&["find-hn"]),
            ..stored_at("https://example.com/x")
        }],
        ..Default::default()
    };
    let client = algolia_client(&algolia);
    let opts = HackerNewsCleanupOpts {
        link_discussions: true,
        dates: NO_DATING,
        config: HackerNewsConfig::default(),
    };
    run(&pinboard.cleanup_store(), &client, &opts)
        .await
        .unwrap();

    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].description, "Use &amp;amp; to escape");
}

/// A cleanup client that reads items from `algolia`.
fn algolia_client(algolia: &MockServer) -> AlgoliaClient {
    AlgoliaClient::build(algolia.uri()).unwrap()
}

/// The longest note of `a` words that `bookmark` holds with `suffix` after it on Pinboard.
fn note_leaving_room_for(bookmark: &Bookmark, suffix: &str) -> String {
    let pinboard = FakePinboard::trimming();
    let longest = (0..9000)
        .rev()
        .find(|&len| {
            let note = format!("{}{suffix}", "a".repeat(len));
            let whole = Bookmark {
                note,
                ..bookmark.clone()
            };
            pinboard.fit(whole.clone()) == whole
        })
        .expect("an empty note fits");
    "a".repeat(longest)
}

#[tokio::test]
async fn a_note_without_room_for_the_link_keeps_the_item_url_and_the_marker() {
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": [
                { "objectID": "42", "title": "Cool", "url": "https://example.com/x",
                  "author": "alice", "_tags": ["story", "author_alice", "story_42"] }
            ]
        })))
        .mount(&algolia)
        .await;
    let client = algolia_client(&algolia);
    let opts = HackerNewsCleanupOpts {
        link_discussions: true,
        dates: NO_DATING,
        config: HackerNewsConfig::default(),
    };
    let link = "\n\nHN Link: https://news.ycombinator.com/item?id=42";
    // The flags are the user's, which the plan leaves out: "yes" is longer than "no".
    let cleaned = Bookmark {
        public: true,
        read_later: true,
        title: "Cool".into(),
        tags: tag_list(&["hackernews", "author:hackernews:alice"]),
        ..stored_at("https://example.com/x")
    };
    let favorite = Bookmark {
        public: true,
        read_later: true,
        title: "Cool".into(),
        tags: tag_list(&["hackernews", "author:hackernews:alice"]),
        ..stored_at("https://news.ycombinator.com/item?id=42")
    };
    let article = Bookmark {
        public: true,
        read_later: true,
        title: "Cool".into(),
        tags: tag_list(&["find-hn"]),
        ..stored_at("https://example.com/x")
    };
    let linked = Bookmark {
        tags: tag_list(&["hackernews"]),
        ..cleaned.clone()
    };
    for (stored, cleaned) in [(favorite, cleaned), (article, linked)] {
        let fits = Bookmark {
            note: note_leaving_room_for(&cleaned, link),
            ..stored.clone()
        };
        let pinboard = FakePinboard {
            all: vec![fits.clone()],
            ..FakePinboard::trimming()
        };
        run(&pinboard.cleanup_store(), &client, &opts)
            .await
            .unwrap();
        let account = replay(&pinboard.all, &pinboard.ops.borrow());
        assert_eq!(account.len(), 1, "{account:?}");
        assert_eq!(account[0].url, cleaned.url);
        assert_eq!(account[0].tags, cleaned.tags);
        assert_eq!(account[0].note, format!("{}{link}", fits.note));

        for extra in [1, 20, 9000] {
            let pinboard = FakePinboard {
                all: vec![Bookmark {
                    note: format!("{}{}", fits.note, "a".repeat(extra)),
                    ..stored.clone()
                }],
                ..FakePinboard::trimming()
            };
            let store = pinboard.cleanup_store();
            let (result, logs) = capturing_logs(run(&store, &client, &opts)).await;
            result.unwrap();
            assert!(
                pinboard.ops.borrow().is_empty(),
                "{extra} over: {:?}",
                pinboard.updated_urls()
            );
            let is_named = |line: &&str| {
                line.contains(&format!("from {}: it would cut the end off", stored.url))
            };
            assert!(warnings(&logs).iter().any(is_named), "{logs:#?}");
        }
    }
}

#[tokio::test]
async fn a_text_post_with_nothing_to_change_is_not_warned_about() {
    // Its note is too long for a write, which nothing calls for.
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": [
                { "objectID": "42", "title": "Cool", "author": "alice",
                  "_tags": ["story", "author_alice", "story_42"] }
            ]
        })))
        .mount(&algolia)
        .await;
    let link = "HN Link: https://news.ycombinator.com/item?id=42";
    let pinboard = FakePinboard {
        all: vec![Bookmark {
            title: "Cool".into(),
            note: format!("{}\n\n{link}", "a".repeat(9000)),
            tags: tag_list(&["hackernews", "author:hackernews:alice"]),
            ..stored_at("https://news.ycombinator.com/item?id=42")
        }],
        ..FakePinboard::trimming()
    };
    let opts = HackerNewsCleanupOpts {
        link_discussions: false,
        dates: NO_DATING,
        config: HackerNewsConfig::default(),
    };

    let store = pinboard.cleanup_store();
    let client = algolia_client(&algolia);
    let (result, logs) = capturing_logs(run(&store, &client, &opts)).await;
    result.unwrap();
    assert!(pinboard.ops.borrow().is_empty());
    assert!(warnings(&logs).is_empty(), "{logs:#?}");
}

#[tokio::test]
async fn cleanup_leaves_a_link_to_a_comment_within_a_page_alone() {
    let algolia = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": [
                { "objectID": "42", "title": "Cool", "url": "https://example.com/x",
                  "author": "alice", "_tags": ["story", "author_alice", "story_42"] }
            ]
        })))
        .expect(0)
        .mount(&algolia)
        .await;
    let pinboard = FakePinboard {
        all: vec![Bookmark {
            title: "A good comment".into(),
            ..stored_at("https://news.ycombinator.com/item?id=42#101")
        }],
        ..Default::default()
    };
    let opts = HackerNewsCleanupOpts {
        link_discussions: false,
        dates: NO_DATING,
        config: HackerNewsConfig::default(),
    };

    run(&pinboard.cleanup_store(), &algolia_client(&algolia), &opts)
        .await
        .unwrap();

    assert!(
        pinboard.ops.borrow().is_empty(),
        "{:?}",
        pinboard.updated_urls()
    );
}

/// Hacker News reads `0042` as 42, and so does the search.
#[tokio::test]
async fn cleanup_looks_an_item_up_by_its_number_without_leading_zeros() {
    let algolia = MockServer::start().await;
    Mock::given(path("/api/v1/search"))
        .and(query_param("filters", "objectID:42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": [{ "objectID": "42", "title": "Ask HN: Why?", "author": "alice",
                       "_tags": ["story"] }]
        })))
        .expect(1)
        .mount(&algolia)
        .await;
    let pinboard = FakePinboard {
        all: vec![stored_at("https://news.ycombinator.com/item?id=0042")],
        ..Default::default()
    };
    let opts = HackerNewsCleanupOpts {
        link_discussions: false,
        dates: NO_DATING,
        config: HackerNewsConfig::default(),
    };
    let (result, logs) = capturing_logs(run(
        &pinboard.cleanup_store(),
        &algolia_client(&algolia),
        &opts,
    ))
    .await;
    result.unwrap();
    assert_eq!(
        pinboard.updated_urls(),
        ["https://news.ycombinator.com/item?id=42"],
        "{logs:?}"
    );
}
