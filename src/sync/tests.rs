use std::num::NonZeroUsize;

use super::*;
use crate::source::{page_is_caught_up, DedupKey, Source, SourceError, UrlKey};
use crate::test_support::{
    listing_entry, replay, stored_at as bookmark, tag_list, FakePinboard, FakeReddit,
};
use crate::timefmt::from_unix;
use serde_json::json;
use url::Url;

const EPOCH: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;

/// A source serving streams of pages, each newest first, concatenated in order as
/// HackerNews serves stories then comments. Its incremental read stops each stream at its
/// first caught-up page; its dedup key is the URL.
struct PagedSource {
    streams: Vec<Vec<Vec<BookmarkDraft>>>,
}

impl PagedSource {
    fn single(pages: Vec<Vec<BookmarkDraft>>) -> Self {
        Self {
            streams: vec![pages],
        }
    }
}

impl UrlKey for PagedSource {
    fn dedup_key(&self, url: &Url) -> Option<DedupKey> {
        Some(url.as_str().into())
    }
}

impl Source for PagedSource {
    async fn fetch(&self) -> Result<Vec<BookmarkDraft>, SourceError> {
        Ok(self.streams.concat().concat())
    }

    async fn fetch_incremental(
        &self,
        synced_keys: &HashSet<DedupKey>,
    ) -> Result<Vec<BookmarkDraft>, SourceError> {
        let mut drafts = Vec::new();
        for stream in &self.streams {
            for page in stream {
                drafts.extend(page.iter().cloned());
                if page_is_caught_up(page.len(), page, synced_keys) {
                    break;
                }
            }
        }
        Ok(drafts)
    }
}

fn tagged_draft(url: &str, tag: &str) -> BookmarkDraft {
    BookmarkDraft {
        bookmark: Bookmark {
            tags: tag_list(&[tag]),
            ..bookmark(url)
        },
        dedup_key: url.into(),
    }
}

fn draft(url: &str) -> BookmarkDraft {
    BookmarkDraft {
        bookmark: bookmark(url),
        dedup_key: url.into(),
    }
}

fn post(name: &str, permalink: &str) -> crate::reddit::model::RedditListingEntry {
    listing_entry("t3", post_data(name, permalink))
}

fn post_at(
    name: &str,
    permalink: &str,
    created_utc: i64,
) -> crate::reddit::model::RedditListingEntry {
    let mut data = post_data(name, permalink);
    data["created_utc"] = json!(created_utc);
    listing_entry("t3", data)
}

fn post_data(name: &str, permalink: &str) -> serde_json::Value {
    json!({ "name": name, "subreddit": "rust", "permalink": permalink, "title": "T" })
}

fn settings(use_post_date: bool, max_age_days: u64, limit: Option<NonZeroUsize>) -> JobSettings {
    JobSettings {
        limit: limit.map_or(SyncLimit::All, SyncLimit::Max),
        read_later: false,
        public: false,
        dates: DateOpts {
            use_post_date,
            max_age_days,
            stale_to_now: false,
        },
    }
}

#[tokio::test]
async fn filter_new_skips_present_then_write_adds_the_rest() {
    let reddit = FakeReddit {
        saved: vec![
            post("t3_a", "/r/rust/comments/a/x/"),
            post("t3_b", "/r/rust/comments/b/y/"),
        ],
        ..Default::default()
    };
    // Post a is already on Pinboard (any reddit host/case matches via RedditKeys).
    let existing = vec![bookmark("https://www.reddit.com/r/Rust/comments/a/x/")];

    let drafts = reddit.fetch().await.unwrap();
    let new = filter_new(&reddit, drafts, &existing);
    assert_eq!(new.len(), 1);
    assert_eq!(
        new[0].bookmark.url.as_str(),
        "https://old.reddit.com/r/rust/comments/b/y/"
    );
    assert_eq!(new[0].bookmark.tags, vec!["reddit", "subreddit:rust"]);

    let pinboard = FakePinboard::default();
    let outcome = write_drafts(&pinboard, &new, WriteMode::Live).await;
    assert_eq!(outcome.written, 1);
    assert_eq!(outcome.failed, 0);
    assert_eq!(pinboard.added.borrow().len(), 1);
}

