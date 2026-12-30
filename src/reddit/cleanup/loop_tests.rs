#![expect(
    clippy::string_slice,
    reason = "a test's slice off a char boundary fails the test, as indexing may in tests"
)]

use super::*;
use crate::pinboard::TRUNCATION_MARKER;
use crate::source::Halt;
use crate::test_support::{
    capturing_logs, listing_entry, stored_at, strings, tag_list, warnings, FakePinboard,
    FakeReddit, NO_DATING,
};
use serde_json::json;

fn opts() -> RedditCleanupOpts {
    RedditCleanupOpts {
        mark_nsfw: true,
        fix_titles: true,
        config: RedditConfig::default(),
        dates: NO_DATING,
        configured: Vec::new(),
    }
}

/// Dating on, with a cap so large the old test post is always within it.
const DATED: DateOpts = DateOpts {
    use_post_date: true,
    max_age_days: 1_000_000,
    stale_to_now: false,
};

fn bookmark(url: &str, title: &str, tags: &str) -> Bookmark {
    Bookmark {
        title: title.into(),
        tags: tags.split_whitespace().map(String::from).collect(),
        ..stored_at(url)
    }
}

#[tokio::test]
async fn normalizes_url_tags_nsfw_and_title() {
    let pinboard = FakePinboard {
        all: vec![Bookmark {
            title: "Reddit - Dive into anything".into(),
            note: "original notes".into(),
            timestamp: crate::timefmt::parse_rfc3339("2023-11-14T22:13:20Z"),
            public: true,
            read_later: true,
            ..stored_at("https://www.reddit.com/r/NEWS/comments/abc/x/")
        }],
        ..Default::default()
    };
    let reddit = FakeReddit {
        info: vec![listing_entry(
            "t3",
            json!({ "name": "t3_abc", "subreddit": "NEWS",
                    "permalink": "/r/NEWS/comments/abc/x/", "title": "Real Title",
                    "over_18": true }),
        )],
        ..Default::default()
    };

    run(&pinboard.cleanup_store(), Some(&reddit), &opts())
        .await
        .unwrap();

    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(
        updated[0].url,
        "https://old.reddit.com/r/NEWS/comments/abc/x/"
    );
    assert_eq!(updated[0].description, "Real Title");
    assert!(
        updated[0].tags.contains(&"reddit".to_owned()),
        "{:?}",
        updated[0].tags
    );
    assert!(
        updated[0].tags.contains(&"subreddit:news".to_owned()),
        "{:?}",
        updated[0].tags
    );
    assert!(
        updated[0].tags.contains(&"nsfw".to_owned()),
        "{:?}",
        updated[0].tags
    );
    assert_eq!(updated[0].extended, "original notes");
    assert!(updated[0].shared);
    assert!(updated[0].toread);
    assert_eq!(updated[0].dt, "2023-11-14T22:13:20Z");
    assert_eq!(
        *pinboard.deleted.borrow(),
        strings(&["https://www.reddit.com/r/NEWS/comments/abc/x/"])
    );
}

#[tokio::test]
async fn marks_nsfw_with_configured_tag_not_literal_nsfw() {
    // Cleanup applies the configured marker, as sync does, never a literal "nsfw". The www
    // host forces a rewrite, so the write is seen.
    let pinboard = FakePinboard {
        all: vec![bookmark(
            "https://www.reddit.com/r/NEWS/comments/abc/x/",
            "A real title",
            "reddit subreddit:news",
        )],
        ..Default::default()
    };
    let reddit = FakeReddit {
        info: vec![listing_entry(
            "t3",
            json!({ "name": "t3_abc", "subreddit": "NEWS",
                    "permalink": "/r/NEWS/comments/abc/x/", "title": "A real title",
                    "over_18": true }),
        )],
        ..Default::default()
    };
    let opts = RedditCleanupOpts {
        fix_titles: false,
        config: RedditConfig {
            nsfw: "adult".into(),
            ..RedditConfig::default()
        },
        ..opts()
    };

    run(&pinboard.cleanup_store(), Some(&reddit), &opts)
        .await
        .unwrap();

    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert!(
        updated[0].tags.contains(&"adult".to_owned()),
        "{:?}",
        updated[0].tags
    );
    assert!(
        !updated[0].tags.contains(&"nsfw".to_owned()),
        "{:?}",
        updated[0].tags
    );
}

#[tokio::test]
async fn a_fixed_title_is_the_raw_api_title() {
    let pinboard = FakePinboard {
        all: vec![bookmark(
            "https://old.reddit.com/r/rust/comments/abc/x/",
            "Reddit - Dive into anything",
            "reddit subreddit:rust",
        )],
        ..Default::default()
    };
    let reddit = FakeReddit {
        info: vec![listing_entry(
            "t3",
            json!({ "name": "t3_abc", "subreddit": "rust",
                    "permalink": "/r/rust/comments/abc/x/",
                    "title": "What &amp; means  in HTML" }),
        )],
        ..Default::default()
    };

    run(&pinboard.cleanup_store(), Some(&reddit), &opts())
        .await
        .unwrap();

    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].description, "What &amp; means in HTML");
}

#[tokio::test]
async fn configured_nsfw_tag_is_idempotent() {
    // A post carrying the configured marker sync wrote, and otherwise normalized, must not
    // be rewritten to add a literal one.
    let pinboard = FakePinboard {
        all: vec![bookmark(
            "https://old.reddit.com/r/NEWS/comments/abc/x/",
            "A real title",
            "reddit subreddit:news adult",
        )],
        ..Default::default()
    };
    let reddit = FakeReddit {
        info: vec![listing_entry(
            "t3",
            json!({ "name": "t3_abc", "subreddit": "NEWS",
                    "permalink": "/r/NEWS/comments/abc/x/", "title": "A real title",
                    "over_18": true }),
        )],
        ..Default::default()
    };
    let opts = RedditCleanupOpts {
        fix_titles: false,
        config: RedditConfig {
            nsfw: "adult".into(),
            ..RedditConfig::default()
        },
        ..opts()
    };

    run(&pinboard.cleanup_store(), Some(&reddit), &opts)
        .await
        .unwrap();

    assert!(
        pinboard.updated.borrow().is_empty(),
        "{:?}",
        pinboard.updated.borrow()
    );
}

#[tokio::test]
async fn preserves_markup_in_stored_title() {
    // Every title is plain text, so tag-like text is kept, not stripped as HTML. The www
    // host forces a rewrite, so the write is seen.
    let pinboard = FakePinboard {
        all: vec![bookmark(
            "https://www.reddit.com/r/rust/comments/a/x/",
            "Vec<String> vs <b>Box</b> in Rust",
            "reddit subreddit:rust",
        )],
        ..Default::default()
    };

    run(&pinboard.cleanup_store(), None::<&FakeReddit>, &opts())
        .await
        .unwrap();

    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].description, "Vec<String> vs <b>Box</b> in Rust");
}

