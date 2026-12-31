use super::*;
use crate::test_support::{FakePinboard, strings, tag_list, url};

/// What a write that landed did.
fn landed(outcome: WriteOutcome) -> Written {
    let WriteOutcome::Written(written) = outcome else {
        panic!("nothing was written: {outcome:?}");
    };
    written
}

/// A stored bookmark at `url`, titled "T", with `note`.
fn at(url: &str, note: &str) -> Bookmark {
    Bookmark {
        title: "T".into(),
        note: note.into(),
        ..crate::test_support::stored_at(url)
    }
}

#[tokio::test]
async fn a_merge_reports_the_write_and_every_delete_that_landed() {
    let pinboard = FakePinboard::default();
    let old_a = url("https://old-a/");
    let old_b = url("https://old-b/");

    let out = pinboard
        .apply_merge(&at("https://target/", ""), &[&old_a, &old_b])
        .await;
    let out = landed(out);

    assert_eq!(out.deleted, vec![old_a, old_b]);
    assert!(out.delete_error.is_none(), "{:?}", out.delete_error);
}

#[tokio::test]
async fn a_merge_never_deletes_its_own_target() {
    // Deleting the target as absorbed would undo the write. Callers exclude it from
    // `old_urls`, but the guard makes this public default method safe with anything.
    let pinboard = FakePinboard::default();
    let target = url("https://target/");
    let absorbed = url("https://absorbed/");

    let outcome = pinboard
        .apply_merge(&at("https://target/", ""), &[&target, &absorbed])
        .await;
    let outcome = landed(outcome);

    assert!(outcome.delete_error.is_none(), "{:?}", outcome.delete_error);
    assert_eq!(outcome.deleted, vec![absorbed]);
    assert_eq!(
        *pinboard.deleted.borrow(),
        strings(&["https://absorbed/"]),
        "the target must not even be attempted"
    );
}

#[tokio::test]
async fn a_merge_returns_the_first_delete_error_and_still_tries_the_rest() {
    // Later errors are only logged. The caller reports the one it gets verbatim, so it must
    // name the URL that first went wrong.
    let pinboard = FakePinboard {
        fail_delete_urls: ["https://a/".to_owned(), "https://b/".to_owned()]
            .into_iter()
            .collect(),
        ..FakePinboard::default()
    };
    let a = url("https://a/");
    let b = url("https://b/");
    let c = url("https://c/");

    let target = at("https://target/", "");
    let (outcome, logs) =
        crate::test_support::capturing_logs(pinboard.apply_merge(&target, &[&a, &b, &c])).await;

    let warnings = crate::test_support::warnings(&logs);
    let [warning] = warnings.as_slice() else {
        panic!("expected one warning, got {warnings:?}");
    };
    assert_eq!(
        warning.matches("deleting absorbed URL").count(),
        1,
        "{warning}"
    );
    assert!(warning.contains("https://b/"), "{warning}");
    let outcome = landed(outcome);

    let reported = outcome
        .delete_error
        .expect("the caller still sees a failure");
    assert!(
        format!("{reported:#}").contains("https://a/"),
        "the first failure is the one reported, not the last: {reported:#}"
    );
    assert_eq!(outcome.deleted, vec![c], "and the one that worked landed");
    assert_eq!(
        *pinboard.deleted.borrow(),
        strings(&["https://a/", "https://b/", "https://c/"]),
        "every absorbed URL is still attempted"
    );
}

#[tokio::test]
async fn a_failed_delete_does_not_strand_the_remaining_absorbed_urls() {
    // Absorbed URLs are independent, and the caller must still learn the write landed so it
    // doesn't treat the target as untouched.
    let old_a = url("https://old-a/");
    let old_b = url("https://old-b/");
    let old_c = url("https://old-c/");
    let pinboard = FakePinboard {
        fail_delete_urls: [old_b.to_string()].into_iter().collect(),
        ..Default::default()
    };

    let out = pinboard
        .apply_merge(&at("https://target/", ""), &[&old_a, &old_b, &old_c])
        .await;
    let out = landed(out);

    assert_eq!(
        out.deleted,
        vec![old_a, old_c],
        "the delete after the failing one must still be attempted"
    );
    assert!(out.delete_error.is_some());
}

#[tokio::test]
async fn a_failed_write_reports_nothing_written_and_deletes_nothing() {
    let pinboard = FakePinboard {
        fail_update_urls: ["https://target/".to_owned()].into_iter().collect(),
        ..Default::default()
    };
    let old = url("https://old/");

    let out = pinboard
        .apply_merge(&at("https://target/", ""), &[&old])
        .await;

    assert!(matches!(out, WriteOutcome::Failed(_)), "{out:?}");
    assert!(
        pinboard.deleted.borrow().is_empty(),
        "{:?}",
        pinboard.deleted.borrow()
    );
}