#[tokio::test]
async fn present_bookmark_with_unparseable_time_still_dedups() {
    // A stored `time` that won't parse reads back as no timestamp. Missing from the dedup
    // set, the bookmark would be re-added, clobbering its date, title, tags and notes.
    let reddit = FakeReddit {
        saved: vec![post("t3_a", "/r/rust/comments/a/x/")],
        ..Default::default()
    };
    let stored = Bookmark::try_from(crate::pinboard::PinboardBookmark {
        url: "https://www.reddit.com/r/Rust/comments/a/x/".into(),
        description: "T".into(),
        extended: String::new(),
        tags: String::new(),
        time: "not a date".into(),
        shared: "no".into(),
        toread: "no".into(),
    })
    .unwrap();
    assert_eq!(stored.timestamp, None);

    let drafts = reddit.fetch().await.unwrap();
    let new = filter_new(&reddit, drafts, &[stored]);
    assert!(new.is_empty(), "{new:?}");
}

#[tokio::test]
async fn dry_run_writes_nothing() {
    let reddit = FakeReddit {
        saved: vec![post("t3_a", "/r/rust/comments/a/x/")],
        ..Default::default()
    };
    let new = filter_new(&reddit, reddit.fetch().await.unwrap(), &[]);
    let pinboard = FakePinboard::default();
    let outcome = write_drafts(&pinboard, &new, WriteMode::DryRun).await;
    assert_eq!(outcome.written, 0);
    assert!(
        pinboard.added.borrow().is_empty(),
        "{:?}",
        pinboard.added.borrow()
    );
}

/// What an operator reads before a real run: each draft's URL, then its title, a one-line
/// excerpt of its notes, its tags and its date, the last two only when it has them.
#[tokio::test]
async fn a_dry_run_previews_each_draft() {
    let draft = |bookmark: Bookmark| BookmarkDraft {
        dedup_key: bookmark.url.as_str().into(),
        bookmark,
    };
    let drafts = [
        draft(Bookmark {
            title: "Dated".into(),
            note: "first line\n\n  second line".into(),
            tags: tag_list(&["a", "b"]),
            timestamp: from_unix(1_577_836_800),
            ..bookmark("https://a.test/")
        }),
        draft(Bookmark {
            title: "Bare".into(),
            ..bookmark("https://b.test/")
        }),
    ];

    let (_, out) = crate::test_support::capturing_stdout(write_drafts(
        &FakePinboard::default(),
        &drafts,
        WriteMode::DryRun,
    ))
    .await;

    assert_eq!(
        out,
        "[dry-run] https://a.test/\n\
         \x20         title: Dated\n\
         \x20         notes: first line second line\n\
         \x20         tags:  [a b]\n\
         \x20         date:  2020-01-01T00:00:00Z\n\
         [dry-run] https://b.test/\n\
         \x20         title: Bare\n\
         \x20         tags:  []\n"
    );
}

#[tokio::test]
async fn write_drafts_passes_each_drafts_toread_and_shared() {
    let draft = |url: &str, toread: bool, shared: bool| BookmarkDraft {
        bookmark: Bookmark {
            title: "T".into(),
            public: shared,
            read_later: toread,
            ..bookmark(url)
        },
        dedup_key: url.into(),
    };
    let drafts = vec![
        draft("https://a.test/", true, true),
        draft("https://b.test/", false, false),
    ];
    let pinboard = FakePinboard::default();
    assert_eq!(
        write_drafts(&pinboard, &drafts, WriteMode::Live).await,
        WriteTally {
            written: drafts.len(),
            failed: 0
        }
    );
    let added = pinboard.added.borrow();
    assert_eq!(added.len(), 2);
    assert!(added[0].toread && added[0].shared);
    assert!(!added[1].toread && !added[1].shared);
}

#[tokio::test]
async fn write_drafts_sends_post_date_as_dt_when_set() {
    let draft = |url: &str, post_date: Option<i64>| BookmarkDraft {
        bookmark: Bookmark {
            title: "T".into(),
            timestamp: post_date.and_then(crate::timefmt::from_unix),
            ..bookmark(url)
        },
        dedup_key: url.into(),
    };
    let drafts = vec![
        draft("https://a.test/", Some(1_292_096_882)),
        draft("https://b.test/", None),
    ];
    let pinboard = FakePinboard::default();
    assert_eq!(
        write_drafts(&pinboard, &drafts, WriteMode::Live).await,
        WriteTally {
            written: drafts.len(),
            failed: 0
        }
    );
    let added = pinboard.added.borrow();
    assert_eq!(added[0].dt, "2010-12-11T19:48:02Z");
    assert_eq!(added[1].dt, "");
}