#[tokio::test]
async fn keeps_entity_text_in_a_stored_title() {
    // A stored title is plain text, so `&amp;` in one is kept, not decoded again each run.
    let pinboard = FakePinboard {
        all: vec![
            bookmark(
                "https://old.reddit.com/r/rust/comments/a/x/",
                "Use &amp; to escape",
                "reddit subreddit:rust",
            ),
            bookmark(
                "https://old.reddit.com/r/rust/comments/b/x/",
                "Tom &amp;amp; Jerry",
                "reddit subreddit:rust",
            ),
        ],
        ..Default::default()
    };

    run(&pinboard.cleanup_store(), None::<&FakeReddit>, &opts())
        .await
        .unwrap();

    assert!(
        pinboard.updated.borrow().is_empty(),
        "{:?}",
        pinboard.updated.borrow()
    );
}

#[tokio::test]
async fn dates_bookmark_by_created_utc_when_use_post_date() {
    let pinboard = FakePinboard {
        all: vec![bookmark(
            "https://old.reddit.com/r/rust/comments/a/x/",
            "A real title",
            "reddit subreddit:rust",
        )],
        ..Default::default()
    };
    let reddit = FakeReddit {
        info: vec![listing_entry(
            "t3",
            json!({ "name": "t3_a", "subreddit": "rust",
                    "permalink": "/r/rust/comments/a/x/", "title": "A real title",
                    "over_18": false, "created_utc": 1_700_000_000 }),
        )],
        ..Default::default()
    };
    let opts = RedditCleanupOpts {
        dates: DATED,
        mark_nsfw: false,
        fix_titles: false,
        ..opts()
    };

    run(&pinboard.cleanup_store(), Some(&reddit), &opts)
        .await
        .unwrap();

    let updated = pinboard.updated.borrow();
    assert_eq!(
        updated.len(),
        1,
        "a date-only change should still be written"
    );
    assert_eq!(updated[0].dt, "2023-11-14T22:13:20Z");
}

#[tokio::test]
async fn strips_self_link_notes_from_a_self_post() {
    // Notes linking back to the self-post's own permalink. With no /api/info, the
    // string-based self-link drop applies.
    let pinboard = FakePinboard {
        all: vec![Bookmark {
            title: "A real title".into(),
            note: "https://www.reddit.com/r/rust/comments/a/x/".into(),
            tags: tag_list(&["reddit", "subreddit:rust"]),
            timestamp: crate::timefmt::parse_rfc3339("2023-11-14T22:13:20Z"),
            ..stored_at("https://old.reddit.com/r/rust/comments/a/x/")
        }],
        ..Default::default()
    };
    let opts = RedditCleanupOpts {
        mark_nsfw: false,
        fix_titles: false,
        ..opts()
    };

    run(
        &pinboard.cleanup_store(),
        Some(&FakeReddit::default()),
        &opts,
    )
    .await
    .unwrap();

    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].extended, "");
    assert!(
        pinboard.deleted.borrow().is_empty(),
        "{:?}",
        pinboard.deleted.borrow()
    );
}

#[tokio::test]
async fn keeps_external_link_notes_on_a_link_post() {
    // A link post's notes hold the external URL, not its own permalink, so they stay.
    let pinboard = FakePinboard {
        all: vec![Bookmark {
            title: "A real title".into(),
            note: "https://example.com/article".into(),
            tags: tag_list(&["reddit", "subreddit:rust"]),
            timestamp: crate::timefmt::parse_rfc3339("2023-11-14T22:13:20Z"),
            ..stored_at("https://www.reddit.com/r/rust/comments/b/y/")
        }],
        ..Default::default()
    };
    let opts = RedditCleanupOpts {
        mark_nsfw: false,
        fix_titles: false,
        ..opts()
    };

    run(
        &pinboard.cleanup_store(),
        Some(&FakeReddit::default()),
        &opts,
    )
    .await
    .unwrap();

    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(
        updated[0].url,
        "https://old.reddit.com/r/rust/comments/b/y/"
    );
    assert_eq!(updated[0].extended, "https://example.com/article");
}

#[tokio::test]
async fn retrofits_self_post_notes_with_blockquote() {
    // Only the notes are stale, an unwrapped selftext, which /api/info rebuilds wrapped.
    let pinboard = FakePinboard {
        all: vec![Bookmark {
            title: "A real title".into(),
            note: "the body text".into(), // pre-blockquote notes
            tags: tag_list(&["reddit", "subreddit:rust"]),
            ..stored_at("https://old.reddit.com/r/rust/comments/a/x/")
        }],
        ..Default::default()
    };
    let reddit = FakeReddit {
        info: vec![listing_entry(
            "t3",
            json!({ "name": "t3_a", "subreddit": "rust",
                    "permalink": "/r/rust/comments/a/x/", "title": "A real title",
                    "selftext": "the body text" }),
        )],
        ..Default::default()
    };

    run(&pinboard.cleanup_store(), Some(&reddit), &opts())
        .await
        .unwrap();

    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(
        updated[0].extended,
        "<blockquote>the body text</blockquote>"
    );
    assert!(
        pinboard.deleted.borrow().is_empty(),
        "{:?}",
        pinboard.deleted.borrow()
    );
}

#[tokio::test]
async fn preserves_hand_written_note_on_a_self_post() {
    // A hand-written note, neither the rebuild nor the raw selftext, survives even with
    // /api/info. The www host forces a rewrite, so the kept note is seen.
    let pinboard = FakePinboard {
        all: vec![Bookmark {
            title: "A real title".into(),
            note: "my own thoughts -- revisit this later".into(),
            tags: tag_list(&["reddit", "subreddit:rust"]),
            ..stored_at("https://www.reddit.com/r/rust/comments/a/x/")
        }],
        ..Default::default()
    };
    let reddit = FakeReddit {
        info: vec![listing_entry(
            "t3",
            json!({ "name": "t3_a", "subreddit": "rust",
                    "permalink": "/r/rust/comments/a/x/", "title": "A real title",
                    "selftext": "the authoritative body text" }),
        )],
        ..Default::default()
    };

    run(&pinboard.cleanup_store(), Some(&reddit), &opts())
        .await
        .unwrap();

    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].extended, "my own thoughts -- revisit this later");
}

/// A comment linked without its thread's title takes nothing of the thread's: no note, no
/// author, flair or date.
#[tokio::test]
async fn a_comment_linked_without_a_title_is_shaped_as_a_comment() {
    let pinboard = FakePinboard {
        all: vec![Bookmark {
            title: "A comment".into(),
            tags: tag_list(&["reddit"]),
            timestamp: crate::timefmt::parse_rfc3339("2020-01-01T00:00:00Z"),
            ..stored_at("https://old.reddit.com/comments/a//def/")
        }],
        ..Default::default()
    };
    let reddit = FakeReddit {
        info: vec![listing_entry(
            "t3",
            json!({ "name": "t3_a", "subreddit": "rust", "author": "poster",
                    "permalink": "/r/rust/comments/a/x/", "title": "The thread",
                    "created_utc": 1_500_000_000.0, "link_flair_text": "News",
                    "is_self": true, "selftext": "the thread's text" }),
        )],
        ..Default::default()
    };
    let opts = RedditCleanupOpts {
        dates: DateOpts {
            use_post_date: true,
            ..NO_DATING
        },
        ..opts()
    };

    run(&pinboard.cleanup_store(), Some(&reddit), &opts)
        .await
        .unwrap();

    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].extended, "");
    assert_eq!(updated[0].tags, ["reddit", "reddit-comment"]);
    assert_eq!(updated[0].dt, "2020-01-01T00:00:00Z");
}