#[tokio::test]
async fn the_snapshot_reflects_this_runs_writes() {
    // A later pass plans from the snapshot, so it must show what an earlier pass wrote.
    let pinboard = FakePinboard::default();
    let store = CleanupStore::new(
        &pinboard,
        AccountView::new(vec![at("https://a/", "seed")]),
        WriteMode::Live,
        OnDuplicate::Merge,
    );
    let stored = store.update(&at("https://a/", "written")).await.unwrap();
    assert_eq!(stored, UpdateOutcome::Written);

    let all = store.snapshot(|_| true);

    assert_eq!(all.len(), 1);
    assert_eq!(all[0].note, "written");
}

#[tokio::test]
async fn the_snapshot_keeps_what_a_refused_write_left() {
    let pinboard = FakePinboard {
        too_long_urls: ["https://a/".to_owned()].into(),
        ..FakePinboard::default()
    };
    let store = CleanupStore::new(
        &pinboard,
        AccountView::new(vec![at("https://a/", "seed")]),
        WriteMode::Live,
        OnDuplicate::Merge,
    );
    let stored = store.update(&at("https://a/", "written")).await.unwrap();

    assert_eq!(stored, UpdateOutcome::TooLong);
    assert_eq!(store.snapshot(|_| true)[0].note, "seed");
}

#[tokio::test]
async fn a_refused_merge_deletes_nothing() {
    let pinboard = FakePinboard {
        too_long_urls: ["https://a/".to_owned()].into(),
        ..FakePinboard::default()
    };
    let absorbed = url("https://b/");

    let out = pinboard
        .apply_merge(&at("https://a/", "merged"), &[&absorbed])
        .await;

    assert!(matches!(out, WriteOutcome::TooLong), "{out:?}");
    assert!(pinboard.deleted.borrow().is_empty());
}

#[tokio::test]
async fn a_refused_move_keeps_its_old_url() {
    let pinboard = FakePinboard {
        too_long_urls: ["https://a/".to_owned()].into(),
        ..FakePinboard::default()
    };
    let old = url("https://b/");

    let out = pinboard
        .apply_update(&at("https://a/", "moved"), Some(&old))
        .await;

    assert!(matches!(out, WriteOutcome::TooLong), "{out:?}");
    assert!(pinboard.deleted.borrow().is_empty());
}

#[test]
fn a_snapshot_holds_only_what_keep_accepts_in_order() {
    let pinboard = FakePinboard::default();
    let store = CleanupStore::new(
        &pinboard,
        AccountView::new(vec![
            at("https://c/", "1"),
            at("https://a/", "2"),
            at("https://b/", "3"),
        ]),
        WriteMode::Live,
        OnDuplicate::Merge,
    );

    let kept = store.snapshot(|bookmark| bookmark.note != "2");

    let notes: Vec<&str> = kept.iter().map(|bookmark| bookmark.note.as_str()).collect();
    assert_eq!(notes, ["1", "3"]);
}

#[tokio::test]
async fn a_write_is_visible_to_the_next_read_without_refetching() {
    // A later pass asking what occupies a URL gets what an earlier pass put there.
    let fake = FakePinboard::default();
    let store = CleanupStore::new(
        &fake,
        AccountView::new(vec![at("https://a/", "old")]),
        WriteMode::Live,
        OnDuplicate::Merge,
    );

    let out = store
        .apply_update(&at("https://b/", "new"), Some(&url("https://a/")))
        .await;
    assert!(landed(out).delete_error.is_none());

    assert_eq!(store.resident(&url("https://b/")).unwrap().note, "new");
    assert_eq!(store.resident(&url("https://a/")), None);
    assert_eq!(fake.updated.borrow().len(), 1);
}

#[tokio::test]
async fn a_dry_run_updates_the_view_but_writes_nothing() {
    // A preview must show what a later pass changes because an earlier one wrote.
    let fake = FakePinboard::default();
    let store = CleanupStore::new(
        &fake,
        AccountView::new(vec![at("https://a/", "old")]),
        WriteMode::DryRun,
        OnDuplicate::Merge,
    );

    let out = store
        .apply_update(&at("https://b/", "new"), Some(&url("https://a/")))
        .await;
    assert!(landed(out).delete_error.is_none());

    assert!(store.resident(&url("https://b/")).is_some());
    assert_eq!(store.resident(&url("https://a/")), None);
    assert!(fake.updated.borrow().is_empty(), "dry run must not write");
    assert!(fake.deleted.borrow().is_empty(), "dry run must not delete");
}

/// An add goes through the view like an update: sent only in a live run, seen in both.
#[tokio::test]
async fn an_add_is_sent_only_live_and_seen_either_way() {
    for (mode, sent) in [(WriteMode::Live, 1), (WriteMode::DryRun, 0)] {
        let fake = FakePinboard::default();
        let store = CleanupStore::new(
            &fake,
            AccountView::new(Vec::new()),
            mode,
            OnDuplicate::Merge,
        );

        store.add(&at("https://new/", "note")).await.expect("adds");

        assert_eq!(fake.added.borrow().len(), sent, "{mode:?}");
        assert!(store.resident(&url("https://new/")).is_some(), "{mode:?}");
    }
}