#[tokio::test]
async fn caller_can_cap_the_number_written() {
    let reddit = FakeReddit {
        saved: vec![
            post("t3_a", "/r/rust/comments/a/"),
            post("t3_b", "/r/rust/comments/b/"),
            post("t3_c", "/r/rust/comments/c/"),
        ],
        ..Default::default()
    };
    let mut new = filter_new(&reddit, reddit.fetch().await.unwrap(), &[]);
    assert_eq!(new.len(), 3);
    new.truncate(2);
    let pinboard = FakePinboard::default();
    let outcome = write_drafts(&pinboard, &new, WriteMode::Live).await;
    assert_eq!(outcome.written, 2);
    assert_eq!(pinboard.added.borrow().len(), 2);
}

#[tokio::test]
async fn prepare_new_drafts_stamps_flags_and_clears_dates_outside_the_age_cap() {
    let now = 1_700_000_000;
    let reddit = FakeReddit {
        saved: vec![
            post_at("t3_recent", "/r/rust/comments/recent/", now - 5 * 86_400),
            post_at("t3_old", "/r/rust/comments/old/", now - 60 * 86_400),
        ],
        ..Default::default()
    };
    let job = JobSettings {
        limit: SyncLimit::All,
        read_later: true,
        public: true,
        dates: DateOpts {
            use_post_date: true,
            max_age_days: 30,
            stale_to_now: false,
        },
    };
    let drafts = reddit.fetch().await.unwrap();
    let new = prepare_new_drafts(&reddit, drafts, &[], &job, from_unix(now).unwrap());
    assert_eq!(new.len(), 2);
    assert!(new
        .iter()
        .all(|d| d.bookmark.read_later && d.bookmark.public));
    let find = |needle: &str| {
        new.iter()
            .find(|d| d.bookmark.url.as_str().contains(needle))
            .unwrap()
    };
    // Within the cap: source date kept. Outside: cleared so Pinboard uses "now".
    assert_eq!(
        find("comments/recent")
            .bookmark
            .timestamp
            .unwrap()
            .unix_timestamp(),
        now - 5 * 86_400
    );
    assert_eq!(find("comments/old").bookmark.timestamp, None);
}

#[tokio::test]
async fn prepare_new_drafts_clears_all_dates_when_use_post_date_off() {
    let now = 1_700_000_000;
    let reddit = FakeReddit {
        saved: vec![post_at("t3_a", "/r/rust/comments/a/", now - 5 * 86_400)],
        ..Default::default()
    };
    let new = prepare_new_drafts(
        &reddit,
        reddit.fetch().await.unwrap(),
        &[],
        &settings(false, 30, None),
        from_unix(now).unwrap(),
    );
    assert_eq!(new.len(), 1);
    assert_eq!(new[0].bookmark.timestamp, None);
}

#[tokio::test]
async fn prepare_new_drafts_truncates_to_the_per_job_limit() {
    let reddit = FakeReddit {
        saved: vec![
            post("t3_a", "/r/rust/comments/a/"),
            post("t3_b", "/r/rust/comments/b/"),
            post("t3_c", "/r/rust/comments/c/"),
        ],
        ..Default::default()
    };
    let all = prepare_new_drafts(
        &reddit,
        reddit.fetch().await.unwrap(),
        &[],
        &settings(false, 30, None),
        EPOCH,
    );
    assert_eq!(all.len(), 3);
    let capped = prepare_new_drafts(
        &reddit,
        reddit.fetch().await.unwrap(),
        &[],
        &settings(false, 30, NonZeroUsize::new(2)),
        EPOCH,
    );
    assert_eq!(capped.len(), 2);
}

#[tokio::test]
async fn prepare_new_drafts_dedups_within_the_batch_before_applying_the_limit() {
    // Deduped after the limit, a duplicate would take a slot and crowd out a new item.
    let draft = |url: &str, key: &str| BookmarkDraft {
        bookmark: Bookmark {
            title: "T".into(),
            ..bookmark(url)
        },
        dedup_key: key.into(),
    };
    let drafts = vec![
        draft("http://example.com/x", "k"),
        draft("https://example.com/x", "k"),
        draft("https://distinct.test/", "kB"),
    ];
    let new = prepare_new_drafts(
        &FakeReddit::default(),
        drafts,
        &[],
        &settings(false, 30, NonZeroUsize::new(2)),
        EPOCH,
    );
    let keys: Vec<&str> = new.iter().map(|d| d.dedup_key.as_str()).collect();
    assert_eq!(keys, vec!["kB", "k"]);
    assert_eq!(new[1].bookmark.url.as_str(), "http://example.com/x");
}