/// A subreddit or user may be named like the start of a path. A wiki page that is named
/// like a post is none.
#[tokio::test]
async fn a_post_is_told_by_the_shape_of_its_path() {
    let shaped = |path: &'static str| async move {
        let pinboard = FakePinboard {
            all: vec![bookmark(
                &format!("https://www.reddit.com{path}"),
                "Reddit - Dive into anything",
                "",
            )],
            ..Default::default()
        };
        let reddit = FakeReddit {
            info: vec![listing_entry(
                "t3",
                json!({ "name": "t3_abc", "subreddit": "user", "permalink": path,
                        "title": "Real title", "author": "poster" }),
            )],
            ..Default::default()
        };
        run(&pinboard.cleanup_store(), Some(&reddit), &opts())
            .await
            .unwrap();
        let title = pinboard.updated.borrow()[0].description.clone();
        title
    };
    assert_eq!(shaped("/r/user/comments/abc/x/").await, "Real title");
    assert_eq!(
        shaped("/r/rust/wiki/comments/abc").await,
        "Reddit - Dive into anything"
    );
}

/// Two spellings of one post never meet on one URL, so neither is moved to the other
/// account's domain.
#[tokio::test]
async fn two_spellings_of_a_post_stay_on_their_own_mirrors() {
    let accounts = two_mirrors();
    let seed = [
        bookmark(
            "https://second.example/r/rust/comments/a/",
            "T",
            "reddit second subreddit:rust",
        ),
        bookmark(
            "https://first.example/r/rust/comments/a/x/",
            "T",
            "reddit first subreddit:rust",
        ),
    ];
    for domain in ["first.example", "second.example"] {
        assert_eq!(cleanup_as(&accounts, domain, &seed).await.1, 0, "{domain}");
    }
}

/// Reddit answering `/api/info` for one self-post, whose body is `selftext`.
fn self_post_info(selftext: &str) -> FakeReddit {
    FakeReddit {
        info: vec![listing_entry(
            "t3",
            json!({ "name": "t3_a", "subreddit": "rust", "is_self": true,
                    "permalink": "/r/rust/comments/a/x/", "title": "A real title",
                    "selftext": selftext }),
        )],
        ..Default::default()
    }
}

/// A normalized self-post bookmark at `host` with `note`.
fn self_post_bookmark(host: &str, note: &str) -> Bookmark {
    Bookmark {
        title: "A real title".into(),
        note: note.into(),
        tags: tag_list(&["reddit", "subreddit:rust"]),
        ..stored_at(&format!("https://{host}/r/rust/comments/a/x/"))
    }
}

/// One cleanup run over `seed` on a Pinboard that cuts long notes, returning how many
/// bookmarks it wrote and the account after it.
async fn run_trimmed(seed: Vec<Bookmark>, reddit: &FakeReddit) -> (usize, Vec<Bookmark>) {
    let pinboard = FakePinboard {
        all: seed.clone(),
        ..FakePinboard::trimming()
    };
    run(&pinboard.cleanup_store(), Some(reddit), &opts())
        .await
        .unwrap();
    let stored = crate::test_support::replay(&seed, &pinboard.ops.borrow());
    (pinboard.updated.into_inner().len(), stored)
}

#[tokio::test]
async fn lengthens_a_self_post_note_stored_cut_short_once() {
    // Stored cut to half of what a write keeps now, as a smaller budget once cut it.
    let selftext = "a long self-post body ".repeat(1000);
    let reddit = self_post_info(&selftext);
    let pinboard = FakePinboard::trimming();
    let rebuilt = crate::htmltext::blockquote(&selftext);
    let kept_now = pinboard
        .fit(self_post_bookmark("old.reddit.com", &rebuilt))
        .note;
    let kept = pinboard.kept_of_cut(&kept_now).expect("the rebuild is cut");
    let cut_short = format!("{}{TRUNCATION_MARKER}", &kept[..kept.len() / 2]);

    let seed = vec![self_post_bookmark("old.reddit.com", &cut_short)];
    let (first_writes, cleaned) = run_trimmed(seed, &reddit).await;
    assert_eq!(first_writes, 1);
    assert_eq!(cleaned[0].note, kept_now);
    let (second_writes, _) = run_trimmed(cleaned, &reddit).await;
    assert_eq!(second_writes, 0, "the lengthened note settles");
}

#[tokio::test]
async fn keeps_a_note_that_only_starts_like_the_rebuild_or_a_cut_of_it() {
    // The www host forces a URL rewrite, so each run writes and shows the note it keeps.
    let reddit = self_post_info("the authoritative body text");
    for note in [
        "<blockquote>the authoritative".to_owned(),
        "<blockquote>the authoritative body text</blockquote> and my own words".to_owned(),
        format!("<blockquote>the authoritative{TRUNCATION_MARKER} and my own words"),
        format!("<blockquote>another body{TRUNCATION_MARKER}"),
    ] {
        let (writes, cleaned) =
            run_trimmed(vec![self_post_bookmark("www.reddit.com", &note)], &reddit).await;
        assert_eq!(writes, 1, "{note:?}");
        assert_eq!(cleaned[0].note, note);
    }
}

#[tokio::test]
async fn keeps_a_note_that_is_more_than_a_link_to_its_post() {
    // Asked of a post Reddit has and of one it has no more.
    let post = "https://www.reddit.com/r/rust/comments/a/x/";
    for reddit in [self_post_info("the body text"), FakeReddit::default()] {
        for note in [
            format!("{post}?utm_source=share&utm_medium=web2x\n\nmy own words"),
            format!("{post}?context=3 my own words"),
            format!("{post}#lightbox"),
            format!("Mirror\n{post}"),
        ] {
            let (writes, cleaned) =
                run_trimmed(vec![self_post_bookmark("www.reddit.com", &note)], &reddit).await;
            assert_eq!(writes, 1, "the URL moves: {note:?}");
            assert_eq!(cleaned[0].note, note);
        }
    }
}

#[tokio::test]
async fn retrofits_empty_note_from_authoritative_selftext() {
    // An empty stored note is the tool's to fill, so the rebuild does. The www host forces
    // the rewrite that carries the write.
    let pinboard = FakePinboard {
        all: vec![Bookmark {
            title: "A real title".into(),
            tags: tag_list(&["reddit", "subreddit:rust"]),
            ..stored_at("https://www.reddit.com/r/rust/comments/a/x/")
        }],
        ..Default::default()
    };
    let reddit = FakeReddit {
        info: vec![listing_entry(
            "t3",
            json!({ "name": "t3_a", "subreddit": "rust",
                    "permalink": "/r/rust/comments/a/x/", "title": "A real title",
                    "selftext": "the body text" }),
        )],
        ..Default::default()
    };

    run(&pinboard.cleanup_store(), Some(&reddit), &opts())
        .await
        .unwrap();

    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(
        updated[0].extended,
        "<blockquote>the body text</blockquote>"
    );
}