#[tokio::test]
async fn a_failed_write_leaves_the_view_alone() {
    let fake = FakePinboard {
        fail_update_urls: ["https://b/".to_owned()].into_iter().collect(),
        ..Default::default()
    };
    let store = CleanupStore::new(
        &fake,
        AccountView::new(vec![at("https://a/", "old")]),
        WriteMode::Live,
        OnDuplicate::Merge,
    );

    let out = store
        .apply_update(&at("https://b/", "new"), Some(&url("https://a/")))
        .await;

    assert!(matches!(out, WriteOutcome::Failed(_)), "{out:?}");
    assert_eq!(store.resident(&url("https://b/")), None);
    assert!(
        store.resident(&url("https://a/")).is_some(),
        "the old URL was never deleted, so it is still there"
    );
}

#[test]
fn preserves_posts_all_order_across_writes_and_deletes() {
    // A merge takes the first member's note verbatim, so iteration order decides which note
    // survives and must not vary run to run.
    let mut view = AccountView::new(vec![at("https://c/", ""), at("https://a/", "")]);
    assert_eq!(urls(&view), vec!["https://c/", "https://a/"]);

    view.insert(&at("https://c/", "updated"));
    assert_eq!(urls(&view), vec!["https://c/", "https://a/"]);

    view.insert(&at("https://b/", ""));
    assert_eq!(urls(&view), vec!["https://c/", "https://a/", "https://b/"]);

    view.insert(&at("https://d/", ""));
    view.remove(&url("https://a/"));
    assert_eq!(urls(&view), vec!["https://c/", "https://b/", "https://d/"]);
}

#[test]
fn reinserting_a_removed_url_does_not_duplicate_it() {
    // A tombstone left in the order would make `iter()` yield the reinserted URL twice.
    let mut view = AccountView::new(vec![at("https://a/", ""), at("https://b/", "")]);
    view.remove(&url("https://a/"));
    view.insert(&at("https://a/", "back"));

    assert_eq!(urls(&view), vec!["https://b/", "https://a/"]);
}

#[test]
fn insert_upserts_and_remove_drops() {
    let mut view = AccountView::new(vec![at("https://a/", "old"), at("https://b/", "")]);
    view.insert(&at("https://a/", "new"));
    view.remove(&url("https://b/"));

    assert_eq!(view.get(&url("https://a/")).unwrap().note, "new");
    assert_eq!(view.get(&url("https://b/")), None);
    assert_eq!(view.iter().count(), 1);
}

/// `Url::parse` drops a default port, so what Pinboard holds as two bookmarks can parse to
/// one URL.
#[test]
fn a_url_held_twice_is_known_as_such_and_in_no_snapshot() {
    let view = AccountView::new(vec![
        at("https://dup.example/", "first"),
        at("https://once.example/", ""),
        at("https://dup.example:443/", "second"),
    ]);
    let fake = FakePinboard::default();
    let store = CleanupStore::new(&fake, view, WriteMode::Live, OnDuplicate::Merge);

    let dup = url("https://dup.example/");
    assert!(store.is_held_twice(&dup));
    assert!(!store.is_held_twice(&url("https://once.example/")));
    assert_eq!(store.resident(&dup).unwrap().note, "first");
    let snapshot = store.snapshot(|_| true);
    assert_eq!(snapshot, [at("https://once.example/", "")]);
}

fn urls(view: &AccountView) -> Vec<String> {
    view.iter().map(|b| b.url.to_string()).collect()
}

fn bookmark() -> Bookmark {
    Bookmark {
        title: "Title".into(),
        note: "note".into(),
        tags: tag_list(&["a", "b"]),
        ..crate::test_support::stored_at("https://example.com/")
    }
}

#[test]
fn diff_compares_timestamps_by_instant_not_by_rendering() {
    // The same moment written in two zones renders differently but is not a change;
    // treating it as one would rewrite the bookmark every run.
    let mut stored = bookmark();
    stored.timestamp = crate::timefmt::parse_rfc3339("2020-01-01T00:00:00Z");
    let mut plan = stored.clone();
    plan.timestamp = crate::timefmt::parse_rfc3339("2020-01-01T01:00:00+01:00");
    assert_eq!(stored.timestamp, plan.timestamp);
    assert!(
        stored.diff(&plan).is_empty(),
        "an equivalent time in another offset is not a change"
    );
}

#[test]
fn diff_ignores_privacy_flags() {
    let stored = bookmark();
    let planned = Bookmark {
        public: true,
        read_later: true,
        ..bookmark()
    };
    assert_eq!(stored.diff(&planned), []);
}