#[tokio::test]
async fn merge_deduped_writes_a_url_shared_across_jobs_once() {
    let reddit = FakeReddit {
        saved: vec![post("t3_a", "/r/rust/comments/a/x/")],
        ..Default::default()
    };
    let job = settings(false, 30, None);
    let one = prepare_new_drafts(&reddit, reddit.fetch().await.unwrap(), &[], &job, EPOCH);
    let two = prepare_new_drafts(&reddit, reddit.fetch().await.unwrap(), &[], &job, EPOCH);
    assert_eq!(one.len(), 1);
    assert_eq!(two.len(), 1);

    let merged = merge_deduped(vec![one, two]);
    assert_eq!(merged.len(), 1);

    let pinboard = FakePinboard::default();
    let outcome = write_drafts(&pinboard, &merged, WriteMode::Live).await;
    assert_eq!(outcome.written, 1);
    assert_eq!(pinboard.added.borrow().len(), 1);
}

#[tokio::test]
async fn merge_deduped_collapses_drafts_sharing_a_dedup_key_with_differing_urls() {
    // Like two HN favorites of one article over http and https, which a first run must not
    // save as two bookmarks.
    let draft = |url: &str, key: &str| BookmarkDraft {
        bookmark: Bookmark {
            title: "T".into(),
            ..bookmark(url)
        },
        dedup_key: key.into(),
    };
    let merged = merge_deduped(vec![
        vec![draft("http://example.com/x", "hn:1")],
        vec![draft("https://example.com/x", "hn:1")],
    ]);
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].bookmark.url.as_str(), "http://example.com/x");
}

#[tokio::test]
async fn merge_deduped_keeps_drafts_with_distinct_dedup_keys() {
    let draft = |url: &str, key: &str| BookmarkDraft {
        bookmark: Bookmark {
            title: "T".into(),
            ..bookmark(url)
        },
        dedup_key: key.into(),
    };
    let merged = merge_deduped(vec![
        vec![draft("https://a.test/", "hn:1")],
        vec![draft("https://b.test/", "hn:2")],
    ]);
    assert_eq!(merged.len(), 2);
}

#[tokio::test]
async fn write_drafts_logs_and_skips_a_failing_bookmark() {
    let draft = |url: &str| BookmarkDraft {
        bookmark: Bookmark {
            title: "T".into(),
            ..bookmark(url)
        },
        dedup_key: url.into(),
    };
    let drafts = vec![
        draft("https://a.test/"),
        draft("https://bad.test/"),
        draft("https://c.test/"),
    ];
    let mut pinboard = FakePinboard::default();
    pinboard.fail_add_urls.insert("https://bad.test/".into());

    let outcome = write_drafts(&pinboard, &drafts, WriteMode::Live).await;
    assert_eq!(outcome.written, 2);
    assert_eq!(outcome.failed, 1);
    assert_eq!(
        pinboard.added_urls(),
        ["https://a.test/", "https://c.test/"]
    );
}

#[tokio::test]
async fn new_drafts_are_written_oldest_first() {
    let source = PagedSource::single(vec![
        vec![draft("https://c.test/"), draft("https://b.test/")],
        vec![draft("https://a.test/")],
    ]);
    let new = prepare_new_drafts(
        &source,
        source.fetch().await.unwrap(),
        &[],
        &settings(false, 30, None),
        EPOCH,
    );
    let pinboard = FakePinboard::default();
    assert_eq!(
        write_drafts(&pinboard, &new, WriteMode::Live).await,
        WriteTally {
            written: new.len(),
            failed: 0
        }
    );
    assert_eq!(
        pinboard.added_urls(),
        ["https://a.test/", "https://b.test/", "https://c.test/"]
    );
}

#[tokio::test]
async fn a_capped_job_writes_its_newest_drafts_oldest_first() {
    let source = PagedSource::single(vec![vec![
        draft("https://d.test/"),
        draft("https://c.test/"),
        draft("https://b.test/"),
        draft("https://a.test/"),
    ]]);
    let new = prepare_new_drafts(
        &source,
        source.fetch().await.unwrap(),
        &[],
        &settings(false, 30, NonZeroUsize::new(2)),
        EPOCH,
    );
    let pinboard = FakePinboard::default();
    assert_eq!(
        write_drafts(&pinboard, &new, WriteMode::Live).await,
        WriteTally {
            written: new.len(),
            failed: 0
        }
    );
    assert_eq!(
        pinboard.added_urls(),
        ["https://c.test/", "https://d.test/"]
    );
}