#[tokio::test]
async fn leaves_comment_notes_untouched() {
    // /api/info returns a comment's parent post, never its body, so the post's selftext
    // must not leak into the comment's notes.
    let stored = "Thread: https://old.reddit.com/r/rust/comments/a/x/\n\nmy comment";
    let pinboard = FakePinboard {
        all: vec![Bookmark {
            title: "Parent title".into(),
            note: stored.into(),
            tags: tag_list(&["reddit", "subreddit:rust", "reddit-comment"]),
            ..stored_at("https://old.reddit.com/r/rust/comments/a/x/c/")
        }],
        ..Default::default()
    };
    let reddit = FakeReddit {
        info: vec![listing_entry(
            "t3",
            json!({ "name": "t3_a", "subreddit": "rust",
                    "permalink": "/r/rust/comments/a/x/", "title": "Parent title",
                    "selftext": "POST BODY should not leak into the comment" }),
        )],
        ..Default::default()
    };

    run(&pinboard.cleanup_store(), Some(&reddit), &opts())
        .await
        .unwrap();

    assert!(
        pinboard.updated.borrow().is_empty(),
        "{:?}",
        pinboard.updated.borrow()
    );
}

#[tokio::test]
async fn use_post_date_leaves_comment_timestamp_untouched() {
    // /api/info is keyed by the parent post, so its `created_utc` dates the thread, not the
    // comment, and must not be applied.
    let pinboard = FakePinboard {
        all: vec![Bookmark {
            title: "Parent title".into(),
            note: "my comment note".into(),
            tags: tag_list(&["reddit", "subreddit:rust", "reddit-comment"]),
            timestamp: crate::timefmt::parse_rfc3339("2019-01-01T00:00:00Z"),
            ..stored_at("https://old.reddit.com/r/rust/comments/a/x/c/")
        }],
        ..Default::default()
    };
    let reddit = FakeReddit {
        info: vec![listing_entry(
            "t3",
            json!({ "name": "t3_a", "subreddit": "rust",
                    "permalink": "/r/rust/comments/a/x/", "title": "Parent title",
                    "over_18": false, "created_utc": 1_700_000_000 }),
        )],
        ..Default::default()
    };
    let opts = RedditCleanupOpts {
        dates: DATED,
        mark_nsfw: false,
        fix_titles: false,
        ..opts()
    };

    run(&pinboard.cleanup_store(), Some(&reddit), &opts)
        .await
        .unwrap();

    // Only the date could have changed, so no write means the comment kept its own date.
    assert!(
        pinboard.updated.borrow().is_empty(),
        "{:?}",
        pinboard.updated.borrow()
    );
}

#[tokio::test]
async fn skips_unchanged_and_non_reddit() {
    let pinboard = FakePinboard {
        all: vec![
            bookmark(
                "https://old.reddit.com/r/rust/comments/a/x/",
                "A real title",
                "reddit subreddit:rust",
            ),
            bookmark("https://example.com/", "E", "misc"),
        ],
        ..Default::default()
    };
    let reddit = FakeReddit {
        info: vec![listing_entry(
            "t3",
            json!({ "name": "t3_a", "subreddit": "rust",
                    "permalink": "/r/rust/comments/a/x/", "title": "A real title",
                    "over_18": false }),
        )],
        ..Default::default()
    };

    run(&pinboard.cleanup_store(), Some(&reddit), &opts())
        .await
        .unwrap();
    assert!(
        pinboard.updated.borrow().is_empty(),
        "{:?}",
        pinboard.updated.borrow()
    );
    assert!(
        pinboard.deleted.borrow().is_empty(),
        "{:?}",
        pinboard.deleted.borrow()
    );
}

#[tokio::test]
async fn bookmarks_moved_to_a_mirror_domain_still_dedup_for_sync() {
    let mirror = RedditConfig {
        domain: "redlib.example.org".into(),
        ..RedditConfig::default()
    };
    let seed = vec![bookmark(
        "https://www.reddit.com/r/rust/comments/a/x/",
        "T",
        "reddit subreddit:rust",
    )];
    let pinboard = FakePinboard {
        all: seed.clone(),
        ..Default::default()
    };
    let opts = RedditCleanupOpts {
        config: mirror.clone(),
        ..opts()
    };
    run(
        &pinboard.cleanup_store(),
        Some(&FakeReddit::default()),
        &opts,
    )
    .await
    .unwrap();
    let account = crate::test_support::replay(&seed, &pinboard.ops.borrow());
    assert_eq!(
        account[0].url.as_str(),
        "https://redlib.example.org/r/rust/comments/a/x/"
    );

    let mut client =
        crate::reddit::RedditClient::with_base_url(None, "psophis", "http://unused".into());
    client.config = mirror;
    let saved = listing_entry(
        "t3",
        json!({ "name": "t3_a", "subreddit": "rust",
                "permalink": "/r/rust/comments/a/x/", "title": "T" }),
    );
    let drafts = client.shape(vec![saved]);
    assert!(
        crate::sync::filter_new(&client, drafts, &account).is_empty(),
        "sync must not re-add the save cleanup moved onto the mirror"
    );
}

/// A `[[reddit]]` account on `domain` whose base tags are `reddit` and `tag`.
fn account_on(domain: &str, tag: &str) -> RedditConfig {
    RedditConfig {
        domain: domain.into(),
        tags: vec!["reddit".into(), tag.into()],
        ..RedditConfig::default()
    }
}

fn two_mirrors() -> Vec<RedditConfig> {
    vec![
        account_on("first.example", "first"),
        account_on("second.example", "second"),
    ]
}

/// Cleanup run as the one of `accounts` on `domain`, with all of them configured: the
/// account it leaves `seed` as, and how many writes that took.
async fn cleanup_as(
    accounts: &[RedditConfig],
    domain: &str,
    seed: &[Bookmark],
) -> (Vec<Bookmark>, usize) {
    let running = accounts
        .iter()
        .find(|account| account.domain == domain)
        .expect("an account on the domain");
    cleanup_running(accounts, running, &FakeReddit::default(), seed).await
}

/// [`cleanup_as`] for the `running` account, with `/api/info` answered by `reddit`.
async fn cleanup_running(
    accounts: &[RedditConfig],
    running: &RedditConfig,
    reddit: &FakeReddit,
    seed: &[Bookmark],
) -> (Vec<Bookmark>, usize) {
    let pinboard = FakePinboard {
        all: seed.to_vec(),
        ..Default::default()
    };
    let opts = RedditCleanupOpts {
        config: running.clone(),
        configured: accounts.to_vec(),
        ..opts()
    };
    run(&pinboard.cleanup_store(), Some(reddit), &opts)
        .await
        .unwrap();
    let ops = pinboard.ops.borrow();
    (crate::test_support::replay(seed, &ops), ops.len())
}

#[tokio::test]
async fn a_post_stored_on_two_mirrors_collapses_onto_the_first_configured_one() {
    let accounts = two_mirrors();
    let seed = vec![
        bookmark(
            "https://second.example/r/rust/comments/a/x/",
            "T",
            "reddit second subreddit:rust",
        ),
        bookmark(
            "https://first.example/r/rust/comments/a/x/",
            "T",
            "reddit first subreddit:rust",
        ),
    ];
    for domain in ["first.example", "second.example"] {
        let (account, _) = cleanup_as(&accounts, domain, &seed).await;
        let urls: Vec<&str> = account
            .iter()
            .map(|bookmark| bookmark.url.as_str())
            .collect();
        assert_eq!(
            urls,
            ["https://first.example/r/rust/comments/a/x/"],
            "run as {domain}"
        );
        for again in ["first.example", "second.example"] {
            assert_eq!(
                cleanup_as(&accounts, again, &account).await.1,
                0,
                "{domain} then {again}"
            );
        }
    }
}

#[tokio::test]
async fn cleanup_shapes_a_bookmark_on_another_accounts_mirror_by_its_tags_and_leaves_it_there() {
    let accounts = two_mirrors();
    let seed = vec![
        bookmark("https://second.example/r/Rust/comments/a/x/", "T", ""),
        bookmark("https://www.reddit.com/r/rust/comments/b/y/", "U", ""),
    ];
    let (account, writes) = cleanup_as(&accounts, "first.example", &seed).await;
    assert!(writes > 0);
    let shaped: Vec<(&str, Vec<&str>)> = account
        .iter()
        .map(|bookmark| {
            let tags = bookmark.tags.iter().map(String::as_str).collect();
            (bookmark.url.as_str(), tags)
        })
        .collect();
    assert_eq!(
        shaped,
        [
            (
                "https://second.example/r/Rust/comments/a/x/",
                vec!["reddit", "second", "subreddit:rust"]
            ),
            (
                "https://first.example/r/rust/comments/b/y/",
                vec!["first", "reddit", "subreddit:rust"]
            ),
        ]
    );
    for again in ["first.example", "second.example"] {
        assert_eq!(
            cleanup_as(&accounts, again, &account).await.1,
            0,
            "then as {again}"
        );
    }
}

/// Moving a bookmark onto the running account's domain would carry it back and forth
/// between two accounts on reddit.com hosts, one move per run.
#[tokio::test]
async fn a_bookmark_on_one_accounts_reddit_host_stays_whichever_account_runs() {
    let accounts = vec![
        account_on("old.reddit.com", "old"),
        account_on("www.reddit.com", "www"),
    ];
    let seed = vec![bookmark(
        "https://www.reddit.com/r/rust/comments/a/x/",
        "T",
        "reddit subreddit:rust www",
    )];
    for domain in ["old.reddit.com", "www.reddit.com", "old.reddit.com"] {
        assert_eq!(
            cleanup_as(&accounts, domain, &seed).await.1,
            0,
            "as {domain}"
        );
    }
}

/// Cleanup run as each of `accounts` in turn, for several rounds: the account it leaves
/// `seed` as after the first round, asserting no later run writes anything.
async fn settled_by_turns(
    accounts: &[RedditConfig],
    reddit: &FakeReddit,
    seed: &[Bookmark],
) -> Vec<Bookmark> {
    let mut account = seed.to_vec();
    for running in accounts {
        account = cleanup_running(accounts, running, reddit, &account).await.0;
    }
    for round in 1..4 {
        for (index, running) in accounts.iter().enumerate() {
            let (after, writes) = cleanup_running(accounts, running, reddit, &account).await;
            assert_eq!(writes, 0, "round {round}, account {index}: {after:?}");
            account = after;
        }
    }
    account
}

#[tokio::test]
async fn a_base_tag_named_like_the_subreddit_settles_between_accounts_on_one_domain() {
    let accounts = vec![
        RedditConfig {
            tags: vec!["reddit".into(), "rust".into()],
            ..RedditConfig::default()
        },
        RedditConfig::default(),
    ];
    let seed = vec![bookmark(
        "https://old.reddit.com/r/rust/comments/a/x/",
        "T",
        "reddit subreddit:rust",
    )];
    let account = settled_by_turns(&accounts, &FakeReddit::default(), &seed).await;
    assert_eq!(account[0].tags, ["reddit", "rust", "subreddit:rust"]);
}

#[tokio::test]
async fn a_bare_subreddit_tag_no_account_uses_as_a_base_tag_is_still_stripped() {
    let accounts = vec![RedditConfig::default()];
    let seed = vec![bookmark(
        "https://old.reddit.com/r/rust/comments/a/x/",
        "T",
        "reddit rust subreddit:rust",
    )];
    let account = settled_by_turns(&accounts, &FakeReddit::default(), &seed).await;
    assert_eq!(account[0].tags, ["reddit", "subreddit:rust"]);
}

#[tokio::test]
async fn an_nsfw_marker_named_like_the_subreddit_settles_between_accounts_on_one_domain() {
    let accounts = vec![
        RedditConfig::default(),
        RedditConfig {
            nsfw: String::new(),
            ..RedditConfig::default()
        },
    ];
    let reddit = FakeReddit {
        info: vec![listing_entry(
            "t3",
            json!({ "name": "t3_a", "subreddit": "nsfw",
                    "permalink": "/r/nsfw/comments/a/x/", "title": "T",
                    "over_18": true }),
        )],
        ..Default::default()
    };
    let seed = vec![bookmark(
        "https://old.reddit.com/r/nsfw/comments/a/x/",
        "T",
        "reddit subreddit:nsfw",
    )];
    let account = settled_by_turns(&accounts, &reddit, &seed).await;
    assert_eq!(account[0].tags, ["nsfw", "reddit", "subreddit:nsfw"]);
}

#[tokio::test]
async fn a_base_tag_named_like_the_bare_prefix_settles_between_accounts_on_one_domain() {
    let accounts = vec![
        RedditConfig {
            tags: vec!["reddit".into(), "subreddit".into()],
            ..RedditConfig::default()
        },
        RedditConfig::default(),
    ];
    let seed = vec![bookmark(
        "https://old.reddit.com/r/rust/comments/a/x/",
        "T",
        "reddit subreddit:rust",
    )];
    let account = settled_by_turns(&accounts, &FakeReddit::default(), &seed).await;
    assert_eq!(account[0].tags, ["reddit", "subreddit", "subreddit:rust"]);
}