/// For every point at which a first `auto` sync of `source` could be killed, a second,
/// uninterrupted one writes everything the first didn't.
async fn assert_any_interrupted_backfill_resumes(source: &PagedSource) {
    let mut every_url: Vec<String> = source
        .fetch()
        .await
        .unwrap()
        .iter()
        .map(|d| d.bookmark.url.to_string())
        .collect();
    every_url.sort();
    for killed_after in 0..every_url.len() {
        assert_eq!(
            write_after_interrupting(source, killed_after).await,
            every_url,
            "killed after {killed_after} writes"
        );
    }
}

/// Run an `auto` sync of `source` that is killed after `killed_after` writes, then a
/// second, uninterrupted one, and return every URL written across both, sorted.
async fn write_after_interrupting(source: &PagedSource, killed_after: usize) -> Vec<String> {
    let job = settings(false, 30, None);
    let pinboard = FakePinboard::default();

    let first_run = prepare_new_drafts(
        source,
        source.fetch_incremental(&HashSet::new()).await.unwrap(),
        &[],
        &job,
        EPOCH,
    );
    assert_eq!(
        write_drafts(&pinboard, &first_run[..killed_after], WriteMode::Live).await,
        WriteTally {
            written: killed_after,
            failed: 0
        }
    );

    let account = replay(&[], &pinboard.ops.borrow());
    let second_run = prepare_new_drafts(
        source,
        source
            .fetch_incremental(&source.synced_keys(&account))
            .await
            .unwrap(),
        &account,
        &job,
        EPOCH,
    );
    assert_eq!(
        write_drafts(&pinboard, &second_run, WriteMode::Live).await,
        WriteTally {
            written: second_run.len(),
            failed: 0
        }
    );

    let mut written = pinboard.added_urls();
    written.sort();
    written
}

#[tokio::test]
async fn the_run_after_an_interrupted_backfill_writes_the_rest() {
    let source = PagedSource::single(vec![
        vec![draft("https://e.test/"), draft("https://d.test/")],
        vec![draft("https://c.test/"), draft("https://b.test/")],
        vec![draft("https://a.test/")],
    ]);
    assert_any_interrupted_backfill_resumes(&source).await;
}

#[tokio::test]
async fn the_run_after_an_interrupted_backfill_writes_the_rest_of_both_hn_streams() {
    let source = PagedSource {
        streams: vec![
            vec![
                vec![draft("https://s4.test/"), draft("https://s3.test/")],
                vec![draft("https://s2.test/"), draft("https://s1.test/")],
            ],
            vec![
                vec![draft("https://c4.test/"), draft("https://c3.test/")],
                vec![draft("https://c2.test/"), draft("https://c1.test/")],
            ],
        ],
    };
    assert_any_interrupted_backfill_resumes(&source).await;
}

#[tokio::test]
async fn jobs_are_written_in_turn_each_oldest_first_and_the_earlier_keeps_a_shared_item() {
    let job = settings(false, 30, None);
    let first_job = PagedSource::single(vec![vec![
        draft("https://a2.test/"),
        tagged_draft("https://shared.test/", "first"),
        draft("https://a1.test/"),
    ]]);
    let second_job = PagedSource::single(vec![vec![
        tagged_draft("https://shared.test/", "second"),
        draft("https://b1.test/"),
    ]]);
    let mut per_job = Vec::new();
    for source in [&first_job, &second_job] {
        per_job.push(prepare_new_drafts(
            source,
            source.fetch().await.unwrap(),
            &[],
            &job,
            EPOCH,
        ));
    }
    let pinboard = FakePinboard::default();
    let merged = merge_deduped(per_job);
    assert_eq!(
        write_drafts(&pinboard, &merged, WriteMode::Live).await,
        WriteTally {
            written: merged.len(),
            failed: 0
        }
    );

    assert_eq!(
        pinboard.added_urls(),
        [
            "https://a1.test/",
            "https://shared.test/",
            "https://a2.test/",
            "https://b1.test/",
        ]
    );
    assert_eq!(pinboard.added.borrow()[1].tags, ["first"]);
}