#[tokio::test]
async fn a_comment_tag_named_like_the_subreddit_settles_between_accounts_on_one_domain() {
    let accounts = vec![
        RedditConfig {
            comment: "rust".into(),
            ..RedditConfig::default()
        },
        RedditConfig::default(),
    ];
    let seed = vec![
        bookmark(
            "https://old.reddit.com/r/rust/comments/a/x/c/",
            "T",
            "reddit reddit-comment subreddit:rust",
        ),
        bookmark(
            "https://old.reddit.com/r/rust/comments/b/y/",
            "U",
            "reddit rust subreddit:rust",
        ),
    ];
    let account = settled_by_turns(&accounts, &FakeReddit::default(), &seed).await;
    let tags: Vec<String> = account
        .iter()
        .map(|bookmark| bookmark.tags.joined())
        .collect();
    assert_eq!(
        tags,
        [
            "reddit reddit-comment rust subreddit:rust",
            "reddit subreddit:rust"
        ]
    );
}

#[tokio::test]
async fn a_base_tag_of_an_account_on_another_domain_is_still_stripped() {
    let accounts = vec![
        account_on("first.example", "rust"),
        RedditConfig {
            domain: "second.example".into(),
            ..RedditConfig::default()
        },
    ];
    let seed = vec![bookmark(
        "https://second.example/r/rust/comments/a/x/",
        "T",
        "reddit rust subreddit:rust",
    )];
    let account = settled_by_turns(&accounts, &FakeReddit::default(), &seed).await;
    assert_eq!(account[0].tags, ["reddit", "subreddit:rust"]);
}

#[tokio::test]
async fn a_self_link_to_the_post_on_another_mirror_is_dropped() {
    let seed = vec![Bookmark {
        note: "https://first.example/r/rust/comments/a/x/".into(),
        ..bookmark(
            "https://second.example/r/rust/comments/a/x/",
            "T",
            "reddit second subreddit:rust",
        )
    }];
    let (account, _) = cleanup_as(&two_mirrors(), "first.example", &seed).await;
    assert_eq!(account[0].note, "");
}

#[tokio::test]
async fn dry_run_writes_nothing() {
    let pinboard = FakePinboard {
        all: vec![bookmark(
            "https://www.reddit.com/r/rust/comments/a/x/",
            "T",
            "",
        )],
        ..Default::default()
    };
    let reddit = FakeReddit::default();
    let opts = RedditCleanupOpts {
        mark_nsfw: false,
        fix_titles: false,
        ..opts()
    };
    run(&pinboard.dry_cleanup_store(), Some(&reddit), &opts)
        .await
        .unwrap();
    assert!(
        pinboard.updated.borrow().is_empty(),
        "{:?}",
        pinboard.updated.borrow()
    );
    assert!(
        pinboard.deleted.borrow().is_empty(),
        "{:?}",
        pinboard.deleted.borrow()
    );
}

#[tokio::test]
async fn an_expired_cookie_surfaces_as_reauth_not_a_flattened_error() {
    // An expired cookie fails `/api/info`, and the variant must survive to the caller or
    // the auth-failure hook never fires for cleanup.
    let pinboard = FakePinboard {
        all: vec![bookmark(
            "https://www.reddit.com/r/rust/comments/abc/x/",
            "T",
            "reddit",
        )],
        ..Default::default()
    };
    let reddit = FakeReddit {
        info_error: Some(SourceError::Halted(Halt::Reauth("cookie expired".into()))),
        ..Default::default()
    };

    let err = run(&pinboard.cleanup_store(), Some(&reddit), &opts())
        .await
        .unwrap_err();
    assert!(
        matches!(err, SourceError::Halted(Halt::Reauth(_))),
        "expected reauth, got {err:?}"
    );
}

#[tokio::test]
async fn an_api_info_block_with_no_username_to_fall_back_on_stays_a_block() {
    // The variant must survive so the `cleanup` command withholds the hook, which no
    // cookie change would make useful for a block.
    let pinboard = FakePinboard {
        all: vec![bookmark(
            "https://www.reddit.com/r/rust/comments/abc/x/",
            "T",
            "reddit",
        )],
        ..Default::default()
    };
    let reddit = FakeReddit {
        info_error: Some(SourceError::Halted(Halt::Blocked("edge block.".into()))),
        no_username: true,
        ..Default::default()
    };

    let (result, logs) =
        capturing_logs(run(&pinboard.cleanup_store(), Some(&reddit), &opts())).await;
    let err = result.unwrap_err();
    assert!(
        matches!(&err, SourceError::Halted(Halt::Blocked(m)) if m == "edge block."),
        "expected the block unchanged, got {err:?}"
    );
    assert_eq!(
        warnings(&logs),
        [
            "WARN edge block. No Reddit username is set (the config's `username`, \
             `username_env` or `username_file`), so the saved listing can't \
             stand in for it."
        ]
    );
}

/// A blocked `/api/info` hands the saved listing's entries to the planner for the
/// fullnames it gave none for, never over one it gave, and the rest get URL-only plans.
#[tokio::test]
async fn a_blocked_api_info_plans_from_the_saved_listing() {
    let pinboard = FakePinboard {
        all: vec![
            bookmark(
                "https://www.reddit.com/r/rust/comments/saved/x/",
                "Reddit - Dive into anything",
                "reddit",
            ),
            bookmark(
                "https://www.reddit.com/r/rust/comments/gone/y/",
                "Reddit - Dive into anything",
                "reddit",
            ),
            bookmark(
                "https://www.reddit.com/r/rust/comments/thread/z/cmt/",
                "Reddit - Dive into anything",
                "reddit",
            ),
            bookmark(
                "https://www.reddit.com/r/rust/comments/answered/w/",
                "Reddit - Dive into anything",
                "reddit",
            ),
        ],
        ..Default::default()
    };
    let post = |id: &str, title: &str, over_18: bool| {
        listing_entry(
            "t3",
            json!({ "name": format!("t3_{id}"), "subreddit": "rust", "title": title,
                    "permalink": format!("/r/rust/comments/{id}/x/"), "over_18": over_18 }),
        )
    };
    let reddit = FakeReddit {
        info_error: Some(SourceError::Halted(Halt::Blocked("edge block.".into()))),
        info: vec![post("answered", "Info Title", false)],
        saved: vec![
            post("saved", "Saved Title", true),
            post("thread", "Thread", true),
            post("answered", "Listing Title", true),
        ],
        ..Default::default()
    };

    let (result, logs) =
        capturing_logs(run(&pinboard.cleanup_store(), Some(&reddit), &opts())).await;

    result.unwrap();
    let updated = pinboard.updated.borrow();
    let written = |url: &str| updated.iter().find(|u| u.url == url).unwrap();
    let saved = written("https://old.reddit.com/r/rust/comments/saved/x/");
    assert_eq!(saved.description, "Saved Title");
    assert!(saved.tags.contains(&"nsfw".to_owned()), "{:?}", saved.tags);
    let gone = written("https://old.reddit.com/r/rust/comments/gone/y/");
    assert_eq!(gone.description, "Reddit - Dive into anything");
    assert!(!gone.tags.contains(&"nsfw".to_owned()), "{:?}", gone.tags);
    let comment = written("https://old.reddit.com/r/rust/comments/thread/z/cmt/");
    assert_eq!(comment.description, "Thread");
    assert!(
        comment.tags.contains(&"nsfw".to_owned()),
        "{:?}",
        comment.tags
    );
    let answered = written("https://old.reddit.com/r/rust/comments/answered/w/");
    assert_eq!(answered.description, "Info Title");
    assert!(
        !answered.tags.contains(&"nsfw".to_owned()),
        "{:?}",
        answered.tags
    );
    assert_eq!(
        warnings(&logs),
        [
            "WARN edge block. The saved listing stood in for it: 2 bookmark(s) took their \
             metadata from it and 1 got URL-only normalization, after /api/info answered \
             for 1."
        ]
    );
}

/// The saved listing refusing the cookie in place of a blocked `/api/info` fails the pass
/// as a re-auth, so the hook fires.
#[tokio::test]
async fn a_refused_cookie_at_the_saved_listing_surfaces_as_reauth() {
    let pinboard = FakePinboard {
        all: vec![bookmark(
            "https://www.reddit.com/r/rust/comments/abc/x/",
            "T",
            "reddit",
        )],
        ..Default::default()
    };
    let reddit = FakeReddit {
        info_error: Some(SourceError::Halted(Halt::Blocked("edge block.".into()))),
        saved_error: Some(SourceError::Halted(Halt::Reauth("cookie expired".into()))),
        ..Default::default()
    };

    let (result, logs) =
        capturing_logs(run(&pinboard.cleanup_store(), Some(&reddit), &opts())).await;

    let err = result.unwrap_err();
    assert!(
        matches!(&err, SourceError::Halted(Halt::Reauth(m)) if m == "cookie expired"),
        "got {err:?}"
    );
    assert_eq!(
        warnings(&logs),
        ["WARN edge block. Reading the saved listing in its place failed too."]
    );
    assert!(pinboard.updated.borrow().is_empty());
}

#[tokio::test]
async fn logs_and_skips_a_failing_update_then_continues() {
    let pinboard = FakePinboard {
        all: vec![
            bookmark("https://www.reddit.com/r/rust/comments/a/x/", "T", "reddit"),
            bookmark("https://www.reddit.com/r/rust/comments/b/y/", "T", "reddit"),
        ],
        fail_update_urls: ["https://old.reddit.com/r/rust/comments/a/x/".to_owned()]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let reddit = FakeReddit::default();
    let opts = RedditCleanupOpts {
        mark_nsfw: false,
        fix_titles: false,
        ..opts()
    };

    let err = run(&pinboard.cleanup_store(), Some(&reddit), &opts)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("1 bookmark(s) failed"), "{err}");
    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(
        updated[0].url,
        "https://old.reddit.com/r/rust/comments/b/y/"
    );
}

#[tokio::test]
async fn plans_the_tags_sync_writes_for_each_tag_config() {
    let with_tags = |tags: &[&str]| RedditConfig {
        tags: crate::test_support::strings(tags),
        ..RedditConfig::default()
    };
    let configs = [
        RedditConfig::default(),
        with_tags(&[]),
        with_tags(&[""]),
        with_tags(&["", "reddit"]),
        with_tags(&["reddit", "saved"]),
        with_tags(&["reddit", "rust"]),
        with_tags(&["subreddit"]),
        RedditConfig {
            subreddit_prefix: String::new(),
            ..RedditConfig::default()
        },
        RedditConfig {
            comment: String::new(),
            author_prefix: String::new(),
            flair_prefix: String::new(),
            media_types: vec![],
            ..RedditConfig::default()
        },
    ];
    let post = listing_entry(
        "t3",
        json!({ "name": "t3_a", "subreddit": "rust", "permalink": "/r/rust/comments/a/x/",
                "title": "T", "author": "alice", "link_flair_text": "Help Wanted",
                "post_hint": "image" }),
    );
    let comment = listing_entry(
        "t1",
        json!({ "name": "t1_c", "subreddit": "rust", "permalink": "/r/rust/comments/a/x/c/",
                "link_title": "T", "body": "hi", "author": "bob",
                "link_flair_text": "Help Wanted" }),
    );
    for config in configs {
        let opts = RedditCleanupOpts {
            config: config.clone(),
            ..opts()
        };
        // A comment's lookup returns its parent post too, as the real batch does.
        for saved in [post.clone(), comment.clone()] {
            let synced = saved
                .clone()
                .into_saved_item(&config.domain)
                .unwrap()
                .into_draft(&config)
                .unwrap()
                .bookmark;
            let reddit = FakeReddit {
                info: vec![post.clone(), saved],
                ..Default::default()
            };
            let pass = RedditCleanupPass {
                store: &FakePinboard::default(),
                info: fetch_post_info(Some(&reddit), &opts, std::slice::from_ref(&synced))
                    .await
                    .unwrap(),
                opts: &opts,
                keys: opts.reddit_keys(),
                collapse_hosts: HashMap::new(),
            };
            let mut want = synced.tags.clone();
            want.sort();

            for stored_tags in [Tags::default(), synced.tags.clone()] {
                let stored = Bookmark {
                    tags: stored_tags.clone(),
                    ..synced.clone()
                };
                let Plan::Bookmark(planned) = pass.plan(&stored).await.unwrap() else {
                    panic!("expected a planned bookmark for {config:?}");
                };
                assert_eq!(
                    planned.tags, want,
                    "{config:?}, {}, stored {stored_tags:?}",
                    synced.url
                );
            }
        }
    }
}

#[tokio::test]
async fn backfills_a_detail_tag_only_when_its_family_is_absent() {
    let pinboard = FakePinboard {
        all: vec![
            bookmark(
                "https://old.reddit.com/r/rust/comments/a/x/",
                "T",
                "reddit subreddit:rust reddit-flair:old",
            ),
            bookmark(
                "https://old.reddit.com/r/rust/comments/a/x/c/",
                "T",
                "reddit subreddit:rust",
            ),
        ],
        ..Default::default()
    };
    let reddit = FakeReddit {
        info: vec![
            listing_entry(
                "t3",
                json!({ "name": "t3_a", "subreddit": "rust",
                        "permalink": "/r/rust/comments/a/x/", "title": "T",
                        "author": "alice", "link_flair_text": "News" }),
            ),
            listing_entry(
                "t1",
                json!({ "name": "t1_c", "subreddit": "rust",
                        "permalink": "/r/rust/comments/a/x/c/", "author": "bob" }),
            ),
        ],
        ..Default::default()
    };

    run(&pinboard.cleanup_store(), Some(&reddit), &opts())
        .await
        .unwrap();

    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 2);
    // The stored flair stays; only the missing author family is filled in.
    assert_eq!(
        updated[0].tags,
        vec![
            "author:reddit:alice",
            "reddit",
            "reddit-flair:old",
            "subreddit:rust"
        ]
    );
    // The comment gets its own author, never the parent post's flair.
    assert_eq!(
        updated[1].tags,
        vec![
            "author:reddit:bob",
            "reddit",
            "reddit-comment",
            "subreddit:rust"
        ]
    );
}

#[tokio::test]
async fn backfills_only_the_comment_tag_without_a_lookup() {
    let seed = vec![
        bookmark(
            "https://old.reddit.com/r/rust/comments/a/x/",
            "T",
            "reddit subreddit:rust",
        ),
        bookmark(
            "https://old.reddit.com/r/rust/comments/a/x/c/",
            "T",
            "reddit subreddit:rust",
        ),
    ];
    let opts = RedditCleanupOpts {
        mark_nsfw: false,
        fix_titles: false,
        ..opts()
    };

    let (first_writes, stored) = run_and_store(seed, None, &opts).await;
    assert_eq!(first_writes, 1);
    assert_eq!(
        stored[1].tags,
        vec!["reddit", "reddit-comment", "subreddit:rust"]
    );
    let (second_writes, _) = run_and_store(stored, None, &opts).await;
    assert_eq!(second_writes, 0);
}

#[tokio::test]
async fn a_comment_missing_from_the_lookup_adds_nothing_and_does_not_fail() {
    let pinboard = FakePinboard {
        all: vec![bookmark(
            "https://old.reddit.com/r/rust/comments/a/x/c/",
            "T",
            "reddit subreddit:rust reddit-comment",
        )],
        ..Default::default()
    };
    let reddit = FakeReddit {
        info: vec![listing_entry(
            "t3",
            json!({ "name": "t3_a", "subreddit": "rust",
                    "permalink": "/r/rust/comments/a/x/", "title": "T",
                    "author": "alice", "link_flair_text": "News" }),
        )],
        ..Default::default()
    };

    run(&pinboard.cleanup_store(), Some(&reddit), &opts())
        .await
        .unwrap();

    assert!(
        pinboard.updated.borrow().is_empty(),
        "{:?}",
        pinboard.updated.borrow()
    );
}

/// One cleanup run over `seed`, returning how many bookmarks it wrote and the account as
/// Pinboard then stores it. Tags round-trip space-joined and whitespace-split, which drops
/// an empty tag.
async fn run_and_store(
    seed: Vec<Bookmark>,
    reddit: Option<&FakeReddit>,
    opts: &RedditCleanupOpts,
) -> (usize, Vec<Bookmark>) {
    let pinboard = FakePinboard {
        all: seed.clone(),
        ..Default::default()
    };
    run(&pinboard.cleanup_store(), reddit, opts).await.unwrap();
    let mut stored = crate::test_support::replay(&seed, &pinboard.ops.borrow());
    for bookmark in &mut stored {
        bookmark.tags = bookmark
            .tags
            .joined()
            .split_whitespace()
            .map(String::from)
            .collect();
    }
    (pinboard.updated.into_inner().len(), stored)
}

#[tokio::test]
async fn settles_after_one_run_when_base_tags_are_disabled() {
    for tags in [vec![], vec![String::new()]] {
        let opts = RedditCleanupOpts {
            config: RedditConfig {
                tags: tags.clone(),
                ..RedditConfig::default()
            },
            ..opts()
        };
        let seed = vec![
            bookmark("https://www.reddit.com/r/rust/comments/a/x/", "T", ""),
            bookmark(
                "https://old.reddit.com/r/rust/comments/b/y/",
                "T",
                "subreddit:rust",
            ),
        ];

        let (first_writes, stored) = run_and_store(seed, None, &opts).await;
        assert_eq!(first_writes, 1, "tags = {tags:?}");
        let (second_writes, _) = run_and_store(stored, None, &opts).await;
        assert_eq!(second_writes, 0, "tags = {tags:?}");
    }
}

#[tokio::test]
async fn settles_after_one_run_when_backfilling_from_a_lookup() {
    let seed = vec![
        bookmark("https://old.reddit.com/r/rust/comments/a/x/", "T", ""),
        bookmark("https://old.reddit.com/r/rust/comments/a/x/c/", "T", ""),
    ];
    let reddit = FakeReddit {
        info: vec![
            listing_entry(
                "t3",
                json!({ "name": "t3_a", "subreddit": "rust",
                        "permalink": "/r/rust/comments/a/x/", "title": "T",
                        "author": "alice", "link_flair_text": "News",
                        "post_hint": "image" }),
            ),
            listing_entry(
                "t1",
                json!({ "name": "t1_c", "subreddit": "rust",
                        "permalink": "/r/rust/comments/a/x/c/", "author": "bob" }),
            ),
        ],
        ..Default::default()
    };

    let (first_writes, stored) = run_and_store(seed, Some(&reddit), &opts()).await;
    assert_eq!(first_writes, 2);
    let (second_writes, _) = run_and_store(stored, Some(&reddit), &opts()).await;
    assert_eq!(second_writes, 0);
}

#[tokio::test]
async fn cuts_a_note_the_tool_wrote_for_a_new_tag() {
    // The whole note just fits, quoted or bare as the tool once wrote it. The flair tag
    // takes some of its room.
    for quoted in [true, false] {
        let post_with = |length: usize| {
            let selftext = "a".repeat(length);
            let note = if quoted {
                crate::htmltext::blockquote(&selftext)
            } else {
                selftext
            };
            self_post_bookmark("old.reddit.com", &note)
        };
        let pinboard = FakePinboard::trimming();
        let longest = (0..9000)
            .rev()
            .find(|&length| pinboard.fit(post_with(length)) == post_with(length))
            .expect("an empty post fits");
        let reddit = FakeReddit {
            info: vec![listing_entry(
                "t3",
                json!({ "name": "t3_a", "subreddit": "rust",
                        "permalink": "/r/rust/comments/a/x/", "title": "A real title",
                        "selftext": "a".repeat(longest), "link_flair_text": "discussion" }),
            )],
            ..Default::default()
        };

        let (writes, cleaned) = run_trimmed(vec![post_with(longest)], &reddit).await;
        assert_eq!(writes, 1, "quoted: {quoted}");
        assert!(cleaned[0].tags.has("reddit-flair:discussion"));
        assert!(cleaned[0].note.ends_with(TRUNCATION_MARKER));
        let (writes, _) = run_trimmed(cleaned, &reddit).await;
        assert_eq!(writes, 0, "quoted: {quoted}: the cut settles");
    }
}

#[tokio::test]
async fn leaves_reddits_other_sites_alone() {
    let others = [
        "https://developers.reddit.com/docs/quickstart",
        "https://support.reddit.com/hc/en-us/articles/1",
    ];
    let pinboard = FakePinboard {
        all: others
            .into_iter()
            .chain([
                "https://de.reddit.com/r/rust/",
                "https://rust.reddit.com/over18?dest=https%3A%2F%2Fwww.reddit.com%2Fr%2Fgo%2F",
            ])
            .map(stored_at)
            .collect(),
        ..Default::default()
    };

    run(
        &pinboard.cleanup_store(),
        Some(&FakeReddit::default()),
        &opts(),
    )
    .await
    .unwrap();

    assert_eq!(
        pinboard.updated_urls(),
        [
            "https://old.reddit.com/r/rust/",
            "https://old.reddit.com/r/go/"
        ],
        "only the forum's are moved and tagged"
    );
}
