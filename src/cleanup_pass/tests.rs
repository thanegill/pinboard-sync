#![expect(
    clippy::string_slice,
    reason = "a test's slice off a char boundary fails the test, as indexing may in tests"
)]

use super::*;
use crate::bookmark::{AccountState, AccountView, CleanupStore, OnDuplicate, WriteMode};
use crate::pinboard::TRUNCATION_MARKER;
use crate::test_support::{stored_at, strings, tag_list, url as u, FakePinboard, Op, NO_DATING};
use anyhow::anyhow;

/// The fake behind the production store, so tests run the real view bookkeeping.
fn store<'a>(
    pinboard: &'a FakePinboard,
    all: &[Bookmark],
    mode: WriteMode,
) -> CleanupStore<'a, FakePinboard> {
    CleanupStore::new(
        pinboard,
        AccountView::new(all.to_vec()),
        mode,
        OnDuplicate::Merge,
    )
}

/// [`run_pass`] over `slice`, with the account seeded from `all` and dating off.
async fn run_over<C: CleanupPass>(
    pinboard: &FakePinboard,
    all: &[Bookmark],
    slice: &[Bookmark],
    mode: WriteMode,
    pass: &C,
) -> PassOutcome {
    run_pass(&store(pinboard, all, mode), slice, "test", NO_DATING, pass).await
}

/// [`run_over`] the whole account `books`.
async fn run<C: CleanupPass>(pinboard: &FakePinboard, books: &[Bookmark], pass: &C) -> PassOutcome {
    run_over(pinboard, books, books, WriteMode::Live, pass).await
}

/// [`run`] as a dry run.
async fn run_dry<C: CleanupPass>(
    pinboard: &FakePinboard,
    books: &[Bookmark],
    pass: &C,
) -> PassOutcome {
    run_over(pinboard, books, books, WriteMode::DryRun, pass).await
}

/// A `CleanupPass` whose `plan` is a closure, so each test scripts its own outcome.
struct FakePass<F>(F);
impl<F: Fn(&Bookmark) -> Result<Plan, SourceError>> CleanupPass for FakePass<F> {
    async fn plan(&self, bookmark: &Bookmark) -> Result<Plan, SourceError> {
        (self.0)(bookmark)
    }
}

/// A [`FakePass`] whose every plan has the note the source gives today.
struct FakeSourcePass<F>(FakePass<F>);
impl<F: Fn(&Bookmark) -> Result<Plan, SourceError>> CleanupPass for FakeSourcePass<F> {
    async fn plan(&self, bookmark: &Bookmark) -> Result<Plan, SourceError> {
        self.0.plan(bookmark).await
    }

    async fn own_note(&self, bookmark: &Bookmark) -> Option<String> {
        match self.plan(bookmark).await {
            Ok(Plan::Bookmark(planned)) => Some(planned.note),
            _ => None,
        }
    }
}

/// A per-item read failure: the kind that must not fail the whole run.
fn item_error() -> SourceError {
    SourceError::Other(anyhow!("boom"))
}

fn bookmark(url: &str) -> Bookmark {
    Bookmark {
        title: "Title".into(),
        note: "notes".into(),
        tags: tag_list(&["a", "b"]),
        timestamp: crate::timefmt::from_unix(1_577_836_800), // 2020-01-01T00:00:00Z
        ..stored_at(url)
    }
}

/// A plan identical to `bookmark`, unchanged under [`NO_DATING`], which keeps its date.
fn unchanged_plan(bookmark: &Bookmark) -> Bookmark {
    bookmark.clone()
}

#[tokio::test]
async fn err_plan_counts_failed_and_continues() {
    let books = vec![bookmark("https://x/bad"), bookmark("https://x/good")];
    let pass = FakePass(|bookmark: &Bookmark| {
        if bookmark.url.as_str().contains("bad") {
            Err(item_error())
        } else {
            Ok(Plan::Bookmark(Bookmark {
                title: "New".into(),
                ..unchanged_plan(bookmark)
            }))
        }
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.plan_failed, 1);
    assert_eq!(outcome.write_failed, 0);
    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].url, "https://x/good");
    assert_eq!(updated[0].description, "New");
}

#[tokio::test]
async fn one_unreachable_link_does_not_fail_the_run() {
    // The heart of the policy: one link we couldn't look up is logged and the run still
    // succeeds. The good ones outnumber it, clear of the majority-failure guard.
    let books = vec![
        bookmark("https://x/bad"),
        bookmark("https://x/good-1"),
        bookmark("https://x/good-2"),
    ];
    let pass = FakePass(|bookmark: &Bookmark| {
        if bookmark.url.as_str().contains("bad") {
            Err(item_error())
        } else {
            Ok(Plan::Bookmark(unchanged_plan(bookmark)))
        }
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    outcome.into_result().unwrap();
}

#[tokio::test]
async fn a_failed_write_fails_the_run() {
    // The destination is what we cannot sync to, so this one is fatal.
    let books = vec![bookmark("https://x/")];
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            title: "New".into(),
            ..unchanged_plan(bookmark)
        }))
    });
    let mut pinboard = FakePinboard::default();
    pinboard.fail_update_urls.insert("https://x/".into());

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.write_failed, 1);
    assert!(
        pinboard.updated.borrow().is_empty(),
        "{:?}",
        pinboard.updated.borrow()
    );
    let err = outcome.into_result().unwrap_err();
    assert!(err.to_string().contains("failed to write"), "{err}");
}

#[tokio::test]
async fn every_plan_failing_fails_the_run() {
    // Nothing got through: an unreachable source, not one bad link.
    let books = vec![bookmark("https://x/one"), bookmark("https://x/two")];
    let pass = FakePass(|_: &Bookmark| Err(item_error()));
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.plan_failed, 2);
    let err = outcome.into_result().unwrap_err();
    assert!(err.to_string().contains("2 of 2"), "{err}");
}

#[tokio::test]
async fn a_lone_failed_lookup_never_fails_the_run() {
    // `cleanup hackernews --link-discussions` strips its own marker tag, so in the steady
    // state it looks up one or two bookmarks. One bad lookup must not wedge the service.
    let books = vec![bookmark("https://x/only")];
    let pass = FakePass(|_: &Bookmark| Err(item_error()));
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!((outcome.reached, outcome.plan_failed), (0, 1));
    outcome.into_result().unwrap();
}

#[tokio::test]
async fn a_majority_of_lookups_failing_fails_the_run() {
    // A rate limit or outage part-way through: some lookups got through, but success would
    // hide most of the work never happening.
    let books = vec![
        bookmark("https://x/ok"),
        bookmark("https://x/bad-1"),
        bookmark("https://x/bad-2"),
        bookmark("https://x/bad-3"),
    ];
    let pass = FakePass(|bookmark: &Bookmark| {
        if bookmark.url.as_str().contains("bad") {
            Err(item_error())
        } else {
            Ok(Plan::Unchanged)
        }
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!((outcome.reached, outcome.plan_failed), (1, 3));
    let err = outcome.into_result().unwrap_err();
    assert!(err.to_string().contains("3 of 4"), "{err}");
}

#[test]
fn a_halt_reports_the_lookups_and_writes_that_failed_before_it() {
    let message = |plan_failed, write_failed, unchecked| {
        let outcome = PassOutcome {
            halted: Some(Halt::Reauth("cookie expired".into())),
            plan_failed,
            write_failed,
            unchecked,
            ..PassOutcome::default()
        };
        outcome.into_result().unwrap_err().to_string()
    };
    assert_eq!(
        message(0, 0, 0),
        "re-authentication required: cookie expired"
    );
    assert_eq!(
        message(2, 1, 0),
        "re-authentication required: cookie expired (also failed: 2 lookup(s), 1 write(s))"
    );
    assert_eq!(
        message(0, 3, 0),
        "re-authentication required: cookie expired (also failed: 3 write(s))"
    );
    assert_eq!(
        message(0, 0, 2),
        "re-authentication required: cookie expired (also failed: checking 2 merge(s))"
    );
}

#[tokio::test]
async fn a_rate_limit_stops_the_pass_like_a_dead_credential() {
    // A rate limit fails every remaining lookup, so stop rather than spend a doomed request
    // per bookmark, still writing the plans already made.
    let books = vec![
        bookmark("https://x/one"),
        bookmark("https://x/limited"),
        bookmark("https://x/never"),
    ];
    let planned = std::cell::Cell::new(0usize);
    let pass = FakePass(|bookmark: &Bookmark| {
        planned.set(planned.get() + 1);
        if bookmark.url.as_str().ends_with("one") {
            return Ok(Plan::Bookmark(Bookmark {
                title: "New".into(),
                ..unchanged_plan(bookmark)
            }));
        }
        Err(SourceError::Halted(Halt::RateLimited(
            "resets at 14:23".into(),
        )))
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(planned.get(), 2, "should stop at the rate limit");
    assert_eq!(
        outcome.halted,
        Some(Halt::RateLimited("resets at 14:23".into()))
    );
    assert_eq!(pinboard.updated.borrow().len(), 1);
    let err = outcome.into_result().unwrap_err().to_string();
    assert!(err.contains("resets at 14:23"), "{err}");
}

#[tokio::test]
async fn an_edge_block_stops_the_pass_and_is_reported_as_a_block() {
    // As a re-auth a block would fire the hook; as a plain error it would count as one dead
    // link and the pass would grind on.
    let books = vec![
        bookmark("https://x/one"),
        bookmark("https://x/blocked"),
        bookmark("https://x/never"),
    ];
    let planned = std::cell::Cell::new(0usize);
    let pass = FakePass(|bookmark: &Bookmark| {
        planned.set(planned.get() + 1);
        if bookmark.url.as_str().ends_with("one") {
            return Ok(Plan::Bookmark(Bookmark {
                title: "New".into(),
                ..unchanged_plan(bookmark)
            }));
        }
        Err(SourceError::Halted(Halt::Blocked("edge block".into())))
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(planned.get(), 2, "should stop at the block");
    assert_eq!(outcome.halted, Some(Halt::Blocked("edge block".into())));
    assert_eq!(outcome.plan_failed, 0, "a block is not a per-item failure");
    assert_eq!(pinboard.updated.borrow().len(), 1);
    let err = outcome.into_result().unwrap_err();
    assert!(
        matches!(&err, SourceError::Halted(Halt::Blocked(m)) if m == "edge block"),
        "got {err:?}"
    );
}

#[tokio::test]
async fn reauth_stops_planning_but_still_writes_what_was_planned() {
    // A dead credential fails every remaining lookup, but the plans already made are good.
    let books = vec![
        bookmark("https://x/one"),
        bookmark("https://x/two"),
        bookmark("https://x/three"),
    ];
    let planned = std::cell::Cell::new(0usize);
    let pass = FakePass(|bookmark: &Bookmark| {
        planned.set(planned.get() + 1);
        if bookmark.url.as_str().ends_with("one") {
            return Ok(Plan::Bookmark(Bookmark {
                title: "New".into(),
                ..unchanged_plan(bookmark)
            }));
        }
        Err(SourceError::Halted(Halt::Reauth("token expired".into())))
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(planned.get(), 2, "should stop at the reauth failure");
    let updated = pinboard.updated.borrow();
    assert_eq!(
        updated.len(),
        1,
        "the plan made before it died is still written"
    );
    assert_eq!(updated[0].url, "https://x/one");
    let err = outcome.into_result().unwrap_err();
    assert!(err.to_string().contains("token expired"), "{err}");
}

#[tokio::test]
async fn a_reauth_alongside_failed_writes_reports_both() {
    // The plans made before the halt are still written, so both failures can be real, and
    // naming only the credential would hide the rejected writes.
    let books = vec![bookmark("https://x/one"), bookmark("https://x/dead")];
    let pass = FakePass(|bookmark: &Bookmark| {
        if bookmark.url.as_str().ends_with("dead") {
            return Err(SourceError::Halted(Halt::Reauth("token expired".into())));
        }
        Ok(Plan::Bookmark(Bookmark {
            title: "New".into(),
            ..unchanged_plan(bookmark)
        }))
    });
    let mut pinboard = FakePinboard::default();
    pinboard.fail_update_urls.insert("https://x/one".into());

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.write_failed, 1);
    let err = outcome.into_result().unwrap_err().to_string();
    assert!(err.contains("token expired"), "{err}");
    assert!(err.contains("1 write(s)"), "{err}");
}

#[tokio::test]
async fn a_reauth_does_not_hide_lookups_that_already_failed() {
    // Naming only the credential would hide that the source was already failing lookups.
    let books = vec![
        bookmark("https://x/bad"),
        bookmark("https://x/dead"),
        bookmark("https://x/never"),
    ];
    let pass = FakePass(|bookmark: &Bookmark| {
        if bookmark.url.as_str().ends_with("dead") {
            return Err(SourceError::Halted(Halt::Reauth("token expired".into())));
        }
        Err(item_error())
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.plan_failed, 1);
    let err = outcome.into_result().unwrap_err().to_string();
    assert!(err.contains("token expired"), "{err}");
    assert!(err.contains("1 lookup(s)"), "{err}");
}

#[tokio::test]
async fn bookmarks_a_pass_skipped_do_not_count_as_reaching_the_source() {
    // `cleanup github` skips deep links without an API call, and those must not vouch for a
    // source that is down. Two failures, to clear the one-failure floor.
    let books = vec![
        bookmark("https://x/not-mine-1"),
        bookmark("https://x/not-mine-2"),
        bookmark("https://x/not-mine-3"),
        bookmark("https://x/mine-1"),
        bookmark("https://x/mine-2"),
    ];
    let pass = FakePass(|bookmark: &Bookmark| {
        if bookmark.url.as_str().contains("not-mine") {
            Ok(Plan::Skipped)
        } else {
            Err(item_error())
        }
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.reached, 0);
    // "2 of 2", not "2 of 5": skipped bookmarks must not pad the denominator.
    let err = outcome.into_result().unwrap_err();
    assert!(err.to_string().contains("2 of 2"), "{err}");
}

#[tokio::test]
async fn an_unchanged_plan_counts_as_reaching_the_source() {
    // The answer proves the source is up, so the other failure is just one bad link.
    let books = vec![bookmark("https://x/looked-up"), bookmark("https://x/bad")];
    let pass = FakePass(|bookmark: &Bookmark| {
        if bookmark.url.as_str().contains("bad") {
            Err(item_error())
        } else {
            Ok(Plan::Unchanged)
        }
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.reached, 1);
    outcome.into_result().unwrap();
}

#[tokio::test]
async fn none_plan_is_skipped() {
    let books = vec![bookmark("https://x/")];
    let pass = FakePass(|_: &Bookmark| Ok(Plan::Skipped));
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.plan_failed + outcome.write_failed, 0);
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
async fn unchanged_plan_is_skipped() {
    let books = vec![bookmark("https://x/")];
    let pass = FakePass(|bookmark: &Bookmark| Ok(Plan::Bookmark(unchanged_plan(bookmark))));
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.plan_failed + outcome.write_failed, 0);
    assert!(
        pinboard.updated.borrow().is_empty(),
        "{:?}",
        pinboard.updated.borrow()
    );
}

#[tokio::test]
async fn url_change_updates_and_deletes_old_preserving_privacy() {
    let books = vec![bookmark("https://old/")];
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://new/"),
            title: "New".into(),
            tags: tag_list(&["x"]),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.plan_failed + outcome.write_failed, 0);
    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].url, "https://new/");
    assert!(!updated[0].shared && !updated[0].toread);
    assert_eq!(*pinboard.deleted.borrow(), strings(&["https://old/"]));
}

#[tokio::test]
async fn colliding_rewrites_are_field_merged() {
    // A normalizes onto B's URL and B stays put: one merged record there, A's old URL
    // deleted, neither clobbered.
    let mut stored_a = bookmark("https://old-a/");
    stored_a.tags = tag_list(&["x"]);
    stored_a.note = "from A".into();
    let mut stored_b = bookmark("https://collide/");
    stored_b.tags = tag_list(&["y"]);
    stored_b.note = "from B".into();
    let books = vec![stored_a, stored_b];

    let pass = FakePass(|bookmark: &Bookmark| {
        if bookmark.url.as_str().contains("old-a") {
            Ok(Plan::Bookmark(Bookmark {
                url: u("https://collide/"),
                ..unchanged_plan(bookmark)
            }))
        } else {
            Ok(Plan::Bookmark(unchanged_plan(bookmark)))
        }
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.plan_failed + outcome.write_failed, 0);

    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].url, "https://collide/");
    // B leads as the record that stays, whatever the slice order, which the user can't see.
    assert_eq!(updated[0].tags, strings(&["y", "x"]));
    assert_eq!(updated[0].extended, "from B\n\nfrom A");
    assert_eq!(*pinboard.deleted.borrow(), strings(&["https://old-a/"]));
}

#[tokio::test]
async fn chained_rewrite_does_not_delete_another_writes_target() {
    // X at old-a moves to collide-b, and Y there moves to new-z. Y's delete of its old URL
    // would clobber X's record, so collide-b must survive in either order.
    async fn run_in_order(books: Vec<Bookmark>) {
        let pass = FakePass(|bookmark: &Bookmark| {
            let next = if bookmark.url.as_str().contains("old-a") {
                "https://collide-b/"
            } else {
                "https://new-z/"
            };
            Ok(Plan::Bookmark(Bookmark {
                url: u(next),
                ..unchanged_plan(bookmark)
            }))
        });
        let pinboard = FakePinboard::default();

        let outcome = run(&pinboard, &books, &pass).await;
        assert_eq!(outcome.plan_failed + outcome.write_failed, 0);

        let mut written = pinboard.updated_urls();
        written.sort_unstable();
        assert_eq!(written, vec!["https://collide-b/", "https://new-z/"]);

        let deleted = pinboard.deleted.borrow();
        assert!(
            deleted.contains(&"https://old-a/".to_owned()),
            "{deleted:?}"
        );
        assert!(
            !deleted.contains(&"https://collide-b/".to_owned()),
            "{deleted:?}"
        );
    }

    let x = bookmark("https://old-a/");
    let y = bookmark("https://collide-b/");
    run_in_order(vec![x.clone(), y.clone()]).await;
    run_in_order(vec![y, x]).await;
}

#[tokio::test]
async fn a_refused_rewrite_leaves_its_own_record_protected() {
    // C's lookup fails, so A's move onto C is refused and A stays put. B's move onto A
    // would replace the record A's refusal saved, so the refusal must propagate.
    let mut a = bookmark("https://x/a");
    a.note = "A's notes".into();
    let b = bookmark("https://x/b");
    let c = bookmark("https://x/c");
    let slice = vec![a.clone(), b.clone(), c.clone()];
    let all = vec![a, b, c];

    let pass = FakePass(|bookmark: &Bookmark| {
        let target = match bookmark.url.as_str() {
            url if url.ends_with("/a") => "https://x/c",
            url if url.ends_with("/b") => "https://x/a",
            _ => return Err(item_error()),
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(target),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &pass).await;
    assert_eq!(outcome.refused, 2, "both rewrites must be refused");
    assert!(
        pinboard.updated.borrow().is_empty(),
        "A's record must survive its own refusal: {:?}",
        pinboard.updated.borrow()
    );
}

#[tokio::test]
async fn a_matching_public_group_merges_and_stays_public() {
    // Members agreeing with the resident merge and neither flag moves, which is what lets
    // the converged-state guard use `diff`, blind to `public` and `read_later`.
    let mut mover = bookmark("https://x/mine");
    mover.public = true;
    mover.read_later = true;
    mover.note = "shared annotation".into();
    let mut resident = bookmark("https://other/resident");
    resident.public = true;
    resident.read_later = false;
    resident.note = "resident note".into();
    let slice = vec![mover.clone()];
    let all = vec![mover, resident];

    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://other/resident"),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &pass).await;
    assert_eq!(outcome.refused, 0);
    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert!(
        updated[0].extended.contains("shared annotation"),
        "{:?}",
        updated[0].extended
    );
    assert!(updated[0].shared, "a matching group must stay public");
    assert!(
        !updated[0].toread,
        "the resident's reading state survives the merge"
    );
}

#[tokio::test]
async fn a_converged_check_uses_the_incumbents_stored_record_not_its_plan() {
    // Compared with the incumbent's plan, the merge would look converged by construction
    // and silently drop the incumbent's pending change.
    let mut sitting = bookmark("https://collide/");
    sitting.title = "stale".into();
    let mover = bookmark("https://x/mover");
    let other = bookmark("https://x/other");
    let books = vec![sitting, mover, other];

    let pass = FakePass(|bookmark: &Bookmark| {
        let target = match bookmark.url.as_str() {
            // Keeps the mover's URL a target, so `old_urls` stays empty: the guard's path.
            "https://x/other" => "https://x/mover",
            _ => "https://collide/",
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(target),
            title: "fresh".into(),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.write_failed, 0);
    let updated = pinboard.updated.borrow();
    let merged = updated
        .iter()
        .find(|call| call.url == "https://collide/")
        .expect("the incumbent's own change must still be written");
    assert_eq!(merged.description, "fresh");
}

#[tokio::test]
async fn a_converged_incumbent_merge_is_not_rewritten_every_run() {
    // The incumbent half of the converged-state guard: the target already holds the merge,
    // and the mover's URL is another plan's target, so the group re-merges every run and
    // must find nothing left to write.
    let mut sitting = bookmark("https://collide/");
    sitting.note = "settled".into();
    let mover = bookmark("https://x/mover");
    let other = bookmark("https://x/other");
    let books = vec![sitting, mover, other];

    let pass = FakePass(|bookmark: &Bookmark| {
        let target = match bookmark.url.path() {
            // Keeps the mover's URL a target, so it is not absorbed.
            "/other" => "https://x/mover",
            _ => "https://collide/",
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(target),
            note: "settled".into(),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.write_failed, 0);
    assert_eq!(
        outcome.refused, 0,
        "nothing here is refused — it is settled"
    );
    assert!(
        !pinboard
            .updated
            .borrow()
            .iter()
            .any(|call| call.url == "https://collide/"),
        "a converged incumbent merge must not rewrite itself every run"
    );
}

#[tokio::test]
async fn the_view_never_drifts_from_the_account() {
    // Nothing checks the view against Pinboard mid-run, so a missed, doubled or misordered
    // recording surfaces only as a later pass planning against an account that isn't there.
    let seed = vec![
        bookmark("https://a/old"),
        bookmark("https://b/mover"),
        bookmark("https://r/resident"),
        bookmark("https://c/mover"),
        bookmark("https://d/blocked"),
        bookmark("https://f/fail"),
        bookmark("https://e/mover"),
    ];
    // Two passes, as `cleanup --all` runs: the second reuses a URL the first retired.
    let first_pass = FakePass(|bookmark: &Bookmark| {
        let target = match bookmark.url.as_str() {
            "https://a/old" => "https://a/new",
            // A merge onto a resident.
            "https://b/mover" => "https://r/resident",
            // Refused: its target could not be read.
            "https://c/mover" => "https://d/blocked",
            // Rejected by Pinboard, so the view must *not* record it.
            "https://f/fail" => "https://f/moved",
            "https://d/blocked" => return Err(item_error()),
            _ => return Ok(Plan::Skipped),
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(target),
            ..unchanged_plan(bookmark)
        }))
    });
    let second_pass = FakePass(|bookmark: &Bookmark| {
        let target = match bookmark.url.as_str() {
            "https://a/new" => "https://a/newer",
            // Catches a delete that drops the record but leaves its slot behind.
            "https://e/mover" => "https://a/old",
            _ => return Ok(Plan::Skipped),
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(target),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard {
        fail_update_urls: ["https://f/moved".to_owned()].into_iter().collect(),
        ..FakePinboard::default()
    };
    let store = store(&pinboard, &seed, WriteMode::Live);

    // Out of the slice, so `b/mover` is a resident merge, not a collision of two plans.
    let first: Vec<Bookmark> = seed
        .iter()
        .filter(|b| b.url.as_str() != "https://r/resident")
        .cloned()
        .collect();
    let first_outcome = run_pass(&store, &first, "test", NO_DATING, &first_pass).await;
    let second = store.snapshot(|_| true);
    let second_outcome = run_pass(&store, &second, "test", NO_DATING, &second_pass).await;

    // Pin the workload, or the invariant could pass while checking nothing.
    assert_eq!(
        (
            first_outcome.changed,
            first_outcome.refused,
            first_outcome.plan_failed,
            first_outcome.write_failed
        ),
        (2, 1, 1, 1),
        "the first pass must make a rewrite, a merge, a refusal, a failed lookup and a \
         rejected write"
    );
    assert_eq!(
        (second_outcome.changed, second_outcome.write_failed),
        (2, 0)
    );
    let ops = pinboard.ops.borrow();
    assert!(
        ops.iter().any(|op| matches!(op, Op::Delete(_))),
        "and deletes have to reach the store, or the replay side is trivial: {ops:?}"
    );
    assert_eq!(
        store.snapshot(|_| true),
        crate::test_support::replay(&seed, &ops),
        "the view diverged from the account the writes actually produced"
    );
}

#[tokio::test]
async fn a_mismatched_member_drops_out_while_the_rest_of_the_group_merges() {
    // Refusal is per member: of two movers onto the resident, only the one disagreeing
    // about visibility is held back. The other mismatch tests leave a group of one.
    let mut resident = bookmark("https://other/resident");
    resident.public = true;
    resident.note = "resident note".into();
    resident.tags = tag_list(&["rt"]);
    let mut agreeing = bookmark("https://x/ok");
    agreeing.public = true;
    agreeing.note = "ok note".into();
    agreeing.tags = tag_list(&["okt"]);
    let mut disagreeing = bookmark("https://x/secret");
    disagreeing.public = false;
    disagreeing.note = "SECRET".into();
    disagreeing.tags = tag_list(&["secrett"]);
    let slice = vec![agreeing.clone(), disagreeing.clone()];
    let all = vec![agreeing, disagreeing, resident];

    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://other/resident"),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &pass).await;
    assert_eq!(outcome.refused, 1, "only the private one is held back");
    assert_eq!(outcome.changed, 1);
    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].extended, "resident note\n\nok note");
    assert_eq!(updated[0].tags, strings(&["rt", "okt"]));
    assert!(updated[0].shared);
    assert!(
        !updated[0].extended.contains("SECRET"),
        "the held-back bookmark's note must not reach a public record"
    );
    assert_eq!(
        *pinboard.deleted.borrow(),
        strings(&["https://x/ok"]),
        "only the bookmark that actually merged is absorbed"
    );
}

#[tokio::test]
async fn refusals_propagate_through_a_chain_not_just_one_hop() {
    // `propagate_refusals` is a fixpoint, which only a chain two or more deep tells from a
    // single iteration: refusing C onto the unreadable URL refuses B onto C, then A onto B.
    let books = vec![
        bookmark("https://blocked/"),
        bookmark("https://c/"),
        bookmark("https://b/"),
        bookmark("https://a/"),
    ];
    let pass = FakePass(|bookmark: &Bookmark| {
        let target = match bookmark.url.as_str() {
            "https://blocked/" => return Err(item_error()),
            "https://c/" => "https://blocked/",
            "https://b/" => "https://c/",
            _ => "https://b/",
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(target),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.refused, 3, "every hop of the chain must be refused");
    assert!(
        pinboard.updated.borrow().is_empty(),
        "no link in the chain moved, so nothing may be written over any of them"
    );
}

#[tokio::test]
async fn a_halt_protects_the_bookmark_whose_lookup_raised_it() {
    // The lookup that raised the halt failed, so the protected range starts at it, not
    // after it. The mover, planned first, targets the halting bookmark's URL.
    let books = vec![bookmark("https://mover/"), bookmark("https://halts/")];
    let pass = FakePass(|bookmark: &Bookmark| match bookmark.url.as_str() {
        "https://halts/" => Err(SourceError::Halted(Halt::Reauth("cookie expired".into()))),
        _ => Ok(Plan::Bookmark(Bookmark {
            url: u("https://halts/"),
            ..unchanged_plan(bookmark)
        })),
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert!(outcome.halted.is_some());
    assert_eq!(outcome.refused, 1);
    assert!(
        pinboard.updated.borrow().is_empty(),
        "the halting bookmark was never read, so nothing may be written over it"
    );
}

#[tokio::test]
async fn an_unchanged_bookmark_is_merged_with_not_refused() {
    // `Plan::Unchanged` means the source answered and the record is current, so a rewrite
    // onto it merges, as onto `Plan::Skipped`. Refusing it would refuse HN's commonest
    // answer, `search_by_url` finding no discussion, and leave the account unconverged.
    let mut settled = bookmark("https://target/");
    settled.note = "settled note".into();
    let mover = bookmark("https://mover/");
    let books = vec![settled, mover];

    let pass = FakePass(|bookmark: &Bookmark| match bookmark.url.as_str() {
        "https://target/" => Ok(Plan::Unchanged),
        _ => Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            note: "incoming".into(),
            ..unchanged_plan(bookmark)
        })),
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.refused, 0);
    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(
        updated[0].extended, "settled note\n\nincoming",
        "the unchanged bookmark stays and leads the merge"
    );
}

#[tokio::test]
async fn a_merge_whose_delete_fails_reports_the_write_that_landed() {
    // The record is written and an absorbed URL survives: reporting the merge as failed
    // would send the operator after a record that is fine.
    let mut resident = bookmark("https://target/");
    resident.note = "resident".into();
    let mut mover = bookmark("https://mover/");
    mover.note = "mover".into();
    let slice = vec![mover.clone()];
    let all = vec![mover, resident];

    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard {
        fail_delete_urls: ["https://mover/".to_owned()].into_iter().collect(),
        ..FakePinboard::default()
    };

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &pass).await;
    assert_eq!(
        outcome.write_failed, 1,
        "the stranded URL still fails the run"
    );
    assert_eq!(
        outcome.changed, 1,
        "but the merge landed, so it counts as a change — as the rewrite path does"
    );
    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1, "and the merged record did land");
    assert_eq!(updated[0].extended, "resident\n\nmover");
}

#[tokio::test]
async fn a_plan_can_never_change_the_privacy_flags() {
    // `diff` can ignore these flags only because the driver forces them from the stored
    // record; without that a plan's flags are written unseen by the dry run. Other tests
    // plan with `unchanged_plan`, which clones them.
    let mut stored = bookmark("https://x/keep");
    stored.public = false;
    stored.read_later = true;
    let books = vec![stored];

    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            title: "changed".into(),
            public: true,
            read_later: false,
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.changed, 1);
    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].description, "changed");
    assert!(
        !updated[0].shared,
        "a plan must not publish a private bookmark"
    );
    assert!(
        updated[0].toread,
        "nor clear a to-read flag the user had set"
    );
}

#[tokio::test]
async fn a_rewrite_whose_delete_fails_still_counts_as_written() {
    // Only the old-URL delete failed, so the account did change; a plain failure would
    // point the operator at the old URL, where nothing is wrong.
    let books = vec![bookmark("https://old/")];
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://new/"),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard {
        fail_delete_urls: ["https://old/".to_owned()].into_iter().collect(),
        ..FakePinboard::default()
    };

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(pinboard.updated.borrow().len(), 1, "the write did land");
    assert_eq!(outcome.changed, 1, "so it must be counted as a change");
    assert_eq!(outcome.write_failed, 1, "and still fail the run");
}

#[tokio::test]
async fn a_failed_merge_protects_a_member_another_group_targets() {
    // The merge fails, so M never left `m/`, where G is heading. Protecting only the URLs
    // the merge would have absorbed misses M: those are the URLs no other group targets.
    let mut stranded = bookmark("https://m/");
    stranded.title = "M original".into();
    let other = bookmark("https://n/");
    let taker = bookmark("https://g/");
    let books = vec![stranded, other, taker];

    let pass = FakePass(|bookmark: &Bookmark| {
        let target = match bookmark.url.as_str() {
            "https://g/" => "https://m/",
            _ => "https://collide/",
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(target),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard {
        fail_update_urls: ["https://collide/".to_owned()].into_iter().collect(),
        ..FakePinboard::default()
    };

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.write_failed, 1);
    assert!(
        !pinboard
            .updated
            .borrow()
            .iter()
            .any(|call| call.url == "https://m/"),
        "a record stranded by a failed merge must not be overwritten"
    );
}

#[tokio::test]
async fn a_failed_write_refusal_propagates_like_any_other() {
    // A's move fails, so P1 and P2 are refused onto `a/` and never move, while H1 and H2
    // head for their URLs. Without re-closing the refusal set, saving A would lose both
    // P1's record and P2's.
    let books = vec![
        bookmark("https://a/"),
        bookmark("https://p1/"),
        bookmark("https://p2/"),
        bookmark("https://h1/"),
        bookmark("https://h2/"),
    ];

    let pass = FakePass(|bookmark: &Bookmark| {
        let target = match bookmark.url.as_str() {
            "https://a/" => "https://b/",
            "https://p1/" | "https://p2/" => "https://a/",
            "https://h1/" => "https://p1/",
            _ => "https://p2/",
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(target),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard {
        fail_update_urls: ["https://b/".to_owned()].into_iter().collect(),
        ..FakePinboard::default()
    };

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.write_failed, 1);
    let updated = pinboard.updated.borrow();
    for stranded in ["https://p1/", "https://p2/"] {
        assert!(
            !updated.iter().any(|call| call.url == stranded),
            "{stranded} never moved, so nothing may be written over it"
        );
    }
}

#[tokio::test]
async fn a_failed_move_protects_the_record_it_left_behind() {
    // Y fails to move, so its record still sits at the URL A is heading for, which nothing
    // marked before the writes; `replace=yes` would lose Y entirely. With A first in the
    // snapshot, only the write order keeps A from landing before Y has tried to leave.
    async fn run_in_order(books: Vec<Bookmark>) {
        let pass = FakePass(|bookmark: &Bookmark| {
            let target = match bookmark.url.as_str() {
                "https://collide/" => "https://elsewhere/",
                _ => "https://collide/",
            };
            Ok(Plan::Bookmark(Bookmark {
                url: u(target),
                ..unchanged_plan(bookmark)
            }))
        });
        let pinboard = FakePinboard {
            fail_update_urls: ["https://elsewhere/".to_owned()].into_iter().collect(),
            ..FakePinboard::default()
        };

        let outcome = run(&pinboard, &books, &pass).await;
        assert_eq!(outcome.write_failed, 1);
        assert_eq!(
            outcome.refused, 1,
            "the URL the failed move left occupied must refuse the next rewrite"
        );
        assert!(
            !pinboard
                .updated
                .borrow()
                .iter()
                .any(|call| call.url == "https://collide/"),
            "a record stranded by a failed write must not be overwritten"
        );
    }

    let mut stranded = bookmark("https://collide/");
    stranded.title = "Y original".into();
    let mover = bookmark("https://a/");
    run_in_order(vec![stranded.clone(), mover.clone()]).await;
    run_in_order(vec![mover, stranded]).await;
}

/// A chain of three rewrites, c -> b -> a -> elsewhere, listed so that each group appears
/// before the group that moves its target's occupant away.
fn chain_of_three() -> (Vec<Bookmark>, impl CleanupPass) {
    let books = vec![
        bookmark("https://c/"),
        bookmark("https://b/"),
        bookmark("https://a/"),
    ];
    let pass = FakePass(|bookmark: &Bookmark| {
        let target = match bookmark.url.as_str() {
            "https://c/" => "https://b/",
            "https://b/" => "https://a/",
            _ => "https://elsewhere/",
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(target),
            ..unchanged_plan(bookmark)
        }))
    });
    (books, pass)
}

#[tokio::test]
async fn a_chain_is_written_from_its_far_end() {
    let (books, pass) = chain_of_three();
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.changed, 3);
    let written = pinboard.updated_urls();
    assert_eq!(
        written,
        strings(&["https://elsewhere/", "https://a/", "https://b/"]),
        "each URL must be vacated before a record is written over it"
    );
}

#[tokio::test]
async fn a_failed_merge_protects_every_url_its_members_left() {
    // x1 and x2 merge into k, and z1 and z2 head for x1 and x2, so the merge is written
    // first and its failure refuses both. Each mover order leads with another member's URL,
    // so both members must count as leaving.
    async fn run_in_order(books: Vec<Bookmark>) {
        let pass = FakePass(|bookmark: &Bookmark| {
            let target = match bookmark.url.as_str() {
                "https://z1/" => "https://x1/",
                "https://z2/" => "https://x2/",
                _ => "https://k/",
            };
            Ok(Plan::Bookmark(Bookmark {
                url: u(target),
                ..unchanged_plan(bookmark)
            }))
        });
        let pinboard = FakePinboard {
            fail_update_urls: ["https://k/".to_owned()].into_iter().collect(),
            ..FakePinboard::default()
        };

        let outcome = run(&pinboard, &books, &pass).await;
        assert_eq!(outcome.write_failed, 1);
        assert_eq!(
            outcome.refused, 2,
            "both rewrites onto the members are refused"
        );
        assert!(
            pinboard.updated.borrow().is_empty(),
            "nothing may be written over a record that did not move"
        );
    }

    let [z1, z2, x1, x2] =
        ["https://z1/", "https://z2/", "https://x1/", "https://x2/"].map(bookmark);
    run_in_order(vec![z1.clone(), z2.clone(), x1.clone(), x2.clone()]).await;
    run_in_order(vec![z2, z1, x1, x2]).await;
}

/// Bookmarks at the first URLs of `moves`, each with a note of its own, and a pass moving
/// each to its second URL.
fn moving(moves: &'static [(&'static str, &'static str)]) -> (Vec<Bookmark>, impl CleanupPass) {
    let books = moves
        .iter()
        .map(|(from, _)| Bookmark {
            note: format!("from {from}"),
            ..bookmark(from)
        })
        .collect();
    let pass = FakePass(|bookmark: &Bookmark| {
        let to = moves
            .iter()
            .find(|(from, _)| bookmark.url.as_str() == *from)
            .map(|(_, to)| u(to))
            .expect("a planned move");
        Ok(Plan::Bookmark(Bookmark {
            url: to,
            ..unchanged_plan(bookmark)
        }))
    });
    (books, pass)
}

/// A Pinboard for each way the moves among `urls` can go: every write made, or those to one
/// of them failing or refused as too long.
fn pinboards_failing_at(urls: &[&str]) -> Vec<FakePinboard> {
    let mut pinboards = vec![FakePinboard::trimming()];
    for url in urls {
        pinboards.push(FakePinboard {
            fail_update_urls: [(*url).to_owned()].into(),
            ..FakePinboard::trimming()
        });
        pinboards.push(FakePinboard {
            too_long_urls: [(*url).to_owned()].into(),
            ..FakePinboard::trimming()
        });
    }
    pinboards
}

/// Whichever write went first would land on a bookmark whose own move might then fail.
#[tokio::test]
async fn a_ring_of_moves_is_refused_before_any_write() {
    const SWAP: &[(&str, &str)] = &[("https://a/", "https://b/"), ("https://b/", "https://a/")];
    const THREE: &[(&str, &str)] = &[
        ("https://a/", "https://b/"),
        ("https://b/", "https://c/"),
        ("https://c/", "https://a/"),
    ];
    for ring in [SWAP, THREE] {
        let (books, pass) = moving(ring);
        let urls: Vec<&str> = ring.iter().map(|(from, _)| *from).collect();
        for pinboard in pinboards_failing_at(&urls) {
            let failing = (&pinboard.fail_update_urls, &pinboard.too_long_urls);
            for mode in [WriteMode::DryRun, WriteMode::Live] {
                let (outcome, logs) = crate::test_support::capturing_logs(run_over(
                    &pinboard, &books, &books, mode, &pass,
                ))
                .await;

                let account = crate::test_support::replay(&books, &pinboard.ops.borrow());
                assert_eq!(account, books, "{failing:?} {mode:?}");
                assert_eq!(
                    (outcome.changed, outcome.refused, outcome.write_failed),
                    (0, ring.len(), 0),
                    "{failing:?} {mode:?}"
                );
                for (from, to) in ring {
                    let named = format!("skipping cleanup write to {to} from {from}: ");
                    assert!(logs.iter().any(|line| line.contains(&named)), "{logs:?}");
                    let header = format!("[dry-run] {to}");
                    assert_eq!(outcome.preview.contains(&header), mode.is_dry_run());
                }
            }
        }
    }
}

/// `a` and `b` swap, and `c` and `d` would merge at `a`, where one note has no room beside
/// the others: that of `b`, which breaks the ring, or of `d`. Who leads depends on the order.
#[tokio::test]
async fn a_ring_loses_nothing_when_one_joining_it_is_held_back() {
    let (books, pass) = moving(&[
        ("https://a/", "https://b/"),
        ("https://b/", "https://a/"),
        ("https://c/", "https://a/"),
        ("https://d/", "https://a/"),
    ]);
    for long in [1, 3] {
        let mut books = books.clone();
        books[long] = with_note_just_under_the_budget(&FakePinboard::trimming(), &books[long]);
        let mut was_held_back = false;
        for _ in 0..books.len() {
            books.rotate_left(1);
            for pinboard in pinboards_failing_at(&["https://a/", "https://b/"]) {
                let (outcome, logs) =
                    crate::test_support::capturing_logs(run(&pinboard, &books, &pass)).await;

                let account = crate::test_support::replay(&books, &pinboard.ops.borrow());
                assert_eq!(account, books, "{outcome:?}");
                assert_eq!((outcome.changed, outcome.write_failed), (0, 0));
                was_held_back |= logs.iter().any(|line| line.contains("merging it would"));
            }
        }
        assert!(was_held_back);
    }
}

/// `z` would merge at `y`, and `w` move to the URL `z` then doesn't leave.
#[tokio::test]
async fn a_ring_keeps_what_would_join_it_and_nothing_else() {
    let (books, pass) = moving(&[
        ("https://x/", "https://y/"),
        ("https://y/", "https://x/"),
        ("https://z/", "https://y/"),
        ("https://w/", "https://z/"),
        ("https://near/", "https://far/"),
        ("https://far/", "https://free/"),
    ]);
    let pinboard = FakePinboard::default();

    let (outcome, logs) = crate::test_support::capturing_logs(run(&pinboard, &books, &pass)).await;

    let account = crate::test_support::replay(&books, &pinboard.ops.borrow());
    assert!(
        books[..4].iter().all(|stays| account.contains(stays)),
        "{account:?}"
    );
    assert_eq!(pinboard.updated_urls(), ["https://free/", "https://far/"]);
    assert_eq!((outcome.changed, outcome.refused), (2, 3));
    let at_y = "write to https://y/ from https://x/ https://z/: ";
    assert!(logs.iter().any(|line| line.contains(at_y)), "{logs:?}");
}

#[tokio::test]
async fn a_failed_move_protects_every_link_of_the_chain_behind_it() {
    // a fails to leave, so b must not land on it, and so c must not land on b. In
    // first-appearance order c and b would land before a tried.
    let (books, pass) = chain_of_three();
    let pinboard = FakePinboard {
        fail_update_urls: ["https://elsewhere/".to_owned()].into_iter().collect(),
        ..FakePinboard::default()
    };

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.write_failed, 1);
    assert_eq!(
        outcome.refused, 2,
        "both rewrites behind the failure are refused"
    );
    assert!(
        pinboard.updated.borrow().is_empty(),
        "nothing may be written over a record that did not move"
    );
}

#[tokio::test]
async fn a_visibility_mismatch_refuses_only_the_mover() {
    // Refusing the whole group would let one mismatched duplicate freeze the cleanup of the
    // record that stays, every run, until the user edits a visibility by hand.
    let mut sitting = bookmark("https://github.com/new/name");
    sitting.public = false;
    sitting.title = "stale".into();
    let mut mover = bookmark("https://github.com/old/name");
    mover.public = true;
    let target = sitting.url.clone();
    let books = vec![mover, sitting];
    let pass = FakePass(move |bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: target.clone(),
            title: "fresh".into(),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.refused, 1, "only the mover is refused");
    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].url, "https://github.com/new/name");
    assert_eq!(
        updated[0].description, "fresh",
        "the bookmark that stays still gets its own cleanup"
    );
    assert!(
        !updated[0].shared,
        "and it is not merged with, so its visibility is untouched"
    );
    assert!(
        pinboard.deleted.borrow().is_empty(),
        "the refused mover must not be absorbed"
    );
}

#[tokio::test]
async fn a_visibility_mismatch_refuses_instead_of_merging() {
    // Keeping the resident public would publish the mover's private note, and narrowing it
    // would unshare a bookmark the user chose to share, so neither record is touched.
    let mut mover = bookmark("https://x/mine");
    mover.public = false;
    mover.note = "private annotation".into();
    let mut resident = bookmark("https://other/resident");
    resident.public = true;
    let slice = vec![mover.clone()];
    let all = vec![mover, resident];

    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://other/resident"),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &pass).await;
    assert_eq!(outcome.refused, 1);
    assert_eq!(outcome.changed, 0);
    assert!(
        pinboard.updated.borrow().is_empty(),
        "a mismatched merge must write nothing at all"
    );
    assert!(
        pinboard.deleted.borrow().is_empty(),
        "{:?}",
        pinboard.deleted.borrow()
    );
}

#[tokio::test]
async fn a_visibility_mismatch_protects_the_movers_own_url() {
    // The refused mover stays put, so a rewrite onto its URL must be refused too: the
    // mismatch is settled before the occupied-by-refused fixpoint.
    let mut mover = bookmark("https://x/mine");
    mover.public = false;
    let mut resident = bookmark("https://other/resident");
    resident.public = true;
    let second = bookmark("https://x/second");
    let slice = vec![mover.clone(), second.clone()];
    let all = vec![mover, second, resident];

    let pass = FakePass(|bookmark: &Bookmark| {
        let target = match bookmark.url.path() {
            "/mine" => "https://other/resident",
            _ => "https://x/mine",
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(target),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &pass).await;
    assert_eq!(outcome.refused, 2);
    assert!(
        pinboard.updated.borrow().is_empty(),
        "the mover's own URL is still occupied, so nothing may be written there"
    );
}

#[tokio::test]
async fn merging_does_not_reset_a_residents_unparseable_date() {
    // An unparseable stored date reads back as `None`, and writing `None` omits `dt`, so
    // Pinboard dates the record to today.
    let mut mover = bookmark("https://x/mine");
    mover.timestamp = crate::timefmt::from_unix(1_000_000);
    let mut outsider = bookmark("https://other/resident");
    outsider.timestamp = None;
    let slice = vec![mover.clone()];
    let all = vec![mover, outsider];

    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://other/resident"),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &pass).await;
    assert_eq!(outcome.refused, 0);
    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert!(
        !updated[0].dt.is_empty(),
        "an empty dt lets Pinboard re-date the record to now"
    );
}

#[tokio::test]
async fn merging_a_resident_keeps_its_read_later_and_date() {
    // The resident survives, so its reading state and date stay: `merge_bookmarks`'s
    // any()/earliest rules are for two plans, and with dating off nothing re-dates.
    let mut mover = bookmark("https://x/mine");
    mover.read_later = true;
    mover.timestamp = crate::timefmt::from_unix(1_000_000);
    let mut outsider = bookmark("https://other/resident");
    outsider.read_later = false;
    outsider.timestamp = crate::timefmt::from_unix(1_700_000_000);
    let slice = vec![mover.clone()];
    let all = vec![mover, outsider];

    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://other/resident"),
            title: "New".into(),
            // Something to add, so the resident is written, not only absorbing the mover.
            tags: tag_list(&["a", "b", "moved"]),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &pass).await;
    assert_eq!(outcome.refused, 0);
    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert!(!updated[0].toread, "must not pick up the mover's to-read");
    assert_eq!(
        updated[0].dt,
        crate::timefmt::to_rfc3339(crate::timefmt::from_unix(1_700_000_000).unwrap()).unwrap(),
        "must not be backdated to the mover's date"
    );
}

#[tokio::test]
async fn a_converged_merge_is_not_rewritten_every_run() {
    // The resident already holds the merge, and the mover's URL is another plan's target,
    // so nothing is absorbed either; rewriting it would recur forever.
    let mut resident = bookmark("https://collide/");
    resident.note = "settled".into();
    let mover = bookmark("https://x/mover");
    let other = bookmark("https://x/other");
    let slice = vec![mover.clone(), other.clone()];
    let all = vec![resident.clone(), mover, other];

    let pass = FakePass(move |bookmark: &Bookmark| {
        if bookmark.url.as_str().ends_with("/mover") {
            return Ok(Plan::Bookmark(Bookmark {
                url: u("https://collide/"),
                note: "settled".into(),
                ..unchanged_plan(bookmark)
            }));
        }
        // Targets the mover's URL, so the mover's URL is never absorbed.
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://x/mover"),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &pass).await;
    let written = pinboard.updated_urls();
    assert!(
        !written.iter().any(|url| url == "https://collide/"),
        "the settled record must not be rewritten: {written:?}"
    );
    assert_eq!(outcome.refused, 0);
}

#[tokio::test]
async fn a_bookmark_is_not_a_resident_of_its_own_plan() {
    // A bookmark staying at its own URL finds itself there in the live view; merging with
    // itself would resurrect what its plan removed.
    let mut stored = bookmark("https://x/mine");
    stored.tags = tag_list(&["keep", "drop-me"]);
    stored.note = "stale note".into();
    let books = vec![stored];

    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            tags: tag_list(&["keep"]),
            note: "fresh note".into(),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.refused, 0);
    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert!(
        !updated[0].tags.contains(&"drop-me".to_owned()),
        "the plan dropped this tag; merging with itself would bring it back: {updated:?}"
    );
    assert_eq!(
        updated[0].extended, "fresh note",
        "the stale note must not be merged back in"
    );
}

#[tokio::test]
async fn rewrite_onto_a_resident_outside_the_slice_merges_with_it() {
    // A plan can target a URL its own filter excludes, as HackerNews rewrites a story to
    // its article, so a residency check over the slice alone would miss the resident.
    let mut mover = bookmark("https://x/mine");
    mover.note = "from the mover".into();
    mover.tags = tag_list(&["moved"]);
    let mut outsider = bookmark("https://other/resident");
    outsider.note = "hand written".into();
    outsider.tags = tag_list(&["keepme"]);
    outsider.title = "Resident title".into();
    let slice = vec![mover.clone()];
    let all = vec![mover, outsider];

    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://other/resident"),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &pass).await;
    assert_eq!(outcome.refused, 0);
    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].url, "https://other/resident");
    // The resident leads, so its title survives and its notes and tags are kept.
    assert_eq!(updated[0].description, "Resident title");
    assert!(
        updated[0].extended.contains("hand written"),
        "{:?}",
        updated[0].extended
    );
    assert!(
        updated[0].extended.contains("from the mover"),
        "{:?}",
        updated[0].extended
    );
    assert!(
        updated[0].tags.contains(&"keepme".to_owned()),
        "{:?}",
        updated[0].tags
    );
    assert!(
        updated[0].tags.contains(&"moved".to_owned()),
        "{:?}",
        updated[0].tags
    );
    assert_eq!(*pinboard.deleted.borrow(), strings(&["https://x/mine"]));
}

#[tokio::test]
async fn a_rewrite_onto_an_unoccupied_url_still_goes_through() {
    // Protecting residents must not block a rewrite onto a URL nobody has bookmarked.
    let mover = bookmark("https://x/mine");
    let slice = vec![mover.clone()];
    let all = vec![mover];

    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://other/vacant"),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &pass).await;
    assert_eq!(outcome.refused, 0);
    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].url, "https://other/vacant");
    assert_eq!(*pinboard.deleted.borrow(), strings(&["https://x/mine"]));
}

#[tokio::test]
async fn rewrite_onto_skipped_resident_merges_with_it() {
    // A skipped bookmark's stored record is current, so B's plan merges into it.
    let mut stored_a = bookmark("https://collide/");
    stored_a.tags = tag_list(&["x"]);
    stored_a.note = "from A".into();
    let mut stored_b = bookmark("https://old-b/");
    stored_b.tags = tag_list(&["y"]);
    stored_b.note = "from B".into();
    let books = vec![stored_a, stored_b];

    let pass = FakePass(|bookmark: &Bookmark| {
        if bookmark.url.as_str().contains("collide") {
            Ok(Plan::Skipped)
        } else {
            Ok(Plan::Bookmark(Bookmark {
                url: u("https://collide/"),
                ..unchanged_plan(bookmark)
            }))
        }
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.plan_failed + outcome.write_failed, 0);
    assert_eq!(outcome.refused, 0);
    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].url, "https://collide/");
    assert!(updated[0].extended.contains("from A"), "{updated:?}");
    assert!(updated[0].extended.contains("from B"), "{updated:?}");
    assert!(
        updated[0].tags.contains(&"x".to_owned()),
        "{:?}",
        updated[0].tags
    );
    assert!(
        updated[0].tags.contains(&"y".to_owned()),
        "{:?}",
        updated[0].tags
    );
    assert_eq!(*pinboard.deleted.borrow(), strings(&["https://old-b/"]));
}

#[tokio::test]
async fn rewrite_onto_a_bookmark_whose_lookup_failed_is_refused() {
    // A's end-state is unknown, so B's rewrite with `replace=yes` would destroy A's record,
    // and since a failed lookup doesn't fail the run, do so while reporting success.
    let mut stored_a = bookmark("https://collide/");
    stored_a.note = "hand written".into();
    let stored_b = bookmark("https://old-b/");
    let books = vec![stored_a, stored_b];

    let pass = FakePass(|bookmark: &Bookmark| {
        if bookmark.url.as_str().contains("collide") {
            Err(item_error())
        } else {
            Ok(Plan::Bookmark(Bookmark {
                url: u("https://collide/"),
                ..unchanged_plan(bookmark)
            }))
        }
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.plan_failed, 1);
    assert!(
        pinboard.updated.borrow().is_empty(),
        "must not write over a bookmark whose own lookup failed"
    );
    assert!(
        pinboard.deleted.borrow().is_empty(),
        "{:?}",
        pinboard.deleted.borrow()
    );
}

#[tokio::test]
async fn rewrite_onto_a_bookmark_left_unplanned_by_reauth_is_refused() {
    // Planning stops at the dead credential, so the third bookmark is never looked at, and
    // the first one's rewrite must not clobber it.
    let mover = bookmark("https://old-b/");
    let dead = bookmark("https://dead/");
    let mut resident = bookmark("https://collide/");
    resident.note = "hand written".into();
    let books = vec![mover, dead, resident];

    let pass = FakePass(|bookmark: &Bookmark| {
        if bookmark.url.as_str().contains("dead") {
            return Err(SourceError::Halted(Halt::Reauth("token expired".into())));
        }
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://collide/"),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert!(
        matches!(outcome.halted, Some(Halt::Reauth(_))),
        "{:?}",
        outcome.halted
    );
    assert_eq!(
        outcome.refused, 1,
        "and the rewrite is reported, not just dropped"
    );
    assert!(
        pinboard.updated.borrow().is_empty(),
        "must not write over a bookmark reauth left unplanned"
    );
    assert!(
        pinboard.deleted.borrow().is_empty(),
        "{:?}",
        pinboard.deleted.borrow()
    );
}

/// Two bookmarks planned onto the second one's URL, as a GitHub rename does with both names
/// starred. The one stored there stays, as a resident would: being in the slice is
/// invisible to the user, so it must not decide whether a bookmark is protected.
async fn run_rename_collision(
    pinboard: &FakePinboard,
    sitting: Bookmark,
    mover: Bookmark,
) -> PassOutcome {
    let target = sitting.url.clone();
    let books = vec![mover, sitting];
    let pass = FakePass(move |bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: target.clone(),
            // A real change, so "nothing was written" asserts the refusal, not a no-op.
            title: "refreshed".into(),
            ..unchanged_plan(bookmark)
        }))
    });
    run_over(pinboard, &books, &books, WriteMode::Live, &pass).await
}

#[tokio::test]
async fn a_collision_onto_a_stored_bookmark_refuses_on_a_visibility_mismatch() {
    // As with a resident: merging a private mover into the public one would unshare it.
    let mut sitting = bookmark("https://github.com/new/name");
    sitting.public = true;
    let mut mover = bookmark("https://github.com/old/name");
    mover.public = false;
    mover.note = "private annotation".into();
    let pinboard = FakePinboard::default();

    let outcome = run_rename_collision(&pinboard, sitting, mover).await;
    assert_eq!(outcome.refused, 1);
    let updated = pinboard.updated.borrow();
    assert_eq!(
        updated.len(),
        1,
        "the bookmark that stays still gets its plan"
    );
    assert_eq!(updated[0].url, "https://github.com/new/name");
    assert!(
        updated[0].shared,
        "a public bookmark must not be silently unshared by a collision"
    );
    assert!(
        !updated[0].extended.contains("private annotation"),
        "and the held-back bookmark's note must not reach it"
    );
    assert!(
        pinboard.deleted.borrow().is_empty(),
        "the held-back bookmark must not be absorbed"
    );
}

#[tokio::test]
async fn a_collision_onto_a_stored_bookmark_keeps_its_date_and_reading_state() {
    // The bookmark at the target keeps its date and to-read state rather than taking the
    // mover's under `merge_bookmarks`'s earliest/any rules.
    let mut sitting = bookmark("https://github.com/new/name");
    sitting.read_later = false;
    sitting.timestamp = crate::timefmt::from_unix(1_700_000_000);
    sitting.note = "sitting".into();
    let mut mover = bookmark("https://github.com/old/name");
    mover.read_later = true;
    mover.timestamp = crate::timefmt::from_unix(1_000_000);
    mover.note = "mover".into();
    let pinboard = FakePinboard::default();

    let outcome = run_rename_collision(&pinboard, sitting, mover).await;
    assert_eq!(outcome.refused, 0);
    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].url, "https://github.com/new/name");
    assert!(!updated[0].toread, "must not pick up the mover's to-read");
    assert_eq!(
        updated[0].dt,
        crate::timefmt::to_rfc3339(crate::timefmt::from_unix(1_700_000_000).unwrap()).unwrap(),
        "must not be backdated to the mover's date"
    );
    assert_eq!(
        updated[0].extended, "sitting\n\nmover",
        "the record that stays leads the merge, so its note is the base"
    );
    assert_eq!(
        *pinboard.deleted.borrow(),
        strings(&["https://github.com/old/name"])
    );
}

#[tokio::test]
async fn a_collision_refuses_when_a_public_mover_lands_on_a_private_bookmark() {
    // Public A onto private B, which stays: narrowing A into B discloses nothing, but still
    // unshares a bookmark the user chose to share, then deletes it.
    let mut stored_a = bookmark("https://old-a/");
    stored_a.public = true;
    let mut stored_b = bookmark("https://collide/");
    stored_b.public = false;
    let books = vec![stored_a, stored_b];

    let pass = FakePass(|bookmark: &Bookmark| {
        if bookmark.url.as_str().contains("old-a") {
            Ok(Plan::Bookmark(Bookmark {
                url: u("https://collide/"),
                ..unchanged_plan(bookmark)
            }))
        } else {
            // A real change, so "B was not merged into" is not "B had nothing to write".
            Ok(Plan::Bookmark(Bookmark {
                title: "refreshed".into(),
                ..unchanged_plan(bookmark)
            }))
        }
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.plan_failed + outcome.write_failed, 0);
    assert_eq!(outcome.refused, 1);
    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1, "B still gets its own plan");
    assert_eq!(updated[0].url, "https://collide/");
    assert!(!updated[0].shared, "B is not widened by the held-back A");
    assert!(
        pinboard.deleted.borrow().is_empty(),
        "the refused mover must not be deleted"
    );
}

#[tokio::test]
async fn an_emptied_group_is_not_counted_as_a_refusal_of_its_own() {
    // Four plans held back abandon four writes. The group at `a/` empties and is marked
    // occupied too; counting it again would make five and preview an empty group.
    let mut pub_to_t = bookmark("https://p1/");
    pub_to_t.public = true;
    let mut priv_to_t = bookmark("https://p2/");
    priv_to_t.public = false;
    let mut pub_to_a = bookmark("https://p3/");
    pub_to_a.public = true;
    let mut priv_to_a = bookmark("https://p4/");
    priv_to_a.public = false;
    let books = vec![pub_to_t, priv_to_t, pub_to_a, priv_to_a];

    let pass = FakePass(|bookmark: &Bookmark| {
        let target = match bookmark.url.as_str() {
            "https://p1/" | "https://p2/" => "https://a/",
            _ => "https://p1/",
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(target),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run_dry(&pinboard, &books, &pass).await;
    assert_eq!(outcome.refused, 4, "one per abandoned write, not per group");
    assert!(
        !outcome
            .preview
            .iter()
            .any(|line| line.contains("https://p1/")
                && line.starts_with("[dry-run]")
                && outcome.preview.iter().filter(|l| *l == line).count() > 1),
        "no group is previewed twice: {:?}",
        outcome.preview
    );
    assert!(
        pinboard.updated.borrow().is_empty(),
        "{:?}",
        pinboard.updated.borrow()
    );
}

#[tokio::test]
async fn a_group_emptied_by_a_refusal_no_longer_protects_its_url() {
    // Once a refusal empties a group, no write owns its target, so a bookmark leaving that
    // URL must delete its old record. Otherwise it is stranded at both URLs for good, as
    // every later run repeats the same refusal.
    let mut leaving = bookmark("https://t/");
    leaving.public = false;
    let mut public_peer = bookmark("https://a/");
    public_peer.public = true;
    let mut private_peer = bookmark("https://b/");
    private_peer.public = false;
    let books = vec![leaving, public_peer, private_peer];

    let pass = FakePass(|bookmark: &Bookmark| {
        let target = match bookmark.url.as_str() {
            "https://t/" => "https://u/",
            _ => "https://t/",
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(target),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.refused, 2, "the disagreeing peers stay put");
    assert_eq!(
        *pinboard.deleted.borrow(),
        strings(&["https://t/"]),
        "and the bookmark that did move must not be left behind at its old URL"
    );
}

#[tokio::test]
async fn colliding_peers_that_disagree_are_all_refused() {
    // Both move to a new URL, so there is no record whose visibility to defer to; picking
    // private would unshare a bookmark the user chose to share, then delete it.
    let mut stored_a = bookmark("https://old-a/");
    stored_a.public = true;
    stored_a.note = "public note".into();
    let mut stored_b = bookmark("https://old-b/");
    stored_b.public = false;
    let books = vec![stored_a, stored_b];

    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://new/"),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.plan_failed + outcome.write_failed, 0);
    assert_eq!(outcome.refused, 2, "neither peer may write");
    assert!(
        pinboard.updated.borrow().is_empty(),
        "{:?}",
        pinboard.updated.borrow()
    );
    assert!(
        pinboard.deleted.borrow().is_empty(),
        "and neither is absorbed — the public one must not vanish"
    );
}

#[tokio::test]
async fn colliding_peers_that_agree_still_merge() {
    // The mirror, so refusing on disagreement can't be over-applied unnoticed.
    let mut stored_a = bookmark("https://old-a/");
    stored_a.public = true;
    stored_a.note = "from A".into();
    let mut stored_b = bookmark("https://old-b/");
    stored_b.public = true;
    stored_b.note = "from B".into();
    let books = vec![stored_a, stored_b];

    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://new/"),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.refused, 0);
    let updated = pinboard.updated.borrow();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].url, "https://new/");
    assert!(
        updated[0].shared,
        "agreeing peers keep the visibility they share"
    );
    // Which note leads is slice order, invisible to the user, so it is not pinned.
    assert!(
        updated[0].extended.contains("from A"),
        "{:?}",
        updated[0].extended
    );
    assert!(
        updated[0].extended.contains("from B"),
        "{:?}",
        updated[0].extended
    );
    assert_eq!(pinboard.deleted.borrow().len(), 2);
}

#[tokio::test]
async fn a_dry_run_pass_still_advances_the_view() {
    // A preview must show what a later pass changes because an earlier one wrote, so a dry
    // run goes through the store, which withholds the network.
    let books = vec![bookmark("https://x/mine")];
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://x/moved"),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();
    let store = store(&pinboard, &books, WriteMode::DryRun);

    let outcome = run_pass(&store, &books, "test", NO_DATING, &pass).await;
    assert_eq!(outcome.changed, 1);

    assert!(
        store.resident(&u("https://x/moved")).is_some(),
        "the next pass must preview from the state this one would leave"
    );
    assert_eq!(store.resident(&u("https://x/mine")), None);
    assert!(pinboard.updated.borrow().is_empty(), "and write nothing");
    assert!(
        pinboard.deleted.borrow().is_empty(),
        "{:?}",
        pinboard.deleted.borrow()
    );
}

#[tokio::test]
async fn dry_run_renders_every_field_and_writes_nothing() {
    // Two bookmarks, for both notes branches: "(removed)" and new notes.
    let books = vec![bookmark("https://empty/"), bookmark("https://full/")];
    let pass = FakePass(|bookmark: &Bookmark| {
        let note = if bookmark.url.as_str().contains("empty") {
            String::new()
        } else {
            "new notes".into()
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(&format!("{}new", bookmark.url)),
            title: "New".into(),
            note,
            tags: tag_list(&["x"]),
            // A datable source time, so the `date ->` line renders.
            timestamp: crate::timefmt::from_unix(1_700_000_000),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let dates = DateOpts {
        use_post_date: true,
        max_age_days: 1_000_000,
        stale_to_now: false,
    };
    let outcome = run_pass(
        &store(&pinboard, &books, WriteMode::DryRun),
        &books,
        "test",
        dates,
        &pass,
    )
    .await;
    assert_eq!(outcome.plan_failed + outcome.write_failed, 0);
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
    assert_eq!(
        outcome.preview,
        vec![
            "[dry-run] https://empty/",
            "          url   -> https://empty/new",
            "          title -> New",
            "          notes -> (removed)",
            "          tags  -> [x]",
            "          date  -> 2023-11-14T22:13:20Z",
            "[dry-run] https://full/",
            "          url   -> https://full/new",
            "          title -> New",
            "          notes -> new notes",
            "          tags  -> [x]",
            "          date  -> 2023-11-14T22:13:20Z",
        ]
    );
}

/// stdout carries the preview lines as kept, then the tally.
#[tokio::test]
async fn a_dry_run_prints_its_preview_then_the_tally() {
    let books = vec![bookmark("https://a/")];
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            title: "New".into(),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let (outcome, out) =
        crate::test_support::capturing_stdout(run_dry(&pinboard, &books, &pass)).await;

    assert_eq!(
        out,
        "[dry-run] https://a/\n\
         \x20         title -> New\n\
         [dry-run] 1 bookmark(s) would change.\n"
    );
    assert_eq!(
        outcome.preview,
        ["[dry-run] https://a/", "          title -> New"]
    );
}

#[tokio::test]
async fn a_dry_run_previews_a_merge_and_its_absorbed_urls() {
    // One `absorb` line per URL the merge would delete: the destructive half of a merge.
    let mut resident = bookmark("https://target/");
    resident.note = "resident".into();
    resident.tags = tag_list(&["rt"]);
    let mut mover = bookmark("https://mover/");
    mover.note = "mover".into();
    mover.tags = tag_list(&["mt"]);
    let slice = vec![mover.clone()];
    let all = vec![mover, resident];

    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::DryRun, &pass).await;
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
    assert_eq!(
        outcome.preview,
        vec![
            "[dry-run] https://target/",
            "          title -> Title",
            "          notes -> resident\n\nmover",
            "          tags  -> [rt mt]",
            "          date  -> 2020-01-01T00:00:00Z",
            "          public-> false",
            "          toread-> false",
            "          absorb https://mover/",
        ]
    );
}

#[tokio::test]
async fn a_merge_keeps_repeated_blocks_as_its_dry_run_shows_and_settles() {
    const FENCED: &str = "```\n\ncode\n\n```";
    let resident = Bookmark {
        note: "mine".into(),
        ..bookmark("https://collide/")
    };
    let mover = Bookmark {
        note: FENCED.into(),
        ..bookmark("https://x/mover")
    };
    let slice = vec![mover.clone(), bookmark("https://x/other")];
    let pass = FakePass(|bookmark: &Bookmark| {
        let is_mover = bookmark.note == FENCED;
        // Another plan targets the mover's URL, so it is never absorbed.
        let target = if is_mover {
            "https://collide/"
        } else {
            "https://x/mover"
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(target),
            ..unchanged_plan(bookmark)
        }))
    });
    let note_written = async |resident: &Bookmark| {
        let all = [slice.clone(), vec![resident.clone()]].concat();
        let pinboard = FakePinboard::default();
        let shown = run_over(&pinboard, &all, &slice, WriteMode::DryRun, &pass).await;
        let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &pass).await;
        assert_eq!((outcome.refused, outcome.write_failed), (0, 0));
        let updated = pinboard.updated.borrow();
        let write = updated.iter().find(|call| call.url == "https://collide/");
        let note = write.map(|call| call.extended.clone());
        let line = note
            .as_ref()
            .map(|note| format!("          notes -> {note}"));
        let mut shown = shown.preview.into_iter();
        assert_eq!(shown.find(|line| line.contains("notes -> mine")), line);
        note
    };

    let merged = format!("mine\n\n{FENCED}");
    assert_eq!(note_written(&resident).await, Some(merged.clone()));
    let settled = Bookmark {
        note: merged,
        ..resident
    };
    assert_eq!(note_written(&settled).await, None);
}

/// More short blocks than a `posts/add` URL holds.
const BLOCKS_PAST_THE_LIMIT: usize = 800;

/// A note of [`BLOCKS_PAST_THE_LIMIT`] short blocks, too long for a `posts/add` URL.
fn note_pinboard_trims() -> String {
    (0..BLOCKS_PAST_THE_LIMIT)
        .map(|n| format!("block {n:03}"))
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[tokio::test]
async fn a_merge_onto_a_trimmed_note_is_not_rewritten_every_run() {
    // The resident holds the trimmed note the mover plans onto it, and the mover's URL is
    // another plan's target, so it is never absorbed. Merging appends the blocks the trim
    // cut off; fitted, the merge is the stored record again.
    let pinboard = FakePinboard::trimming();
    let resident = pinboard.fit(Bookmark {
        note: note_pinboard_trims(),
        ..bookmark("https://collide/")
    });
    assert!(
        resident.note.ends_with(TRUNCATION_MARKER),
        "{:?}",
        resident.note
    );
    let mover = bookmark("https://x/mover");
    let other = bookmark("https://x/other");
    let slice = vec![mover.clone(), other.clone()];
    let all = vec![resident, mover, other];

    let pass = FakePass(move |bookmark: &Bookmark| {
        let (url, note) = if bookmark.url.as_str().ends_with("/mover") {
            ("https://collide/", note_pinboard_trims())
        } else {
            ("https://x/mover", bookmark.note.clone())
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(url),
            note,
            ..unchanged_plan(bookmark)
        }))
    });

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &pass).await;
    let written = pinboard.updated_urls();
    assert!(
        !written.iter().any(|url| url == "https://collide/"),
        "the trimmed record must not be rewritten: {written:?}"
    );
    assert_eq!(outcome.write_failed, 0);
    assert_eq!(outcome.refused, 0, "the mover loses nothing it could keep");
}

#[tokio::test]
async fn a_whole_note_too_long_to_write_is_not_cut_when_nothing_changed() {
    // Saved through Pinboard's web form, which has no URL limit. Cleanup has nothing to
    // change, so it must not write the bookmark back, cut.
    let pinboard = FakePinboard::trimming();
    let mut stored = bookmark("https://long/");
    stored.note = note_pinboard_trims();
    let mut resident = bookmark("https://collide/");
    resident.note = note_pinboard_trims();
    let incoming = bookmark("https://x/incoming");
    let other = bookmark("https://x/other");
    let slice = vec![stored.clone(), incoming.clone(), other.clone()];
    let all = vec![stored, resident, incoming, other];

    let pass = FakePass(|bookmark: &Bookmark| {
        let url = match bookmark.url.as_str() {
            // The resident's own content, from a URL another plan targets.
            "https://x/incoming" => {
                return Ok(Plan::Bookmark(Bookmark {
                    url: u("https://collide/"),
                    note: note_pinboard_trims(),
                    ..unchanged_plan(bookmark)
                }));
            }
            "https://x/other" => u("https://x/incoming"),
            _ => bookmark.url.clone(),
        };
        Ok(Plan::Bookmark(Bookmark {
            url,
            ..unchanged_plan(bookmark)
        }))
    });

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &pass).await;
    let written = pinboard.updated_urls();
    assert_eq!(
        written,
        ["https://x/incoming"],
        "only the real move is written"
    );
    assert_eq!(outcome.write_failed, 0);
}

#[tokio::test]
async fn a_dry_run_previews_the_note_as_pinboard_will_store_it() {
    let pinboard = FakePinboard::trimming();
    // The incumbent's plan grows its note past the limit, and the kept part still holds the
    // mover's note, so the mover is absorbed.
    let books = vec![
        bookmark("https://single/"),
        bookmark("https://target/"),
        bookmark("https://mover/"),
    ];
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(match bookmark.url.as_str() {
            "https://mover/" => Bookmark {
                url: u("https://target/"),
                note: "block 000".into(),
                ..unchanged_plan(bookmark)
            },
            _ => Bookmark {
                note: note_pinboard_trims(),
                ..unchanged_plan(bookmark)
            },
        }))
    });

    let (outcome, logs) = crate::test_support::capturing_logs(run_over(
        &pinboard,
        &books,
        &books,
        WriteMode::DryRun,
        &pass,
    ))
    .await;
    assert_eq!(outcome.refused, 0, "{:?}", outcome.preview);
    let notes: Vec<&String> = outcome
        .preview
        .iter()
        .filter(|line| line.trim_start().starts_with("notes ->"))
        .collect();
    assert_eq!(notes.len(), 2, "{:?}", outcome.preview);
    for line in notes {
        assert!(line.ends_with(TRUNCATION_MARKER), "{line}");
    }
    let cut_warnings = crate::test_support::warnings(&logs)
        .into_iter()
        .filter(|line| line.contains("note trimmed to fit Pinboard's request URL"))
        .count();
    assert_eq!(cut_warnings, 2, "{logs:#?}");
}

#[tokio::test]
async fn a_change_wholly_past_the_cut_is_not_written() {
    // Writing it would only cut the stored note: the appended line is cut off again.
    let pinboard = FakePinboard::trimming();
    let mut stored = bookmark("https://long/");
    stored.note = note_pinboard_trims();
    let books = vec![stored];
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            note: format!(
                "{}\n\nHN Link: https://news.ycombinator.com/item?id=1",
                bookmark.note
            ),
            ..unchanged_plan(bookmark)
        }))
    });

    let (outcome, logs) = crate::test_support::capturing_logs(run(&pinboard, &books, &pass)).await;
    assert_eq!(outcome.changed, 0);
    assert!(
        pinboard.updated.borrow().is_empty(),
        "{:?}",
        pinboard.updated.borrow()
    );
    assert!(crate::test_support::warnings(&logs).is_empty(), "{logs:#?}");
}

#[tokio::test]
async fn a_note_stored_cut_shorter_than_a_write_now_keeps_is_rewritten_once() {
    // Stored cut short, as a smaller budget once cut it; the plan is the whole note again.
    let pinboard = FakePinboard::trimming();
    let whole = note_pinboard_trims();
    let kept_now = pinboard
        .fit(Bookmark {
            note: whole.clone(),
            ..bookmark("https://long/")
        })
        .note;
    let stored = Bookmark {
        note: format!("{}{TRUNCATION_MARKER}", &whole[..kept_now.len() / 2]),
        ..bookmark("https://long/")
    };
    let pass = FakePass(move |bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            note: whole.clone(),
            ..unchanged_plan(bookmark)
        }))
    });

    let (first, _, after) = run_twice(std::slice::from_ref(&stored), &pass).await;
    assert_eq!(first.changed, 1);
    assert_eq!(after[0].note, kept_now);
}

/// `stored` left as it is by two runs of `pass` and a dry one, each naming it as refused.
async fn assert_left_whole<C: CleanupPass>(stored: &Bookmark, pass: &C) {
    let books = std::slice::from_ref(stored);
    for run_number in 1..=2 {
        let pinboard = FakePinboard::trimming();
        let (outcome, logs) =
            crate::test_support::capturing_logs(run(&pinboard, books, pass)).await;
        assert!(
            pinboard.ops.borrow().is_empty(),
            "run {run_number}: {:?}",
            pinboard.updated_urls()
        );
        assert_eq!((outcome.changed, outcome.refused), (0, 1), "{run_number}");
        assert_eq!(outcome.write_failed, 0);
        assert!(
            crate::test_support::warnings(&logs)
                .iter()
                .any(|line| line.contains(stored.url.as_str())
                    && line.contains("it would cut the end off a note to fit")),
            "run {run_number}: {logs:#?}"
        );
    }
    let outcome = run_dry(&FakePinboard::trimming(), books, pass).await;
    assert_eq!((outcome.changed, outcome.refused), (0, 1));
    assert!(
        outcome
            .preview
            .iter()
            .any(|line| line.contains("(refused: it would cut the end off a note")),
        "{:?}",
        outcome.preview
    );
}

/// A bookmark with a note only Pinboard's website can save, longer than any write holds.
fn with_a_note_too_long_to_write(url: &str) -> Bookmark {
    Bookmark {
        note: note_pinboard_trims(),
        ..bookmark(url)
    }
}

#[tokio::test]
async fn a_change_that_would_cut_a_whole_note_leaves_the_bookmark_alone() {
    let retag = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            tags: tag_list(&["a", "b", "new"]),
            ..unchanged_plan(bookmark)
        }))
    });
    let retitle_and_append = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            title: "New".into(),
            note: format!("{}\n\nmore", bookmark.note),
            ..unchanged_plan(bookmark)
        }))
    });
    let stored = with_a_note_too_long_to_write("https://long/");
    assert_left_whole(&stored, &retag).await;
    assert_left_whole(&stored, &retitle_and_append).await;
    assert_left_whole(&stored, &onto_target()).await;
}

const REPEAT: &str = "Read this again once the new version is out!";

/// A bookmark whose note ends with [`REPEAT`], which it starts with, and is a little too long
/// to write.
fn with_a_repeat_at_the_limit(url: &str) -> Bookmark {
    let with_filling = |count: usize| Bookmark {
        note: format!("{REPEAT}\n\n{}\n\n{REPEAT}", "b".repeat(count)),
        ..bookmark(url)
    };
    let pinboard = FakePinboard::trimming();
    let fits = |count: &usize| pinboard.fit(with_filling(*count)) == with_filling(*count);
    let count = (7000..9000).find(|count| !fits(count));
    with_filling(count.expect("the note gets too long"))
}

/// The first copy of a paragraph doesn't stand for the one that is cut, so nothing changes.
#[tokio::test]
async fn a_change_that_would_cut_a_repeated_paragraph_leaves_the_bookmark_alone() {
    let paragraph = "a".repeat(5000);
    let twice = |separator: &str| Bookmark {
        note: [&*paragraph, &*paragraph].join(separator),
        ..bookmark("https://twice/")
    };
    let retag = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            tags: tag_list(&["a", "b", "new"]),
            ..unchanged_plan(bookmark)
        }))
    });
    for stored in [
        twice("\n\n"),
        twice("\r\n\r\n"),
        with_a_repeat_at_the_limit("https://end/"),
    ] {
        for on_duplicate in [OnDuplicate::LeaveAlone, OnDuplicate::Merge] {
            let pinboard = FakePinboard::trimming();
            let view = AccountView::new(vec![stored.clone()]);
            let store = CleanupStore::new(&pinboard, view, WriteMode::Live, on_duplicate);
            let books = std::slice::from_ref(&stored);

            let outcome = run_pass(&store, books, "test", NO_DATING, &retag).await;

            assert!(pinboard.ops.borrow().is_empty(), "{on_duplicate:?}");
            assert_eq!((outcome.changed, outcome.refused), (0, 1));
        }
    }
}

/// `one` repeats a paragraph, and has room for both copies only until another note is there.
#[tokio::test]
async fn a_merge_leaves_out_a_bookmark_whose_repeated_paragraph_it_would_cut() {
    let one = Bookmark {
        note: ["a".repeat(3000), "a".repeat(3000)].join("\n\n"),
        ..bookmark("https://one/")
    };
    let resident = Bookmark {
        note: "c".repeat(3000),
        ..bookmark("https://target/")
    };
    let (first, second, after) = run_twice(&[resident, one.clone()], &onto_target()).await;
    assert_eq!((first.refused, second.changed), (1, 0));
    assert!(after.contains(&one), "{after:?}");
    assert!(after.iter().all(|b| !b.note.ends_with(TRUNCATION_MARKER)));
}

/// Two copies of one note are one, repeated paragraph and all, however little room is left.
#[tokio::test]
async fn a_copy_of_a_note_with_a_repeated_paragraph_still_merges() {
    let note = ["a".repeat(3500), "a".repeat(3500)].join("\n\n");
    let noted = |url: &str| Bookmark {
        note: note.clone(),
        ..bookmark(url)
    };
    let books = [noted("https://target/"), noted("https://copy/")];
    let (first, _, after) = run_twice(&books, &onto_target()).await;
    assert_eq!((first.changed, first.refused), (1, 0));
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].note, note);
}

/// A merge writes a paragraph once that the note it starts from has, so nothing was cut.
#[tokio::test]
async fn a_note_that_repeats_the_whole_of_the_targets_still_merges() {
    let noted = |url: &str, note: &str| Bookmark {
        note: note.into(),
        ..bookmark(url)
    };
    let target = noted("https://target/", "X");
    let books = [target.clone(), noted("https://twice/", "X\n\nX")];
    let (first, _, after) = run_twice(&books, &onto_target()).await;
    assert_eq!((first.changed, first.refused), (1, 0));
    assert_eq!(after, [target]);
}

/// The copy that is cut is only in the plan of the bookmark at the target; the other has one.
#[tokio::test]
async fn a_paragraph_held_once_merges_into_a_plan_whose_repeat_of_it_is_cut() {
    let mut target = with_a_repeat_at_the_limit("https://target/");
    let shortened = target.note.strip_suffix(REPEAT).unwrap().trim_end();
    target.note = shortened.to_owned();
    let once = Bookmark {
        note: REPEAT.into(),
        ..bookmark("https://once/")
    };
    let pass = onto_target_appending("https://target/", REPEAT);
    let (first, _, after) = run_twice(&[target.clone(), once], &pass).await;
    assert_eq!((first.changed, first.refused), (1, 0));
    let [merged] = after.as_slice() else {
        panic!("expected one bookmark, got {after:?}");
    };
    assert!(merged.note.starts_with(&target.note), "{merged:?}");
    assert!(!merged.note.ends_with(REPEAT), "{merged:?}");
}

/// The address goes along as the title, which leaves the note less room than it has now.
#[tokio::test]
async fn an_untitled_bookmark_is_left_alone_when_its_address_would_cut_its_note() {
    let retag = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            tags: tag_list(&["a", "c"]),
            ..unchanged_plan(bookmark)
        }))
    });
    let url = format!("https://near/{}", "long-path/".repeat(10));
    let titled = Bookmark {
        title: "T".into(),
        ..bookmark(&url)
    };
    let titled = with_note_just_under_the_budget(&FakePinboard::trimming(), &titled);
    let pinboard = FakePinboard::trimming();
    let outcome = run(&pinboard, std::slice::from_ref(&titled), &retag).await;
    assert_eq!((outcome.changed, outcome.refused), (1, 0));
    assert_eq!(pinboard.updated.borrow()[0].extended, titled.note);

    let untitled = Bookmark {
        title: String::new(),
        ..titled
    };
    assert_left_whole(&untitled, &retag).await;
}

#[tokio::test]
async fn tags_with_no_room_beside_a_whole_note_leave_the_bookmark_alone() {
    let stored =
        with_note_just_under_the_budget(&FakePinboard::trimming(), &bookmark("https://near/"));
    let pass = FakePass(|bookmark: &Bookmark| {
        let added = (0..20).map(|n| format!("added-tag-{n:02}"));
        Ok(Plan::Bookmark(Bookmark {
            tags: bookmark.tags.iter().cloned().chain(added).collect(),
            ..unchanged_plan(bookmark)
        }))
    });
    assert_left_whole(&stored, &pass).await;
}

#[tokio::test]
async fn tags_with_no_room_beside_a_note_already_cut_leave_the_bookmark_alone() {
    let stored = FakePinboard::trimming().fit(with_a_note_too_long_to_write("https://cut/"));
    assert!(stored.note.ends_with(TRUNCATION_MARKER));
    let pass = FakePass(|bookmark: &Bookmark| {
        let added = (0..20).map(|n| format!("added-tag-{n:02}"));
        Ok(Plan::Bookmark(Bookmark {
            tags: bookmark.tags.iter().cloned().chain(added).collect(),
            ..unchanged_plan(bookmark)
        }))
    });
    assert_left_whole(&stored, &pass).await;
}

#[test]
fn a_needed_line_is_held_only_whole() {
    let link = "HN Link: https://news.ycombinator.com/item?id=20";
    assert!(has_line(&format!("mine\n\n{link}"), link));
    assert!(!has_line(&format!("mine\n\n{link}0"), link));
}

#[tokio::test]
async fn a_rebuilt_note_is_still_cut() {
    let stored = Bookmark {
        note: "<blockquote>old</blockquote>".into(),
        ..bookmark("https://rebuilt/")
    };
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            note: note_pinboard_trims(),
            ..unchanged_plan(bookmark)
        }))
    });
    let (first, _, after) = run_twice(&[stored], &pass).await;
    assert_eq!((first.changed, first.refused), (1, 0));
    assert!(after[0].note.ends_with(TRUNCATION_MARKER));
}

#[tokio::test]
async fn a_merge_leaves_out_a_bookmark_whose_whole_note_it_would_cut() {
    // Whichever comes first, the short ones merge without the long one, which nothing at
    // the target holds back.
    let long = with_a_note_too_long_to_write("https://long/");
    let short = |url: &str| Bookmark {
        note: "short".into(),
        ..bookmark(url)
    };
    let (one, two) = (short("https://one/"), short("https://two/"));
    for books in [
        vec![long.clone(), one.clone(), two.clone()],
        vec![one.clone(), long.clone(), two.clone()],
        vec![one, two, long.clone()],
    ] {
        let (first, second, after) = run_twice(&books, &onto_target()).await;
        assert_eq!((first.changed, first.refused), (1, 1), "{books:?}");
        assert_eq!((second.changed, second.refused), (0, 1), "{books:?}");
        assert_eq!(after.len(), 2, "{after:?}");
        assert!(after.contains(&long), "{after:?}");
    }
}

#[tokio::test]
async fn a_bookmark_is_not_merged_into_a_cut_copy_of_its_whole_note() {
    let pinboard = FakePinboard::trimming();
    let long = with_a_note_too_long_to_write("https://long/");
    let resident = pinboard.fit(Bookmark {
        url: u("https://target/"),
        ..long.clone()
    });
    let all = vec![long.clone(), resident];
    let outcome = run_over(&pinboard, &all, &[long], WriteMode::Live, &onto_target()).await;
    assert!(
        pinboard.ops.borrow().is_empty(),
        "{:?}",
        pinboard.ops.borrow()
    );
    assert_eq!((outcome.changed, outcome.refused), (0, 1));
}

#[tokio::test]
async fn a_dry_run_previews_a_refused_target() {
    // A group refused whole over an unreadable target renders against the target, where a
    // visibility mismatch renders against the mover.
    let books = vec![bookmark("https://mover/"), bookmark("https://unreadable/")];
    let pass = FakePass(|bookmark: &Bookmark| match bookmark.url.as_str() {
        "https://unreadable/" => Err(item_error()),
        _ => Ok(Plan::Bookmark(Bookmark {
            url: u("https://unreadable/"),
            ..unchanged_plan(bookmark)
        })),
    });
    let pinboard = FakePinboard::default();

    let outcome = run_dry(&pinboard, &books, &pass).await;
    assert_eq!(outcome.refused, 1);
    assert_eq!(
        outcome.preview,
        vec![
            "[dry-run] https://unreadable/",
            "          (refused: occupied by a bookmark this pass could not read)",
        ]
    );
}

#[tokio::test]
async fn a_dry_run_previews_a_refusal() {
    // A refusal is work the real run would decline, so the preview shows it.
    let mut resident = bookmark("https://target/");
    resident.public = true;
    let mut mover = bookmark("https://mover/");
    mover.public = false;
    let slice = vec![mover.clone()];
    let all = vec![mover, resident];

    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::DryRun, &pass).await;
    assert_eq!(outcome.refused, 1);
    assert_eq!(
        outcome.preview,
        vec![
            "[dry-run] https://mover/",
            "          (refused: would merge into https://target/, which is public)",
        ]
    );
}

#[tokio::test]
async fn a_dry_run_names_a_target_occupied_by_a_refused_rewrite() {
    // A is refused onto an unreadable target, so B is refused onto A. The reasons send the
    // operator to different places, so each names its own.
    let books = vec![
        bookmark("https://unreadable/"),
        bookmark("https://a/"),
        bookmark("https://b/"),
    ];
    let pass = FakePass(|bookmark: &Bookmark| match bookmark.url.as_str() {
        "https://unreadable/" => Err(item_error()),
        "https://a/" => Ok(Plan::Bookmark(Bookmark {
            url: u("https://unreadable/"),
            ..unchanged_plan(bookmark)
        })),
        _ => Ok(Plan::Bookmark(Bookmark {
            url: u("https://a/"),
            ..unchanged_plan(bookmark)
        })),
    });
    let pinboard = FakePinboard::default();

    let outcome = run_dry(&pinboard, &books, &pass).await;
    assert_eq!(outcome.refused, 2);
    assert_eq!(
        outcome.preview,
        vec![
            "[dry-run] https://unreadable/",
            "          (refused: occupied by a bookmark this pass could not read)",
            "[dry-run] https://a/",
            "          (refused: occupied by a rewrite that was itself refused)",
        ]
    );
}

#[tokio::test]
async fn a_refusal_behind_a_failed_write_says_the_write_failed() {
    // A's move fails, so A is still at its URL and B, heading there, must be refused.
    // Only a real run can fail a write, so the reason shows in the log, not a preview.
    let books = vec![bookmark("https://a/"), bookmark("https://b/")];
    let pass = FakePass(|bookmark: &Bookmark| {
        let target = match bookmark.url.as_str() {
            "https://a/" => "https://new/",
            _ => "https://a/",
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(target),
            ..unchanged_plan(bookmark)
        }))
    });
    let mut pinboard = FakePinboard::default();
    pinboard.fail_update_urls.insert("https://new/".into());

    let (outcome, logs) = crate::test_support::capturing_logs(run(&pinboard, &books, &pass)).await;
    assert_eq!(outcome.refused, 1);
    assert_eq!(outcome.write_failed, 1);
    assert!(pinboard.ops.borrow().is_empty(), "nothing may land");
    assert!(
        logs.contains(
            &"WARN skipping cleanup write to https://a/ from https://b/: occupied by a bookmark \
              whose own rewrite failed"
                .to_owned()
        ),
        "{logs:#?}"
    );
}

#[tokio::test]
async fn a_dry_run_names_a_target_held_by_a_visibility_refusal() {
    // A is held back over visibility, so B, heading for A's URL, is refused as it would be
    // behind any other refused rewrite.
    let mut resident = bookmark("https://target/");
    resident.public = true;
    let slice = vec![bookmark("https://a/"), bookmark("https://b/")];
    let all = vec![slice[0].clone(), slice[1].clone(), resident];
    let pass = FakePass(|bookmark: &Bookmark| {
        let target = match bookmark.url.as_str() {
            "https://a/" => "https://target/",
            _ => "https://a/",
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(target),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::DryRun, &pass).await;
    assert_eq!(outcome.refused, 2);
    assert_eq!(
        outcome.preview,
        vec![
            "[dry-run] https://a/",
            "          (refused: would merge into https://target/, which is public)",
            "[dry-run] https://a/",
            "          (refused: occupied by a rewrite that was itself refused)",
        ]
    );
}

#[tokio::test]
async fn stale_to_now_settles_after_one_run() {
    // The first run re-dates the bookmark to now, within the cap, so the second must not
    // re-date it to its own "now" forever.
    let books = vec![bookmark("https://stale/")];
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            timestamp: crate::timefmt::from_unix(1_500_000_000),
            ..unchanged_plan(bookmark)
        }))
    });
    let dates = DateOpts {
        use_post_date: true,
        max_age_days: 30,
        stale_to_now: true,
    };

    let first = FakePinboard::default();
    let outcome = run_pass(
        &store(&first, &books, WriteMode::Live),
        &books,
        "test",
        dates,
        &pass,
    )
    .await;
    assert_eq!(outcome.changed, 1);
    let after_first = crate::test_support::replay(&books, &first.ops.borrow());

    let second = FakePinboard::default();
    let outcome = run_pass(
        &store(&second, &after_first, WriteMode::Live),
        &after_first,
        "test",
        dates,
        &pass,
    )
    .await;
    assert_eq!(outcome.changed, 0);
    assert!(
        second.updated.borrow().is_empty(),
        "{:?}",
        second.updated.borrow()
    );
}

#[tokio::test]
async fn stale_to_now_dates_at_whole_seconds() {
    // Pinboard keeps whole seconds, so a fractional "now" could never equal the date it
    // stores back.
    let books = vec![bookmark("https://stale/")];
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            timestamp: crate::timefmt::from_unix(1_500_000_000),
            ..unchanged_plan(bookmark)
        }))
    });
    let dates = DateOpts {
        use_post_date: true,
        max_age_days: 30,
        stale_to_now: true,
    };
    let pinboard = FakePinboard::default();
    let outcome = run_pass(
        &store(&pinboard, &books, WriteMode::Live),
        &books,
        "test",
        dates,
        &pass,
    )
    .await;
    assert_eq!(outcome.changed, 1);

    let ops = pinboard.ops.borrow();
    let [Op::Write(written)] = ops.as_slice() else {
        panic!("expected one write, got {ops:?}");
    };
    assert_eq!(written.timestamp.map(|ts| ts.nanosecond()), Some(0));
}

/// A resident at `https://target/` with a whole note too long for a write, and a mover
/// heading there whose own note is short, so all it adds is cut off by the fit.
fn long_resident_and_short_mover() -> (Bookmark, Bookmark) {
    let mut resident = bookmark("https://target/");
    resident.note = note_pinboard_trims();
    let mut mover = bookmark("https://mover/");
    mover.note = "mover".into();
    (resident, mover)
}

/// [`long_resident_and_short_mover`], with the mover's note a block the resident's whole
/// note already holds, so the merge adds nothing and the mover loses nothing.
fn long_resident_and_absorbable_mover() -> (Bookmark, Bookmark) {
    let (resident, mut mover) = long_resident_and_short_mover();
    mover.note = format!("block {:03}", BLOCKS_PAST_THE_LIMIT - 1);
    (resident, mover)
}

/// Plans every bookmark onto `https://target/`, as it is.
fn onto_target() -> FakePass<impl Fn(&Bookmark) -> Result<Plan, SourceError>> {
    FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            ..unchanged_plan(bookmark)
        }))
    })
}

#[tokio::test]
async fn a_merge_that_stores_nothing_new_only_absorbs() {
    // Writing the merge would only cut the resident's whole note, which holds the mover's,
    // so the mover is deleted and the resident left as is.
    let pinboard = FakePinboard::trimming();
    let (resident, mover) = long_resident_and_absorbable_mover();
    let all = vec![mover.clone(), resident.clone()];

    let outcome = run_over(&pinboard, &all, &[mover], WriteMode::Live, &onto_target()).await;
    assert!(
        pinboard.updated.borrow().is_empty(),
        "{:?}",
        pinboard.updated.borrow()
    );
    assert_eq!(*pinboard.deleted.borrow(), strings(&["https://mover/"]));
    assert_eq!(outcome.changed, 1);
    assert_eq!(outcome.refused, 0);
    assert_eq!(outcome.write_failed, 0);
    let account = crate::test_support::replay(&all, &pinboard.ops.borrow());
    assert_eq!(account, [resident]);
}

#[tokio::test]
async fn an_absorb_whose_delete_fails_is_half_applied() {
    let pinboard = FakePinboard {
        fail_delete_urls: ["https://mover/".to_owned()].into(),
        ..FakePinboard::trimming()
    };
    let (resident, mover) = long_resident_and_absorbable_mover();
    let all = vec![mover.clone(), resident];

    let outcome = run_over(&pinboard, &all, &[mover], WriteMode::Live, &onto_target()).await;
    assert!(
        pinboard.updated.borrow().is_empty(),
        "{:?}",
        pinboard.updated.borrow()
    );
    assert_eq!(outcome.changed, 0, "nothing in the account changed");
    assert_eq!(outcome.write_failed, 1);
}

#[tokio::test]
async fn a_mover_whose_note_would_be_cut_off_is_kept() {
    // The mover's note would land past the cut of the resident's, so absorbing it would
    // delete the only copy. It stays, refused, on every run.
    let pinboard = FakePinboard::trimming();
    let (resident, mover) = long_resident_and_short_mover();
    let all = vec![mover.clone(), resident];

    for _ in 0..2 {
        let (outcome, logs) = crate::test_support::capturing_logs(run_over(
            &pinboard,
            &all,
            std::slice::from_ref(&mover),
            WriteMode::Live,
            &onto_target(),
        ))
        .await;
        assert!(
            pinboard.ops.borrow().is_empty(),
            "{:?}",
            pinboard.ops.borrow()
        );
        assert_eq!(outcome.changed, 0);
        assert_eq!(outcome.refused, 1);
        assert_eq!(outcome.write_failed, 0);
        assert!(
            crate::test_support::warnings(&logs)
                .iter()
                .any(|line| line
                    .contains("not merging https://mover/ into https://target/: its note")),
            "{logs:#?}"
        );
    }
}

#[tokio::test]
async fn a_kept_mover_keeps_its_url_from_another_rewrite() {
    // Held back, the mover still lives at its URL, so the plan onto it is refused too.
    let pinboard = FakePinboard::trimming();
    let (resident, mover) = long_resident_and_short_mover();
    let other = bookmark("https://other/");
    let slice = vec![mover.clone(), other.clone()];
    let all = vec![mover, other, resident];
    let pass = FakePass(|bookmark: &Bookmark| {
        let url = match bookmark.url.as_str() {
            "https://other/" => "https://mover/",
            _ => "https://target/",
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(url),
            ..unchanged_plan(bookmark)
        }))
    });

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &pass).await;
    assert!(
        pinboard.ops.borrow().is_empty(),
        "{:?}",
        pinboard.ops.borrow()
    );
    assert_eq!(outcome.refused, 2, "the mover, then the plan onto its URL");
}

#[tokio::test]
async fn a_merge_writes_without_a_mover_whose_note_it_would_cut() {
    // Nothing is stored at the target. The second mover's note would be cut off after the
    // first's, so the first moves alone.
    let pinboard = FakePinboard::trimming();
    let mut first = bookmark("https://first/");
    first.note = "first".into();
    let mut second = bookmark("https://second/");
    second.note = note_pinboard_trims();
    let books = vec![first.clone(), second.clone()];

    let outcome = run(&pinboard, &books, &onto_target()).await;
    assert_eq!(outcome.changed, 1);
    assert_eq!(outcome.refused, 1);
    let account = crate::test_support::replay(&books, &pinboard.ops.take());
    assert_eq!(
        account,
        [
            second,
            Bookmark {
                url: u("https://target/"),
                ..first
            }
        ]
    );

    let again = run(&pinboard, &account, &onto_target()).await;
    assert!(
        pinboard.ops.borrow().is_empty(),
        "{:?}",
        pinboard.ops.borrow()
    );
    assert_eq!((again.changed, again.refused), (0, 1));
}

#[tokio::test]
async fn a_member_that_fits_without_a_held_one_still_merges() {
    // Only the first mover's note can't fit beside the resident's. Re-merging after holding
    // it back lets the second merge in either snapshot order.
    for reversed in [false, true] {
        let pinboard = FakePinboard::trimming();
        let mut resident = bookmark("https://target/");
        resident.note = "resident".into();
        let mut long = bookmark("https://long/");
        long.note = note_pinboard_trims();
        let mut short = bookmark("https://short/");
        short.note = "short".into();
        let mut slice = vec![long.clone(), short];
        if reversed {
            slice.reverse();
        }
        let mut all = slice.clone();
        all.push(resident);

        let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &onto_target()).await;
        assert_eq!((outcome.changed, outcome.refused), (1, 1), "{reversed}");
        let account = crate::test_support::replay(&all, &pinboard.ops.borrow());
        let at_target = account
            .iter()
            .find(|bookmark| bookmark.url.as_str() == "https://target/")
            .expect("the resident stays");
        assert_eq!(at_target.note, "resident\n\nshort", "{reversed}");
        assert!(account.contains(&long), "{reversed}: {account:?}");
    }
}

#[tokio::test]
async fn an_incumbent_is_never_held_back_for_its_own_cut() {
    // The incumbent's plan grows its note past the limit, which a lone rewrite cuts too. It
    // leads, and only the mover cut off after it is held back.
    let pinboard = FakePinboard::trimming();
    let incumbent = bookmark("https://target/");
    let mut mover = bookmark("https://mover/");
    mover.note = "mover".into();
    let books = vec![incumbent, mover.clone()];
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            note: if bookmark.url.as_str() == "https://target/" {
                note_pinboard_trims()
            } else {
                bookmark.note.clone()
            },
            ..unchanged_plan(bookmark)
        }))
    });

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!((outcome.changed, outcome.refused), (1, 1));
    let account = crate::test_support::replay(&books, &pinboard.ops.borrow());
    assert_eq!(account.len(), 2, "{account:?}");
    assert!(
        account[0].note.ends_with(TRUNCATION_MARKER),
        "the incumbent is rewritten in place, cut"
    );
    assert_eq!(account[1], mover);
}

#[tokio::test]
async fn a_held_mover_in_a_ring_of_moves_loses_no_bookmark() {
    // `p` at the target moves to `u`, whose `m` moves to the target, as does `n`. `m`'s
    // note fits alone, not beside `n`'s. With `n` first, `m` is held at `u`, which refuses
    // `p` there, which keeps `p` at the target and refuses the merge too. With `m` first,
    // `n` is held and the swap is refused. No order may lose any of the three.
    let p = bookmark("https://target/");
    let m = with_note_just_under_the_budget(&FakePinboard::trimming(), &bookmark("https://u/"));
    let mut n = bookmark("https://n/");
    n.note = "n, longer than the room m leaves".into();
    let at_target = |note: String| Bookmark {
        note,
        ..bookmark("https://target/")
    };
    let alone = at_target(m.note.clone());
    assert_eq!(FakePinboard::trimming().fit(alone.clone()), alone);
    for note in [
        format!("{}\n\n{}", n.note, m.note),
        format!("{}\n\n{}", m.note, n.note),
    ] {
        let beside = at_target(note);
        assert_ne!(FakePinboard::trimming().fit(beside.clone()), beside);
    }
    let pass = FakePass(|bookmark: &Bookmark| {
        let url = if bookmark.url.as_str() == "https://target/" {
            "https://u/"
        } else {
            "https://target/"
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(url),
            ..unchanged_plan(bookmark)
        }))
    });

    for books in [
        vec![n.clone(), m.clone(), p.clone()],
        vec![p.clone(), n.clone(), m.clone()],
        vec![m.clone(), n.clone(), p.clone()],
        vec![p.clone(), m.clone(), n.clone()],
    ] {
        let pinboard = FakePinboard::trimming();
        let outcome = run(&pinboard, &books, &pass).await;
        assert_eq!(outcome.write_failed, 0);
        let account = crate::test_support::replay(&books, &pinboard.ops.borrow());
        assert_eq!(account.len(), 3, "{books:?}: {account:?}");
        for note in ["notes", n.note.as_str(), m.note.as_str()] {
            assert!(
                account.iter().any(|bookmark| bookmark.note == note),
                "{books:?}: {account:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_merge_cuts_its_leading_note_as_a_lone_rewrite_would() {
    // Nothing is stored at the target, so the first mover's rebuilt note is the base, cut as
    // a lone rewrite would cut it. A member whose note the kept part holds merges beside it.
    let pinboard = FakePinboard::trimming();
    let first = bookmark("https://first/");
    let mut second = bookmark("https://second/");
    second.note = "block 000".into();
    let books = vec![first, second];

    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            note: if bookmark.url.as_str() == "https://first/" {
                note_pinboard_trims()
            } else {
                bookmark.note.clone()
            },
            ..unchanged_plan(bookmark)
        }))
    });

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.refused, 0);
    assert_eq!(
        *pinboard.deleted.borrow(),
        strings(&["https://first/", "https://second/"])
    );
}

#[tokio::test]
async fn a_merge_never_cuts_the_note_of_the_bookmark_that_stays() {
    // The mover's note adds nothing, but its extra tag would cut the resident's whole note.
    let pinboard = FakePinboard::trimming();
    let resident = with_note_just_under_the_budget(&pinboard, &bookmark("https://target/"));
    let mut mover = bookmark("https://mover/");
    mover.note = String::new();
    mover.tags = tag_list(&["a", "b", "a-rather-long-extra-tag-from-the-mover"]);
    let all = vec![mover.clone(), resident];

    let (outcome, logs) = crate::test_support::capturing_logs(run_over(
        &pinboard,
        &all,
        &[mover],
        WriteMode::Live,
        &onto_target(),
    ))
    .await;
    assert!(
        pinboard.ops.borrow().is_empty(),
        "{:?}",
        pinboard.ops.borrow()
    );
    assert_eq!(outcome.refused, 1);
    assert!(
        crate::test_support::warnings(&logs)
            .iter()
            .any(|line| line.contains(
                "not merging https://mover/ into https://target/: merging it would cut the note"
            )),
        "{logs:#?}"
    );
}

#[tokio::test]
async fn a_merge_never_cuts_its_leading_note_further_than_a_lone_rewrite() {
    // Nothing is stored at the target. The first mover's note fits whole alone, but not
    // beside the second's extra tag, so the first moves alone.
    let pinboard = FakePinboard::trimming();
    let first = Bookmark {
        url: u("https://first/"),
        ..with_note_just_under_the_budget(&pinboard, &bookmark("https://target/"))
    };
    let mut second = bookmark("https://second/");
    second.note = String::new();
    second.tags = tag_list(&["a", "b", "a-rather-long-extra-tag-from-the-second"]);
    let books = vec![first.clone(), second.clone()];

    let outcome = run(&pinboard, &books, &onto_target()).await;
    assert_eq!((outcome.changed, outcome.refused), (1, 1));
    let account = crate::test_support::replay(&books, &pinboard.ops.borrow());
    assert_eq!(
        account,
        [
            second,
            Bookmark {
                url: u("https://target/"),
                ..first
            }
        ]
    );
}

#[tokio::test]
async fn a_merge_keeps_a_whole_leading_note_a_lone_rewrite_would_keep() {
    // Nothing is stored at the target. The first mover's plan appends a link past the cut,
    // so a lone rewrite keeps the stored note whole, as must a merge beside a no-op mover.
    let pinboard = FakePinboard::trimming();
    let first = Bookmark {
        url: u("https://first/"),
        ..with_note_just_under_the_budget(&pinboard, &bookmark("https://target/"))
    };
    let mut second = bookmark("https://second/");
    second.note = String::new();
    let books = vec![first.clone(), second];
    let pass = FakePass(|bookmark: &Bookmark| {
        let note = if bookmark.url.as_str() == "https://first/" {
            format!(
                "{}\n\nHN Link: https://news.ycombinator.com/item?id=1",
                bookmark.note
            )
        } else {
            bookmark.note.clone()
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            note,
            ..unchanged_plan(bookmark)
        }))
    });

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.refused, 0);
    let account = crate::test_support::replay(&books, &pinboard.ops.borrow());
    assert_eq!(account.len(), 1, "{account:?}");
    assert_eq!(account[0].url.as_str(), "https://target/");
    assert_eq!(
        account[0].note, first.note,
        "the leading note is kept whole"
    );
}

#[tokio::test]
async fn a_merge_never_shortens_a_note_already_cut() {
    // A mover adding only a tag would cut the resident's already cut note shorter.
    let pinboard = FakePinboard::trimming();
    let resident = pinboard.fit(Bookmark {
        note: format!("{}\n\n{}", "A".repeat(2000), "B".repeat(10_000)),
        ..bookmark("https://target/")
    });
    assert!(
        resident.note.ends_with(TRUNCATION_MARKER),
        "{}",
        resident.note
    );
    let mut mover = bookmark("https://mover/");
    mover.note = String::new();
    mover.tags = tag_list(&["a", "b", "xyz"]);
    let all = vec![mover.clone(), resident];

    let outcome = run_over(&pinboard, &all, &[mover], WriteMode::Live, &onto_target()).await;
    assert!(
        pinboard.ops.borrow().is_empty(),
        "{:?}",
        pinboard.ops.borrow()
    );
    assert_eq!(outcome.refused, 1);
}

#[tokio::test]
async fn a_mover_adding_nothing_merges_whatever_the_order() {
    // One mover's extra tag would cut the resident's whole note; the other adds nothing and
    // is absorbed in either snapshot order.
    for reversed in [false, true] {
        let pinboard = FakePinboard::trimming();
        let resident = with_note_just_under_the_budget(&pinboard, &bookmark("https://target/"));
        let mut tagging = bookmark("https://tagging/");
        tagging.note = String::new();
        tagging.tags = tag_list(&["a", "b", "a-rather-long-extra-tag-from-the-mover"]);
        let mut duplicate = bookmark("https://duplicate/");
        duplicate.note = String::new();
        let mut slice = vec![tagging, duplicate];
        if reversed {
            slice.reverse();
        }
        let mut all = slice.clone();
        all.push(resident);

        let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &onto_target()).await;
        assert_eq!(outcome.refused, 1, "{reversed}");
        assert_eq!(
            *pinboard.deleted.borrow(),
            strings(&["https://duplicate/"]),
            "{reversed}"
        );
        assert!(pinboard.updated.borrow().is_empty(), "{reversed}");
    }
}

#[tokio::test]
async fn a_member_is_checked_beside_every_member_merged_before_it() {
    // `first` and `third` each fit beside the resident's note, but not both, and `second`
    // fits with neither. `third` is checked beside `first` too, so it is held back.
    let pinboard = FakePinboard::trimming();
    let budget = with_note_just_under_the_budget(&pinboard, &bookmark("https://target/"))
        .note
        .len();
    let mut resident = bookmark("https://target/");
    resident.note = "resident".into();
    let mover = |url: &str, fill: &str, share: usize| Bookmark {
        note: fill.repeat(budget * share / 10),
        ..bookmark(url)
    };
    let slice = vec![
        mover("https://first/", "a", 10),
        mover("https://second/", "b", 30),
        mover("https://third/", "c", 10),
    ];
    let mut all = slice.clone();
    all.push(resident);

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &onto_target()).await;
    assert_eq!((outcome.changed, outcome.refused), (1, 2));
    assert_eq!(*pinboard.deleted.borrow(), strings(&["https://first/"]));
}

/// Runs `pass` over `books` twice, the second time over what the first left, and returns
/// both outcomes and the final account.
async fn run_twice<C: CleanupPass>(
    books: &[Bookmark],
    pass: &C,
) -> (PassOutcome, PassOutcome, Vec<Bookmark>) {
    let first_pinboard = FakePinboard::trimming();
    let first = run(&first_pinboard, books, pass).await;
    let after = crate::test_support::replay(books, &first_pinboard.ops.borrow());
    let second_pinboard = FakePinboard::trimming();
    let second = run(&second_pinboard, &after, pass).await;
    assert!(
        second_pinboard.ops.borrow().is_empty(),
        "the second run settles: {:?}",
        second_pinboard.ops.borrow()
    );
    (first, second, after)
}

#[tokio::test]
async fn a_duplicate_whose_plan_no_write_can_hold_is_still_absorbed() {
    // Two cut copies, planned the whole note, longer than any write holds. Absorbing the
    // copy loses nothing it could keep.
    let full = note_pinboard_trims();
    let incumbent = FakePinboard::trimming().fit(Bookmark {
        note: full.clone(),
        ..bookmark("https://target/")
    });
    let mover = Bookmark {
        url: u("https://mover/"),
        ..incumbent.clone()
    };
    let pass = FakePass(move |bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            note: full.clone(),
            ..unchanged_plan(bookmark)
        }))
    });

    let (first, _, after) = run_twice(&[incumbent.clone(), mover], &pass).await;
    assert_eq!(first.refused, 0);
    assert_eq!(after, [incumbent]);
}

#[tokio::test]
async fn a_copy_with_no_note_planned_the_whole_one_is_absorbed() {
    // As `cleanup reddit` plans an empty-noted duplicate: the whole rebuilt note, which the
    // copy at the target holds as far as any write can.
    let full = note_pinboard_trims();
    let incumbent = FakePinboard::trimming().fit(Bookmark {
        note: full.clone(),
        ..bookmark("https://target/")
    });
    let mut mover = bookmark("https://mover/");
    mover.note = String::new();
    let pass = FakePass(move |bookmark: &Bookmark| {
        let note = if bookmark.note.is_empty() {
            full.clone()
        } else {
            bookmark.note.clone()
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            note,
            ..unchanged_plan(bookmark)
        }))
    });

    let (first, _, after) = run_twice(&[mover, incumbent.clone()], &pass).await;
    assert_eq!(first.refused, 0);
    assert_eq!(after, [incumbent]);
}

#[tokio::test]
async fn a_copy_cut_earlier_than_the_target_is_absorbed() {
    // Two cut copies of one note, the mover's cut a little earlier by its longer title.
    // Everything it keeps the target keeps too, the start of its last block included.
    let trimming = FakePinboard::trimming();
    let incumbent = trimming.fit(Bookmark {
        note: note_pinboard_trims(),
        ..bookmark("https://target/")
    });
    let mover = trimming.fit(Bookmark {
        title: "A somewhat longer title for the same page".into(),
        note: note_pinboard_trims(),
        ..bookmark("https://mover/")
    });
    let kept = |bookmark: &Bookmark| {
        bookmark
            .note
            .strip_suffix(TRUNCATION_MARKER)
            .unwrap()
            .to_owned()
    };
    assert!(kept(&incumbent).starts_with(&kept(&mover)));
    assert_ne!(kept(&incumbent), kept(&mover), "the two are cut apart");

    let (first, _, after) = run_twice(&[incumbent.clone(), mover], &onto_target()).await;
    assert_eq!(first.refused, 0);
    assert_eq!(after, [incumbent]);
}

#[tokio::test]
async fn a_member_keeps_what_a_lone_rewrite_of_it_would_keep() {
    // The mover's plan appends a link past the cut, so a lone rewrite keeps its stored note
    // whole. The incumbent lacks its last two blocks, which absorbing the mover would lose.
    let pinboard = FakePinboard::trimming();
    let mover = Bookmark {
        url: u("https://mover/"),
        ..with_note_just_under_the_budget(&pinboard, &bookmark("https://target/"))
    };
    let blocks: Vec<&str> = mover.note.split("\n\n").collect();
    let mut incumbent = bookmark("https://target/");
    incumbent.note = blocks[..blocks.len() - 2].join("\n\n");
    let books = vec![incumbent, mover];
    let pass = FakePass(|bookmark: &Bookmark| {
        let note = if bookmark.url.as_str() == "https://mover/" {
            format!(
                "{}\n\nHN Link: https://news.ycombinator.com/item?id=1",
                bookmark.note
            )
        } else {
            bookmark.note.clone()
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            note,
            ..unchanged_plan(bookmark)
        }))
    });

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.refused, 1);
    assert!(
        pinboard.deleted.borrow().is_empty(),
        "{:?}",
        pinboard.deleted.borrow()
    );
}

/// Runs `pass` over `books` and asserts that a note with the block `text` survives.
async fn assert_kept<C: CleanupPass>(books: &[Bookmark], pass: &C, text: &str) -> PassOutcome {
    let pinboard = FakePinboard::trimming();
    let outcome = run(&pinboard, books, pass).await;
    let account = crate::test_support::replay(books, &pinboard.ops.borrow());
    assert!(
        account
            .iter()
            .any(|bookmark| bookmark.note.split("\n\n").any(|block| block == text)),
        "{text:?} lost: {account:?}"
    );
    outcome
}

/// Plans every bookmark onto `https://target/`, appending `tail` to the note of the one at
/// `lead`.
fn onto_target_appending(
    lead: &'static str,
    tail: &'static str,
) -> FakePass<impl Fn(&Bookmark) -> Result<Plan, SourceError>> {
    FakePass(move |bookmark: &Bookmark| {
        let note = if bookmark.url.as_str() == lead {
            format!("{}\n\n{tail}", bookmark.note)
        } else {
            bookmark.note.clone()
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            note,
            ..unchanged_plan(bookmark)
        }))
    })
}

#[tokio::test]
async fn a_lead_plan_cannot_vouch_for_text_a_member_stores() {
    // The incumbent's plan appends the mover's link past its own cut, so the mover's copy
    // is the only one.
    let pinboard = FakePinboard::trimming();
    let incumbent = with_note_just_under_the_budget(&pinboard, &bookmark("https://target/"));
    let mut mover = bookmark("https://mover/");
    mover.note = "HN Link: https://news.ycombinator.com/item?id=1".into();
    let pass = onto_target_appending(
        "https://target/",
        "HN Link: https://news.ycombinator.com/item?id=1",
    );

    let outcome = assert_kept(
        &[incumbent, mover],
        &pass,
        "HN Link: https://news.ycombinator.com/item?id=1",
    )
    .await;
    assert_eq!(outcome.refused, 1);
}

#[tokio::test]
async fn a_base_plan_cannot_vouch_for_text_a_member_stores() {
    // Nothing is stored at the target, and the base's plan carries the other mover's text
    // past its cut, so absorbing the other mover would lose it.
    let mut other = bookmark("https://other/");
    other.note = "user text".into();
    let pass = FakePass(|bookmark: &Bookmark| {
        let note = if bookmark.url.as_str() == "https://base/" {
            format!("{}\n\nuser text", note_pinboard_trims())
        } else {
            bookmark.note.clone()
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            note,
            ..unchanged_plan(bookmark)
        }))
    });

    let outcome = assert_kept(&[bookmark("https://base/"), other], &pass, "user text").await;
    assert_eq!(outcome.refused, 1);
}

/// A note of `count` blocks that differ within their first three characters, so a cut
/// fragment of one that long is never the start of another.
fn distinct_note(count: u64) -> String {
    (1..=count)
        .map(|n| format!("{:016x} para", n.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ n))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// A write titles an untitled bookmark with its address, which must not turn into a title of
/// its own by moving again: a merge would keep it over a duplicate's real one.
#[tokio::test]
async fn an_address_as_title_follows_each_move_and_a_real_title_stays() {
    const FIRST: &str = "https://x/first";
    const SECOND: &str = "https://x/second";
    const THIRD: &str = "https://x/third";
    const DUPLICATE: &str = "https://x/duplicate";
    const ELSEWHERE: &str = "https://elsewhere/";
    for (title, second, third, merged) in [
        ("", SECOND, THIRD, "Real"),
        (FIRST, SECOND, THIRD, "Real"),
        ("Mine", "Mine", "Mine", "Mine"),
        (ELSEWHERE, ELSEWHERE, ELSEWHERE, ELSEWHERE),
    ] {
        let titled = |url: &str, title: &str| Bookmark {
            title: title.into(),
            ..bookmark(url)
        };
        let mut account = vec![titled(FIRST, title)];
        for (from, to, expected) in [
            (FIRST, SECOND, second),
            (SECOND, THIRD, third),
            (DUPLICATE, THIRD, merged),
        ] {
            if from == DUPLICATE {
                account.push(titled(DUPLICATE, "Real"));
            }
            let pass = FakePass(|bookmark: &Bookmark| {
                let is_moved = bookmark.url.as_str() == from;
                Ok(Plan::Bookmark(Bookmark {
                    url: if is_moved {
                        u(to)
                    } else {
                        bookmark.url.clone()
                    },
                    ..unchanged_plan(bookmark)
                }))
            });
            for expected_changes in [1, 0] {
                let pinboard = FakePinboard::default();
                let outcome = run(&pinboard, &account, &pass).await;
                assert_eq!(outcome.changed, expected_changes, "{title:?} to {to}");
                account = crate::test_support::replay(&account, &pinboard.ops.borrow());
            }
            let titles: Vec<&str> = account.iter().map(|b| b.title.as_str()).collect();
            assert_eq!(titles, [expected], "{title:?} to {to}");
        }
    }
}

/// Pinboard is sent the address as title of an untitled bookmark, so a later merge must not
/// take it for one a user gave.
#[tokio::test]
async fn a_merge_takes_a_real_title_over_a_blank_one_or_an_address() {
    const TARGET: &str = "https://x/target";
    const MOVER: &str = "https://x/mover";
    for (target_title, mover_title, merged) in [
        (TARGET, "Real", "Real"),
        ("", "Real", "Real"),
        (" ", "Real", "Real"),
        ("Real", MOVER, "Real"),
        ("", MOVER, TARGET),
        (TARGET, "", TARGET),
        (MOVER, "Real", MOVER),
    ] {
        for is_in_slice in [true, false] {
            let titled = |url: &str, title: &str| Bookmark {
                title: title.into(),
                note: format!("note of {url}"),
                ..bookmark(url)
            };
            let all = [titled(TARGET, target_title), titled(MOVER, mover_title)];
            let slice = if is_in_slice { &all[..] } else { &all[1..] };
            let pass = FakePass(|bookmark: &Bookmark| {
                Ok(Plan::Bookmark(Bookmark {
                    url: u(TARGET),
                    ..unchanged_plan(bookmark)
                }))
            });
            let pinboard = FakePinboard::default();

            let outcome = run_over(&pinboard, &all, slice, WriteMode::Live, &pass).await;
            assert_eq!(outcome.write_failed, 0);

            let updated = pinboard.updated.borrow();
            let titles: Vec<&str> = updated.iter().map(|b| b.description.as_str()).collect();
            assert_eq!(titles, [merged], "{target_title:?} and {mover_title:?}");
        }
    }
}

#[tokio::test]
async fn a_duplicate_with_a_shorter_title_is_still_absorbed() {
    // Identical cut copies, both planned the whole note. A lone rewrite under the mover's
    // shorter title keeps more of it than the target can, but that text is the lead plan's
    // too and the mover doesn't store it.
    let full = distinct_note(300);
    let incumbent = FakePinboard::trimming().fit(Bookmark {
        title: "A long title that takes room from the note at the target".into(),
        note: full.clone(),
        ..bookmark("https://target/")
    });
    for title_len in [1, 10, 30, 50] {
        let mover = Bookmark {
            url: u("https://mover/"),
            title: "T".repeat(title_len),
            ..incumbent.clone()
        };
        let full = full.clone();
        let pass = FakePass(move |bookmark: &Bookmark| {
            Ok(Plan::Bookmark(Bookmark {
                url: u("https://target/"),
                note: full.clone(),
                ..unchanged_plan(bookmark)
            }))
        });

        let (first, _, after) = run_twice(&[incumbent.clone(), mover], &pass).await;
        assert_eq!(first.refused, 0, "title of {title_len}");
        assert_eq!(
            after,
            std::slice::from_ref(&incumbent),
            "title of {title_len}"
        );
    }
}

/// Text long enough that a title can push a cut inside it.
const LONG_USER_TEXT: &str = "user annotation that is long enough for a cut to fall well \
                              inside it, which it does once the title takes nearly all of \
                              the room";

/// The shortest title of `T`s with which `template`, fitted at `at`, is cut inside
/// [`LONG_USER_TEXT`].
fn title_cutting_inside(pinboard: &FakePinboard, template: &Bookmark, at: &str) -> String {
    (1..20_000)
        .map(|len| "T".repeat(len))
        .find(|title| {
            let fitted = pinboard.fit(Bookmark {
                title: title.clone(),
                url: u(at),
                ..template.clone()
            });
            pinboard
                .kept_of_cut(&fitted.note)
                .is_some_and(|kept| kept.trim().len() > 5 && kept.len() < LONG_USER_TEXT.len() - 5)
        })
        .expect("a title that cuts inside the text")
}

#[tokio::test]
async fn a_lead_plan_cannot_vouch_for_a_fragment_a_member_stores_whole() {
    // The mover stores the text whole, but its long title makes a lone rewrite cut inside
    // it. The incumbent's plan carries it past its own cut, so only the mover has it.
    let pinboard = FakePinboard::trimming();
    let incumbent = with_note_just_under_the_budget(&pinboard, &bookmark("https://target/"));
    let mut mover = bookmark("https://mover/");
    mover.note = LONG_USER_TEXT.into();
    mover.title = title_cutting_inside(&pinboard, &mover, "https://target/");
    let pass = onto_target_appending("https://target/", LONG_USER_TEXT);

    let outcome = assert_kept(&[incumbent, mover], &pass, LONG_USER_TEXT).await;
    assert_eq!(outcome.refused, 1);
}

/// A mover storing a cut fragment of [`LONG_USER_TEXT`], its title `stored_extra` `T`s past
/// one that cuts inside the text, planned the text whole under a title `plan_extra` `T`s
/// past it, so its lone rewrite is cut inside the text too. The incumbent's plan carries
/// the text past its own cut, so only the mover stores what its fragment holds: it stays.
async fn assert_a_stored_cut_is_kept(stored_extra: usize, plan_extra: usize) {
    let pinboard = FakePinboard::trimming();
    let incumbent = with_note_just_under_the_budget(&pinboard, &bookmark("https://target/"));
    let mut template = bookmark("https://mover/");
    template.note = LONG_USER_TEXT.into();
    let base = title_cutting_inside(&pinboard, &template, "https://mover/");
    let mover = pinboard.fit(Bookmark {
        title: format!("{base}{}", "T".repeat(stored_extra)),
        ..template
    });
    let stored_cut = pinboard.kept_of_cut(&mover.note).unwrap().trim().to_owned();
    let plan_title = format!("{base}{}", "T".repeat(plan_extra));
    let pass = FakePass(move |bookmark: &Bookmark| {
        let (note, title) = if bookmark.url.as_str() == "https://target/" {
            (
                format!("{}\n\n{LONG_USER_TEXT}", bookmark.note),
                bookmark.title.clone(),
            )
        } else {
            (LONG_USER_TEXT.to_owned(), plan_title.clone())
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            note,
            title,
            ..unchanged_plan(bookmark)
        }))
    });
    let books = vec![incumbent, mover];

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.refused, 1);
    let account = crate::test_support::replay(&books, &pinboard.ops.borrow());
    assert!(
        account.iter().any(|bookmark| bookmark
            .note
            .split("\n\n")
            .any(|block| block.trim().starts_with(stored_cut.as_str()))),
        "{stored_cut:?} lost: {account:?}"
    );
}

#[tokio::test]
async fn a_lead_plan_cannot_vouch_for_a_fragment_a_member_stores_cut_shorter() {
    // The lone rewrite keeps more of the text than the mover stores.
    assert_a_stored_cut_is_kept(40, 0).await;
}

#[tokio::test]
async fn a_lead_plan_cannot_vouch_for_a_fragment_a_member_stores_cut_longer() {
    // The lone rewrite keeps less of the text than the mover stores.
    assert_a_stored_cut_is_kept(0, 40).await;
}

#[tokio::test]
async fn a_lead_plan_cannot_vouch_for_a_fragment_a_member_stores_cut() {
    // The mover stores a cut fragment its plan rebuilds whole under a short title. The
    // incumbent's plan carries the text past its own cut, so the fragment is the only copy.
    let pinboard = FakePinboard::trimming();
    let incumbent = with_note_just_under_the_budget(&pinboard, &bookmark("https://target/"));
    let mut template = bookmark("https://mover/");
    template.note = LONG_USER_TEXT.into();
    let mover = pinboard.fit(Bookmark {
        title: title_cutting_inside(&pinboard, &template, "https://mover/"),
        ..template
    });
    let fragment = pinboard.kept_of_cut(&mover.note).unwrap().to_owned();
    let pass = FakePass(|bookmark: &Bookmark| {
        let (note, title) = if bookmark.url.as_str() == "https://target/" {
            (
                format!("{}\n\n{LONG_USER_TEXT}", bookmark.note),
                bookmark.title.clone(),
            )
        } else {
            (LONG_USER_TEXT.to_owned(), "T".to_owned())
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            note,
            title,
            ..unchanged_plan(bookmark)
        }))
    });
    let books = vec![incumbent, mover];

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.refused, 1);
    let account = crate::test_support::replay(&books, &pinboard.ops.borrow());
    assert!(
        account
            .iter()
            .any(|bookmark| bookmark.note.contains(&fragment)),
        "{account:?}"
    );
}

#[tokio::test]
async fn a_member_adding_only_tags_never_cuts_one_merged_before_it() {
    // `first` fits beside the resident; `second` brings only a tag long enough to push the
    // cut into `first`'s note.
    let pinboard = FakePinboard::trimming();
    let full = with_note_just_under_the_budget(&pinboard, &bookmark("https://target/")).note;
    let blocks: Vec<&str> = full.split("\n\n").collect();
    let mut resident = bookmark("https://target/");
    resident.note = "resident".into();
    let mut first = bookmark("https://first/");
    first.note = blocks[..blocks.len() - 3].join("\n\n");
    let mut second = bookmark("https://second/");
    second.note = String::new();
    second.tags = tag_list(&[
        "a",
        "b",
        "a-long-tag-that-takes-room-from-the-note-0123456789",
    ]);
    let slice = vec![first.clone(), second];
    let mut all = slice.clone();
    all.push(resident);

    let outcome = run_over(&pinboard, &all, &slice, WriteMode::Live, &onto_target()).await;
    assert_eq!((outcome.changed, outcome.refused), (1, 1));
    let account = crate::test_support::replay(&all, &pinboard.ops.borrow());
    let target = account
        .iter()
        .find(|bookmark| bookmark.url.as_str() == "https://target/")
        .unwrap();
    assert!(target.note.ends_with(&first.note), "{}", target.note);
}

#[tokio::test]
async fn an_absorb_warns_of_no_cut() {
    // An absorb writes nothing, so the resident's note is not trimmed.
    let pinboard = FakePinboard::trimming();
    let (resident, mover) = long_resident_and_absorbable_mover();
    let all = vec![mover.clone(), resident];

    let (outcome, logs) = crate::test_support::capturing_logs(run_over(
        &pinboard,
        &all,
        &[mover],
        WriteMode::Live,
        &onto_target(),
    ))
    .await;
    assert_eq!(outcome.changed, 1);
    assert!(
        !crate::test_support::warnings(&logs)
            .iter()
            .any(|line| line.contains("note trimmed")),
        "{logs:#?}"
    );
}

#[tokio::test]
async fn a_dry_run_previews_a_kept_mover_as_refused() {
    let pinboard = FakePinboard::trimming();
    let (resident, mover) = long_resident_and_short_mover();
    let all = vec![mover.clone(), resident];

    let outcome = run_over(&pinboard, &all, &[mover], WriteMode::DryRun, &onto_target()).await;
    assert_eq!(
        outcome.preview,
        [
            "[dry-run] https://mover/",
            "          (refused: would merge into https://target/, with no room for \
             its note in Pinboard's request URL)"
        ]
    );
}

/// `template` with the longest note of short blocks that `pinboard` still keeps whole: just
/// under the limit, so a few appended bytes push it over.
fn with_note_just_under_the_budget(pinboard: &FakePinboard, template: &Bookmark) -> Bookmark {
    let with_blocks = |count: usize| Bookmark {
        note: (0..count)
            .map(|n| format!("block {n:03}"))
            .collect::<Vec<_>>()
            .join("\n\n"),
        ..template.clone()
    };
    let count = (1..BLOCKS_PAST_THE_LIMIT)
        .take_while(|count| {
            let candidate = with_blocks(*count);
            pinboard.fit(candidate.clone()) == candidate
        })
        .last()
        .expect("one block fits the budget");
    with_blocks(count)
}

/// A plan appending an `HN Link:` line to the note, with `tags`.
fn appending_a_link(
    tags: &'static [&'static str],
) -> FakePass<impl Fn(&Bookmark) -> Result<Plan, SourceError>> {
    FakePass(move |bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            note: format!(
                "{}\n\nHN Link: https://news.ycombinator.com/item?id=1",
                bookmark.note
            ),
            tags: tag_list(tags),
            ..unchanged_plan(bookmark)
        }))
    })
}

#[tokio::test]
async fn an_append_to_a_note_just_under_the_budget_is_not_written() {
    // With the line appended the fit cuts the stored note short, so the write would only
    // lose its tail.
    let pinboard = FakePinboard::trimming();
    let stored = with_note_just_under_the_budget(&pinboard, &bookmark("https://near/"));
    let books = vec![stored];

    let outcome = run(&pinboard, &books, &appending_a_link(&["a", "b"])).await;
    assert_eq!(outcome.changed, 0);
    assert!(
        pinboard.updated.borrow().is_empty(),
        "{:?}",
        pinboard.updated.borrow()
    );
}

/// A bookmark tagged `find-hn` whose note `"hi"` fits whole beside a title so long that a
/// longer note can't keep even the cut marker, so the store drops it.
fn with_hi_where_no_marker_fits(pinboard: &FakePinboard) -> Bookmark {
    let with_title = |len: usize, note: &str| Bookmark {
        title: "t".repeat(len),
        note: note.to_owned(),
        tags: tag_list(&["find-hn"]),
        ..bookmark("https://near/")
    };
    let len = (8000..8300)
        .find(|&len| {
            pinboard
                .fit(with_title(len, &"x".repeat(40)))
                .note
                .is_empty()
                && pinboard.fit(with_title(len, "hi")).note == "hi"
        })
        .expect("a title that leaves room for \"hi\" but not the marker");
    with_title(len, "hi")
}

#[tokio::test]
async fn an_append_the_store_would_drop_leaves_the_stored_note() {
    // The appended note fits to nothing, which carries no cut marker but is a cut all the
    // same: writing it would only erase the stored note.
    let pinboard = FakePinboard::trimming();
    let stored = with_hi_where_no_marker_fits(&pinboard);

    let outcome = run(
        &pinboard,
        std::slice::from_ref(&stored),
        &appending_a_link(&["find-hn"]),
    )
    .await;
    assert_eq!(outcome.changed, 0);
    assert!(
        pinboard.updated.borrow().is_empty(),
        "{:?}",
        pinboard.updated.borrow()
    );

    let outcome = run(&pinboard, &[stored], &appending_a_link(&["hn-seen"])).await;
    assert_eq!(outcome.changed, 1);
    let updated = pinboard.updated.borrow();
    assert_eq!(updated[0].extended, "hi", "the stored note is kept whole");
    assert_eq!(updated[0].tags, ["hn-seen"]);
}

#[tokio::test]
async fn an_append_beside_a_tag_change_keeps_the_whole_stored_note() {
    // As the discussion-link pass plans: the link is past the cut, so only the tags change.
    let pinboard = FakePinboard::trimming();
    let stored = with_note_just_under_the_budget(
        &pinboard,
        &Bookmark {
            tags: tag_list(&["find-hn"]),
            ..bookmark("https://near/")
        },
    );
    let books = vec![stored.clone()];

    let outcome = run(&pinboard, &books, &appending_a_link(&["hn-seen"])).await;
    assert_eq!(outcome.changed, 1);
    let updated = pinboard.updated.borrow();
    assert_eq!(
        updated[0].extended, stored.note,
        "the stored note is kept whole"
    );
    assert_eq!(updated[0].tags, ["hn-seen"]);
}

#[tokio::test]
async fn an_append_beside_a_longer_tag_leaves_the_bookmark_alone() {
    // The longer tag leaves the stored note no room to stay whole.
    let pinboard = FakePinboard::trimming();
    let stored = with_note_just_under_the_budget(
        &pinboard,
        &Bookmark {
            tags: tag_list(&["find-hn"]),
            ..bookmark("https://near/")
        },
    );
    let retagged = Bookmark {
        tags: tag_list(&["hackernews-discussed"]),
        ..stored.clone()
    };
    assert_ne!(
        pinboard.fit(retagged.clone()),
        retagged,
        "the new tag must overflow"
    );
    assert_left_whole(&stored, &appending_a_link(&["hackernews-discussed"])).await;
}

#[tokio::test]
async fn a_merge_appending_past_a_note_just_under_the_budget_keeps_the_mover() {
    // The mover's link would be cut off past the resident's note, so absorbing the mover
    // would lose it.
    let pinboard = FakePinboard::trimming();
    let resident = with_note_just_under_the_budget(&pinboard, &bookmark("https://target/"));
    let mut mover = bookmark("https://mover/");
    mover.note = "HN Link: https://news.ycombinator.com/item?id=1".into();
    let all = vec![mover.clone(), resident];

    let outcome = run_over(&pinboard, &all, &[mover], WriteMode::Live, &onto_target()).await;
    assert!(
        pinboard.ops.borrow().is_empty(),
        "{:?}",
        pinboard.ops.borrow()
    );
    assert_eq!(outcome.changed, 0);
    assert_eq!(outcome.refused, 1);
}

#[tokio::test]
async fn a_whole_note_ending_like_a_cut_is_still_written() {
    // The planned note fits whole; ending in the marker text says nothing about a cut.
    let pinboard = FakePinboard::trimming();
    let kept = format!("abc{TRUNCATION_MARKER}");
    let mut stored = bookmark("https://short/");
    stored.note = format!("{kept}\n\nHN Link: https://news.ycombinator.com/item?id=1");
    let books = vec![stored];
    let planned_note = kept.clone();
    let pass = FakePass(move |bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            note: planned_note.clone(),
            ..unchanged_plan(bookmark)
        }))
    });

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!(outcome.changed, 1);
    assert_eq!(pinboard.updated.borrow()[0].extended, kept);
}

#[tokio::test]
async fn a_dry_run_previews_an_absorb_without_fields() {
    let pinboard = FakePinboard::trimming();
    let (resident, mover) = long_resident_and_absorbable_mover();
    let all = vec![mover.clone(), resident];

    let outcome = run_over(&pinboard, &all, &[mover], WriteMode::DryRun, &onto_target()).await;
    assert_eq!(
        outcome.preview,
        [
            "[dry-run] https://target/",
            "          absorb https://mover/"
        ]
    );
}

#[tokio::test]
async fn a_repeated_tag_is_stored_once() {
    let books = vec![bookmark("https://tagged/")];
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            tags: tag_list(&["a", "b", "a", "c"]),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    assert_eq!(run(&pinboard, &books, &pass).await.changed, 1);
    assert_eq!(pinboard.updated.borrow()[0].tags, ["a", "b", "c"]);
}

#[test]
fn a_two_pass_verdict_reports_both_failures_first_pass_first() {
    let failed = |message: &str| Err(SourceError::Other(anyhow!("{message}")));
    let error = two_pass_verdict(
        ("repos", failed("repo trouble")),
        ("gists", failed("gist trouble")),
    )
    .unwrap_err();
    assert!(matches!(error, SourceError::Other(_)), "{error:?}");
    assert_eq!(
        format!("{error:#}"),
        "repo trouble; and for gists: gist trouble"
    );

    assert!(two_pass_verdict(("repos", Ok(())), ("gists", Ok(()))).is_ok());
    for (first, second) in [(failed("only"), Ok(())), (Ok(()), failed("only"))] {
        let error = two_pass_verdict(("repos", first), ("gists", second)).unwrap_err();
        assert_eq!(format!("{error:#}"), "only");
    }
}

/// A halt from either pass leads, so that its variant survives and a dead credential still
/// fires the hook; with two halts, a dead credential outranks the other.
#[test]
fn a_two_pass_verdict_keeps_and_leads_with_a_halt() {
    let other = || Err(SourceError::Other(anyhow!("other trouble")));
    let reauth = || Err(SourceError::Halted(Halt::Reauth("token expired".into())));
    let limited = || Err(SourceError::Halted(Halt::RateLimited("spent".into())));

    for (first, second, rest) in [
        (other(), reauth(), "repos: other trouble"),
        (reauth(), other(), "gists: other trouble"),
        (limited(), reauth(), "repos: rate limited: spent"),
        (reauth(), limited(), "gists: rate limited: spent"),
    ] {
        let error = two_pass_verdict(("repos", first), ("gists", second)).unwrap_err();
        let SourceError::Halted(Halt::Reauth(message)) = &error else {
            panic!("expected reauth, got {error:?}");
        };
        assert_eq!(message, &format!("token expired; and for {rest}"));
    }

    let error = two_pass_verdict(("repos", other()), ("gists", limited())).unwrap_err();
    let SourceError::Halted(Halt::RateLimited(message)) = &error else {
        panic!("expected a rate limit, got {error:?}");
    };
    assert_eq!(message, "spent; and for repos: other trouble");
}

/// A member held back from a group refused whole counts once, as one abandoned write.
#[tokio::test]
async fn a_member_held_back_from_a_refused_group_is_not_counted_twice() {
    // `unread` fails its lookup, so the group moving `m` onto it is refused, which keeps
    // `m` at the target and refuses the group there too, which had held `second` back.
    let pinboard = FakePinboard::trimming();
    let unread = bookmark("https://y/");
    let m = bookmark("https://target/");
    let first = bookmark("https://first/");
    let second = Bookmark {
        url: u("https://second/"),
        ..with_note_just_under_the_budget(&pinboard, &bookmark("https://target/"))
    };
    let books = vec![unread, m, first, second];
    let pass = FakePass(|bookmark: &Bookmark| {
        let url = match bookmark.url.as_str() {
            "https://y/" => return Err(item_error()),
            "https://target/" => "https://y/",
            _ => "https://target/",
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(url),
            ..unchanged_plan(bookmark)
        }))
    });

    let (outcome, logs) = crate::test_support::capturing_logs(run(&pinboard, &books, &pass)).await;
    assert!(
        pinboard.ops.borrow().is_empty(),
        "{:?}",
        pinboard.ops.borrow()
    );
    assert_eq!(
        outcome.refused, 2,
        "the group at y and the group at the target"
    );
    assert!(
        crate::test_support::warnings(&logs)
            .iter()
            .any(|line| line.contains("not merging https://second/ into https://target/")),
        "the held member's own warning stays: {logs:#?}"
    );
}

/// A cut fragment is credited only to the block it was cut from: an `HN Link:` cut short
/// is not kept by a different link that starts the same way.
#[test]
fn a_fragment_is_not_kept_by_another_block_that_starts_alike() {
    let store = FakePinboard::trimming();
    let other_link = "a\n\nHN Link: https://news.ycombinator.com/item?id=2";
    let own_link = "a\n\nHN Link: https://news.ycombinator.com/item?id=1";
    let alone = format!("a\n\nHN Link: https://news.ycombinat{TRUNCATION_MARKER}");
    assert!(!holds_what_it_keeps(
        &store,
        &HeldNote {
            kept: other_link,
            stored: other_link,
            uncut: "",
            carried: other_link
        },
        &MemberNote {
            stored: own_link,
            planned: own_link,
            kept: &alone
        }
    ));
}

/// The target is cut inside its own `id=2` link, a little past where the mover's `id=1`
/// link is cut: the target's cut starts the same way, but comes from another block.
#[test]
fn a_fragment_is_not_kept_by_a_target_cut_inside_another_block() {
    let store = FakePinboard::trimming();
    let id1 = "HN Link: https://news.ycombinator.com/item?id=1";
    let id2 = "HN Link: https://news.ycombinator.com/item?id=2";
    let merged = format!("user text\n\n{id2}\n\nlead extra text");
    let held = format!("user text\n\n{}{TRUNCATION_MARKER}", &id2[..43]);
    let mover = format!("user text\n\n{id1}");
    let alone = format!("user text\n\n{}{TRUNCATION_MARKER}", &id1[..30]);
    assert!(!holds_what_it_keeps(
        &store,
        &HeldNote {
            kept: &held,
            stored: "user text",
            uncut: &merged,
            carried: &merged
        },
        &MemberNote {
            stored: &mover,
            planned: &mover,
            kept: &alone
        }
    ));
}

/// The mover stores a block whole that its plan extends in place. Its lone rewrite is cut
/// inside that block, and the target earlier: the stored text between the two cuts is the
/// mover's own, though the lead's plan carries the extended block too.
#[test]
fn a_block_the_plan_extends_is_still_the_members_own() {
    let store = FakePinboard::trimming();
    let stored = format!("user text\n\n{LONG_USER_TEXT}");
    let planned = format!("user text\n\n{LONG_USER_TEXT} and more besides");
    let held = format!("user text\n\n{}{TRUNCATION_MARKER}", &LONG_USER_TEXT[..30]);
    let alone = format!("user text\n\n{}{TRUNCATION_MARKER}", &LONG_USER_TEXT[..60]);
    assert!(!holds_what_it_keeps(
        &store,
        &HeldNote {
            kept: &held,
            stored: "user text",
            uncut: &planned,
            carried: &planned
        },
        &MemberNote {
            stored: &stored,
            planned: &planned,
            kept: &alone
        }
    ));
}

/// A target cut whose own block isn't known is credited only at the member's block's place:
/// the same start one block further on is another block.
#[test]
fn a_target_cut_of_an_unknown_block_counts_only_in_its_place() {
    let store = FakePinboard::trimming();
    let held = format!("abc\n\nxyzw f{TRUNCATION_MARKER}");
    let alone = format!("xyzw{TRUNCATION_MARKER}");
    assert!(!holds_what_it_keeps(
        &store,
        &HeldNote {
            kept: &held,
            stored: &held,
            uncut: "",
            carried: ""
        },
        &MemberNote {
            stored: "",
            planned: "xyzw full block",
            kept: &alone
        }
    ));
}

/// A target cut of an unknown block is not the member's block in its place when the blocks
/// before it differ: here the target holds `a` once and an `x` where the member has its
/// second `a`, so its cut, really of an `id=25` link, is not the member's `id=27` one.
#[test]
fn a_target_cut_of_an_unknown_block_is_not_kept_after_other_blocks() {
    let store = FakePinboard::trimming();
    let held =
        format!("a\n\nx\n\nHN Link: https://news.ycombinator.com/item?id=2{TRUNCATION_MARKER}");
    let planned = "a\n\na\n\nHN Link: https://news.ycombinator.com/item?id=27\n\ntail";
    let alone =
        format!("a\n\na\n\nHN Link: https://news.ycombinator.com/item?id=2{TRUNCATION_MARKER}");
    assert!(!holds_what_it_keeps(
        &store,
        &HeldNote {
            kept: &held,
            stored: &held,
            uncut: "",
            carried: ""
        },
        &MemberNote {
            stored: planned,
            planned,
            kept: &alone
        }
    ));
}

/// A target cut of an unknown block is the member's block in its place after the same
/// blocks in any order, but each as many times as the member has it, and only when that
/// block starts with the cut.
#[test]
fn a_target_cut_of_an_unknown_block_is_kept_after_the_same_blocks_in_any_order() {
    let store = FakePinboard::trimming();
    let holds = |held_before: &str, before: &str| {
        let held = format!("{held_before}\n\nHN Link: https://news.ycomb{TRUNCATION_MARKER}");
        let planned = format!("{before}\n\nHN Link: https://news.ycombinator.com/item?id=27");
        let alone = format!("{before}\n\nHN Link: https://news.y{TRUNCATION_MARKER}");
        holds_what_it_keeps(
            &store,
            &HeldNote {
                kept: &held,
                stored: &held,
                uncut: "",
                carried: "",
            },
            &MemberNote {
                stored: &planned,
                planned: &planned,
                kept: &alone,
            },
        )
    };
    assert!(holds("b\n\na", "a\n\nb"));
    assert!(
        !holds("a\n\nb\n\nb", "a\n\na\n\nb"),
        "a block held once does not stand for two"
    );
    assert!(
        holds("a", "a\n\n"),
        "a blank block, which no merge appends, takes no place"
    );
    assert!(holds("a\n\n", "a"), "nor does one the target holds");
    assert!(holds("a ", "a"), "blocks compare trimmed");
    let held = format!("a\n\nHN Link: https://news.ycomb{TRUNCATION_MARKER}");
    let planned = "a\n\nHN Link: https://news.yahoo.com/x";
    let alone = format!("a\n\nHN Link: https://news.y{TRUNCATION_MARKER}");
    assert!(
        !holds_what_it_keeps(
            &store,
            &HeldNote {
                kept: &held,
                stored: &held,
                uncut: "",
                carried: ""
            },
            &MemberNote {
                stored: planned,
                planned,
                kept: &alone
            }
        ),
        "the member's block does not start with the target's cut"
    );
}

/// The lead's plan carrying the block a stored cut was cut from doesn't excuse losing it.
#[test]
fn a_stored_cut_is_the_members_own_wherever_its_plan_puts_the_block() {
    let store = FakePinboard::trimming();
    let stored = format!("s\n\nabc{TRUNCATION_MARKER}");
    let planned = "new\n\ns\n\nabcdef full";
    assert!(!holds_what_it_keeps(
        &store,
        &HeldNote {
            kept: "new\n\ns",
            stored: "new\n\ns",
            uncut: "",
            carried: planned
        },
        &MemberNote {
            stored: &stored,
            planned,
            kept: planned
        }
    ));
}

/// A fragment cut from a note already cut there is known only by its start, so it is
/// credited to the target's block after the same blocks, here cut later inside it.
#[test]
fn a_fragment_known_only_by_its_start_is_kept_by_the_block_in_its_place() {
    let store = FakePinboard::trimming();
    let held = format!("x\n\nabcdefgh{TRUNCATION_MARKER}");
    let mover = format!("x\n\nabcd{TRUNCATION_MARKER}");
    assert!(holds_what_it_keeps(
        &store,
        &HeldNote {
            kept: &held,
            stored: &held,
            uncut: "",
            carried: &held
        },
        &MemberNote {
            stored: &mover,
            planned: &mover,
            kept: &mover
        }
    ));
    let elsewhere = format!("abcdefgh\n\nx\n\nzz{TRUNCATION_MARKER}");
    assert!(
        !holds_what_it_keeps(
            &store,
            &HeldNote {
                kept: &elsewhere,
                stored: &elsewhere,
                uncut: "",
                carried: &elsewhere
            },
            &MemberNote {
                stored: &mover,
                planned: &mover,
                kept: &mover
            }
        ),
        "the same start in another place is not its block"
    );
}

/// After a block that is not the member's, the target's blocks are shifted, so the one in
/// the fragment's place is another block that starts alike.
#[test]
fn a_fragment_known_only_by_its_start_is_not_kept_after_a_shifted_block() {
    let store = FakePinboard::trimming();
    let held = "extra\n\nHN Link: https://news.ycombinator.com/item?id=38\n\nown";
    let mover = format!("own\n\nHN Link: https://news.ycomb{TRUNCATION_MARKER}");
    assert!(!holds_what_it_keeps(
        &store,
        &HeldNote {
            kept: held,
            stored: held,
            uncut: "",
            carried: held
        },
        &MemberNote {
            stored: &mover,
            planned: &mover,
            kept: &mover
        }
    ));
}

/// The blocks before a fragment known only by its start count in any order, as a merge
/// appending what its lead lacks leaves them, but each as many times as the member has it.
#[test]
fn a_fragment_known_only_by_its_start_is_kept_after_the_same_blocks_in_any_order() {
    let store = FakePinboard::trimming();
    let holds = |held: &str, before: &str| {
        let mover = format!("{before}\n\nHN Link: https://news.ycomb{TRUNCATION_MARKER}");
        holds_what_it_keeps(
            &store,
            &HeldNote {
                kept: held,
                stored: held,
                uncut: "",
                carried: held,
            },
            &MemberNote {
                stored: &mover,
                planned: &mover,
                kept: &mover,
            },
        )
    };
    let link = "HN Link: https://news.ycombinator.com/item?id=38";
    assert!(holds(&format!("b\n\na\n\n{link}"), "a\n\nb"));
    assert!(
        !holds(&format!("a\n\nb\n\nb\n\n{link}"), "a\n\na\n\nb"),
        "a block held once does not stand for two"
    );
    assert!(
        !holds(&format!("a\n\nx\n\n{link}\n\nb"), "a\n\nb"),
        "a block missing before the cut's place"
    );
    assert!(
        !holds(&format!("x\n\n{link}\n\na"), "a"),
        "an extra block before the cut's place"
    );
    assert!(
        !holds(&format!("a\n\na\n\n{link}\n\nb"), "a\n\nb"),
        "a block duplicated before the cut's place"
    );
    assert!(
        holds(&format!("a\n\n{link}"), "a\n\n"),
        "a blank block, which no merge appends, takes no place"
    );
    assert!(
        holds(&format!("a\n\n\n\n{link}"), "a"),
        "nor does one the target keeps from its lead's note"
    );
}

/// Merges onto `https://target/` the record at `lead_url` and a mover stored cut inside an
/// `id=27` link behind `shift` whole blocks. The lead holds those blocks after `shift`
/// others, so its block in the cut's place is an `id=38` link and the mover is held back.
async fn assert_a_fragment_is_not_credited_after_a_shift(lead_url: &'static str, shift: usize) {
    const ID27: &str = "HN Link: https://news.ycombinator.com/item?id=27";
    const ID38: &str = "HN Link: https://news.ycombinator.com/item?id=38";
    let own: Vec<String> = std::iter::once("y".repeat(6000))
        .chain((1..shift).map(|n| format!("own {n}")))
        .collect();
    let lead_note = (0..shift)
        .map(|n| format!("extra {n}"))
        .chain([ID38.to_owned()])
        .chain(own.iter().cloned())
        .chain(["z".repeat(4000)])
        .collect::<Vec<_>>()
        .join("\n\n");
    let mover_note = own
        .iter()
        .cloned()
        .chain([ID27.to_owned(), "tail".to_owned()])
        .collect::<Vec<_>>()
        .join("\n\n");
    let pinboard = FakePinboard::trimming();
    let lead = pinboard.fit(Bookmark {
        note: lead_note.clone(),
        ..bookmark(lead_url)
    });
    let mover = (1..4000)
        .map(|title_len| {
            pinboard.fit(Bookmark {
                title: "T".repeat(title_len),
                note: mover_note.clone(),
                ..bookmark("https://mover/")
            })
        })
        .find(|fitted| {
            pinboard
                .kept_of_cut(&fitted.note)
                .and_then(|kept| kept.rsplit("\n\n").next())
                .is_some_and(|cut| cut.starts_with("HN Link: https://") && !cut.contains("id="))
        })
        .expect("a title that cuts inside the link, before its id");
    let pass = FakeSourcePass(FakePass(move |bookmark: &Bookmark| {
        let note = if bookmark.url.as_str() == lead_url {
            lead_note.clone()
        } else {
            mover_note.clone()
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            note,
            ..unchanged_plan(bookmark)
        }))
    }));

    let pinboard = FakePinboard::trimming();
    let books = [lead, mover.clone()];
    let outcome = run(&pinboard, &books, &pass).await;
    let account = crate::test_support::replay(&books, &pinboard.ops.borrow());
    assert_eq!(outcome.refused, 1);
    assert!(
        account.contains(&mover),
        "the mover was absorbed: {account:?}"
    );
}

#[tokio::test]
async fn a_fragment_is_not_credited_to_an_incumbents_block_shifted_by_one() {
    assert_a_fragment_is_not_credited_after_a_shift("https://target/", 1).await;
}

#[tokio::test]
async fn a_fragment_is_not_credited_to_a_bases_block_shifted_by_two() {
    assert_a_fragment_is_not_credited_after_a_shift("https://base/", 2).await;
}

/// A resident stored cut inside an `id=25` link after `a` and `x`, and a mover with an
/// `id=27` link after `a` twice. The mover's lone rewrite is cut at the same `id=2`, but
/// the blocks before it differ, so the mover is held back.
#[tokio::test]
async fn a_residents_cut_is_not_credited_with_a_movers_link_after_other_blocks() {
    const ID25: &str = "HN Link: https://news.ycombinator.com/item?id=25";
    const ID27: &str = "HN Link: https://news.ycombinator.com/item?id=27";
    let a = "a".repeat(3000);
    let resident_note = [a.clone(), "x".repeat(3000), ID25.into(), "z".repeat(3000)].join("\n\n");
    let mover_note = [a.clone(), a, ID27.into(), "w".repeat(3000)].join("\n\n");
    let pinboard = FakePinboard::trimming();
    let resident = (1..4000)
        .map(|title_len| {
            pinboard.fit(Bookmark {
                title: "T".repeat(title_len),
                note: resident_note.clone(),
                ..bookmark("https://target/")
            })
        })
        .find(|fitted| {
            pinboard.kept_of_cut(&fitted.note).is_some_and(|kept| {
                kept.ends_with("\n\nHN Link: https://news.ycombinator.com/item?id=2")
            })
        })
        .expect("a title that cuts the link at its id's first digit");
    let mover = Bookmark {
        title: resident.title.clone(),
        note: mover_note,
        ..bookmark("https://mover/")
    };
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            ..unchanged_plan(bookmark)
        }))
    });

    let pinboard = FakePinboard::trimming();
    let all = [resident, mover.clone()];
    let outcome = run_over(
        &pinboard,
        &all,
        std::slice::from_ref(&mover),
        WriteMode::Live,
        &pass,
    )
    .await;
    let account = crate::test_support::replay(&all, &pinboard.ops.borrow());
    assert_eq!(outcome.refused, 1);
    assert!(
        account.contains(&mover),
        "the mover was absorbed: {account:?}"
    );
}

/// A duplicate with an annotation first, stored cut far down, merging into a whole resident
/// with fewer blocks: the merge appends the annotation, then the later blocks, so the cut
/// lands in its place after the same blocks reordered.
#[tokio::test]
async fn a_duplicate_whose_blocks_a_merge_reorders_is_still_absorbed() {
    let filler = |n: u64| {
        format!(
            "{:016x} para",
            (n + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ n
        )
    };
    let pinboard = FakePinboard::trimming();
    let resident = pinboard.fit(Bookmark {
        note: (0..200).map(filler).collect::<Vec<_>>().join("\n\n"),
        ..bookmark("https://target/")
    });
    assert!(pinboard.kept_of_cut(&resident.note).is_none());
    let mover = pinboard.fit(Bookmark {
        title: "T".repeat(45),
        note: std::iter::once("user annotation".to_owned())
            .chain((0..500).map(filler))
            .collect::<Vec<_>>()
            .join("\n\n"),
        ..bookmark("https://mover/")
    });
    assert!(pinboard.kept_of_cut(&mover.note).is_some());
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            ..unchanged_plan(bookmark)
        }))
    });
    let all = [resident, mover.clone()];
    let slice = std::slice::from_ref(&mover);

    let first = FakePinboard::trimming();
    let outcome = run_over(&first, &all, slice, WriteMode::Live, &pass).await;
    let account = crate::test_support::replay(&all, &first.ops.borrow());
    assert_eq!(outcome.refused, 0);
    assert_eq!(*first.deleted.borrow(), strings(&["https://mover/"]));
    let second = FakePinboard::trimming();
    let again = run(&second, &account, &pass).await;
    assert_eq!(again.refused, 0);
    assert!(second.ops.borrow().is_empty(), "{:?}", second.ops.borrow());
}

/// A stored cut is credited only to the block it was cut from: a one-character cut is not
/// kept by an unrelated block that starts with the same character.
#[test]
fn a_stored_cut_is_not_kept_by_another_block_that_starts_alike() {
    let store = FakePinboard::trimming();
    let held = "x\n\n4zzz another block";
    let carried = "x\n\n4abc the stored block";
    let stored = format!("x\n\n4{TRUNCATION_MARKER}");
    assert!(!holds_what_it_keeps(
        &store,
        &HeldNote {
            kept: held,
            stored: held,
            uncut: "",
            carried
        },
        &MemberNote {
            stored: &stored,
            planned: carried,
            kept: carried
        }
    ));
}

/// The base stores an `id=2` link and plans only the text before it; the mover stores an
/// `id=1` link the merge carries. A long planned title cuts the merge where both links
/// start alike, so the target keeps the base's stored note, cut inside its `id=2` link, and
/// the mover stays.
#[tokio::test]
async fn a_target_cut_from_the_stored_note_is_not_credited_to_the_merged_block() {
    const ID1: &str = "HN Link: https://news.ycombinator.com/item?id=1";
    const ID2: &str = "HN Link: https://news.ycombinator.com/item?id=2";
    let pinboard = FakePinboard::trimming();
    let mut base = bookmark("https://base/");
    base.note = format!("x\n\n{ID2}");
    let mut mover = bookmark("https://mover/");
    mover.note = format!("x\n\n{ID1}");
    let title = (1..20_000)
        .map(|len| "T".repeat(len))
        .find(|title| {
            let fitted = pinboard.fit(Bookmark {
                title: title.clone(),
                url: u("https://target/"),
                ..mover.clone()
            });
            pinboard.kept_of_cut(&fitted.note).is_some_and(|kept| {
                kept.len() > "x\n\nHN Link: h".len() && kept.len() < "x\n\n".len() + ID1.len() - 3
            })
        })
        .expect("a title that cuts inside the link");
    let pass = FakePass(move |bookmark: &Bookmark| {
        let note = if bookmark.url.as_str() == "https://base/" {
            "x".to_owned()
        } else {
            bookmark.note.clone()
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            title: title.clone(),
            note,
            ..unchanged_plan(bookmark)
        }))
    });

    let outcome = assert_kept(&[base, mover], &pass, ID1).await;
    assert_eq!(outcome.refused, 1);
}

/// The mirror of the target's case: the mover's plan swaps its `id=1` link for the base's
/// `id=2`, and under its long title `fit_plan` keeps its stored note, cut inside `id=1`.
/// That cut is the stored block's, not the plan's block that starts the same way.
#[tokio::test]
async fn a_lone_rewrite_cut_from_the_stored_note_is_not_credited_to_the_plans_block() {
    const ID1: &str = "HN Link: https://news.ycombinator.com/item?id=1";
    const ID2: &str = "HN Link: https://news.ycombinator.com/item?id=2";
    let pinboard = FakePinboard::trimming();
    let mut base = bookmark("https://base/");
    base.note = format!("x\n\n{ID2}");
    let mut mover = bookmark("https://mover/");
    mover.note = format!("x\n\n{ID1}");
    let title = (1..20_000)
        .map(|len| "T".repeat(len))
        .find(|title| {
            let fitted = pinboard.fit(Bookmark {
                title: title.clone(),
                url: u("https://target/"),
                ..mover.clone()
            });
            pinboard.kept_of_cut(&fitted.note).is_some_and(|kept| {
                kept.len() > "x\n\nHN Link: h".len() && kept.len() < "x\n\n".len() + ID1.len() - 3
            })
        })
        .expect("a title that cuts inside the link");
    let pass = FakePass(move |bookmark: &Bookmark| {
        let is_mover = bookmark.url.as_str() == "https://mover/";
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            title: if is_mover {
                title.clone()
            } else {
                "Title".into()
            },
            note: format!("x\n\n{ID2}"),
            ..unchanged_plan(bookmark)
        }))
    });

    let outcome = assert_kept(&[base, mover], &pass, ID1).await;
    assert_eq!(outcome.refused, 1);
}

/// A mover storing [`LONG_USER_TEXT`] after an `a` block, planned `edited` after a `b`
/// block. Its short title lets a lone rewrite keep far more of the text than the target,
/// whose base plans the same note under a long title, so the text in between is its own.
async fn assert_stored_text_is_kept_after_an_earlier_block_changes(edited: &str) {
    let pinboard = FakePinboard::trimming();
    let mut base = bookmark("https://base/");
    base.note = "a".into();
    let mut mover = bookmark("https://mover/");
    mover.note = format!("a\n\n{LONG_USER_TEXT}");
    let planned = format!("b\n\n{edited}");
    let template = Bookmark {
        note: planned.clone(),
        ..mover.clone()
    };
    let short = title_cutting_inside(&pinboard, &template, "https://target/");
    let long = (short.len()..20_000)
        .map(|len| "T".repeat(len))
        .find(|title| {
            let fitted = pinboard.fit(Bookmark {
                title: title.clone(),
                url: u("https://target/"),
                ..template.clone()
            });
            pinboard
                .kept_of_cut(&fitted.note)
                .is_some_and(|kept| kept.len() < "b\n\n".len() + 20)
        })
        .expect("a title that cuts near the start of the text");
    let pass = FakePass(move |bookmark: &Bookmark| {
        let is_mover = bookmark.url.as_str() == "https://mover/";
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            title: if is_mover {
                short.clone()
            } else {
                long.clone()
            },
            note: planned.clone(),
            ..unchanged_plan(bookmark)
        }))
    });

    let outcome = assert_kept(&[base, mover], &pass, LONG_USER_TEXT).await;
    assert_eq!(outcome.refused, 1);
}

#[tokio::test]
async fn a_block_the_plan_extends_is_the_members_own_after_an_earlier_block_changes() {
    assert_stored_text_is_kept_after_an_earlier_block_changes(&format!(
        "{LONG_USER_TEXT} and more besides"
    ))
    .await;
}

#[tokio::test]
async fn a_block_the_plan_rewrites_is_the_members_own_up_to_the_change_after_an_earlier_one() {
    assert_stored_text_is_kept_after_an_earlier_block_changes(&format!(
        "{}X{} and more besides",
        &LONG_USER_TEXT[..50],
        &LONG_USER_TEXT[51..]
    ))
    .await;
}

/// Identical cut copies, the mover under a shorter title, both planned the whole note. A
/// stored `id=1` link the target holds whole starts the `id=1...` link both are cut in,
/// which only the mover's lone rewrite completes; that doesn't make the later block the
/// mover's own, as a stored block counts only in its own place.
#[tokio::test]
async fn a_duplicate_whose_stored_block_starts_a_later_block_is_still_absorbed() {
    let link = "HN Link: https://news.ycombinator.com/item?id=1";
    let full = std::iter::once(link.to_owned())
        .chain((1..=300u64).flat_map(|n| {
            [
                format!("{:016x} para", n.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ n),
                format!("{link}{n}"),
            ]
        }))
        .collect::<Vec<_>>()
        .join("\n\n");
    let incumbent = FakePinboard::trimming().fit(Bookmark {
        title: "A long title that takes room from the note at the target, and then some more room"
            .into(),
        note: full.clone(),
        ..bookmark("https://target/")
    });
    let pinboard = FakePinboard::trimming();
    let stored_whole = pinboard
        .kept_of_cut(&incumbent.note)
        .and_then(|kept| kept.rsplit_once("\n\n"))
        .map_or(0, |(whole, _)| whole.split("\n\n").count());
    assert!(
        pinboard
            .kept_of_cut(&incumbent.note)
            .and_then(|kept| kept.rsplit("\n\n").next())
            .is_some_and(|cut| cut.starts_with("HN Link: https://")),
        "the copies are cut inside a link"
    );
    for title_len in [1, 10, 30, 50] {
        let mover = Bookmark {
            url: u("https://mover/"),
            title: "T".repeat(title_len),
            ..incumbent.clone()
        };
        let plan_of = {
            let full = full.clone();
            move |bookmark: &Bookmark| Bookmark {
                url: u("https://target/"),
                note: full.clone(),
                ..unchanged_plan(bookmark)
            }
        };
        let lone_rewrite = fit_plan(&pinboard, Some(&mover), &plan_of(&mover));
        let reached = pinboard
            .kept_of_cut(&lone_rewrite.note)
            .and_then(|kept| kept.rsplit_once("\n\n"))
            .map_or("", |(whole, _)| whole);
        assert!(
            reached
                .split("\n\n")
                .skip(stored_whole)
                .any(|block| block.starts_with(link) && block != link),
            "title of {title_len}: the lone rewrite completes a later block the `id=1` link starts"
        );
        let pass = FakePass(move |bookmark: &Bookmark| Ok(Plan::Bookmark(plan_of(bookmark))));

        let (first, _, after) = run_twice(&[incumbent.clone(), mover], &pass).await;
        assert_eq!(first.refused, 0, "title of {title_len}");
        assert_eq!(
            after,
            std::slice::from_ref(&incumbent),
            "title of {title_len}"
        );
    }
}

/// Identical copies cut inside an `HN Link:` block, the mover under a shorter title, both
/// planned the whole note. The cut starts every link block, even later ones only the
/// mover's lone rewrite reaches, but counts only in its own place, held by the target.
#[tokio::test]
async fn a_duplicate_whose_stored_cut_starts_a_later_block_is_still_absorbed() {
    let full = (1..=300u64)
        .flat_map(|n| {
            [
                format!("{:016x} para", n.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ n),
                format!("HN Link: https://news.ycombinator.com/item?id={n}"),
            ]
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let pinboard = FakePinboard::trimming();
    let at_target = |title: String| Bookmark {
        title,
        note: full.clone(),
        ..bookmark("https://target/")
    };
    let stored_cut = |fitted: &Bookmark| {
        let kept = pinboard.kept_of_cut(&fitted.note).expect("the note is cut");
        kept.rsplit("\n\n").next().unwrap_or(kept).to_owned()
    };
    let incumbent = (200..400)
        .map(|title_len| pinboard.fit(at_target("A".repeat(title_len))))
        .find(|fitted| {
            let cut = stored_cut(fitted);
            cut.starts_with("HN Link: https://") && !cut.contains("id=")
        })
        .expect("a title that cuts inside a link, before its id");
    let mover = Bookmark {
        url: u("https://mover/"),
        title: "T".into(),
        ..incumbent.clone()
    };
    let plan_of = move |bookmark: &Bookmark| Bookmark {
        url: u("https://target/"),
        note: full.clone(),
        ..unchanged_plan(bookmark)
    };
    let lone_rewrite = fit_plan(&pinboard, Some(&mover), &plan_of(&mover));
    let cut = stored_cut(&incumbent);
    let reached = &lone_rewrite.note[incumbent.note.len() - TRUNCATION_MARKER.len()..];
    assert!(
        reached.contains(&format!("\n\n{cut}")),
        "the lone rewrite reaches a later block the stored cut starts: {reached:?}"
    );
    let pass = FakePass(move |bookmark: &Bookmark| Ok(Plan::Bookmark(plan_of(bookmark))));

    let (first, _, after) = run_twice(&[incumbent.clone(), mover], &pass).await;
    assert_eq!(first.refused, 0);
    assert_eq!(after, [incumbent]);
}

#[tokio::test]
async fn a_block_the_plan_extends_is_the_members_own_wherever_the_plan_moves_it() {
    assert_stored_text_is_kept_after_an_earlier_block_changes(&format!(
        "c\n\n{LONG_USER_TEXT} and more besides"
    ))
    .await;
}

/// The mover's plan swaps its stored block for one the incumbent's plan appends past the
/// target's cut. A dropped stored block doesn't make the new one the mover's.
#[tokio::test]
async fn a_stored_block_the_plan_drops_does_not_make_a_carried_block_the_members() {
    let pinboard = FakePinboard::trimming();
    let incumbent = with_note_just_under_the_budget(&pinboard, &bookmark("https://target/"));
    let mut mover = bookmark("https://mover/");
    mover.note = "old user text".into();
    let pass = FakePass(|bookmark: &Bookmark| {
        let note = if bookmark.url.as_str() == "https://target/" {
            format!("{}\n\nnew user text", bookmark.note)
        } else {
            "new user text".into()
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            note,
            ..unchanged_plan(bookmark)
        }))
    });

    let outcome = run(&pinboard, &[incumbent, mover], &pass).await;
    assert_eq!(outcome.refused, 0);
    assert_eq!(
        *pinboard.deleted.borrow(),
        strings(&["https://mover/"]),
        "{:?}",
        pinboard.ops.borrow()
    );
}

/// Two planned bookmarks outweigh two failed lookups, so the run is no outage.
#[tokio::test]
async fn planned_bookmarks_count_as_reaching_the_source() {
    let books = vec![
        bookmark("https://x/bad-1"),
        bookmark("https://x/good-1"),
        bookmark("https://x/bad-2"),
        bookmark("https://x/good-2"),
    ];
    let pass = FakePass(|bookmark: &Bookmark| {
        if bookmark.url.as_str().contains("bad") {
            Err(item_error())
        } else {
            Ok(Plan::Bookmark(unchanged_plan(bookmark)))
        }
    });

    let outcome = run(&FakePinboard::default(), &books, &pass).await;

    assert_eq!(
        (outcome.reached, outcome.plan_failed),
        (2, 2),
        "{outcome:?}"
    );
    outcome.into_result().expect("a minority of failed lookups");
}

#[tokio::test]
async fn a_few_failed_lookups_are_reported_as_skipped() {
    let books = vec![bookmark("https://x/bad"), bookmark("https://x/good")];
    let pass = FakePass(|bookmark: &Bookmark| {
        if bookmark.url.as_str().contains("bad") {
            Err(item_error())
        } else {
            Ok(Plan::Unchanged)
        }
    });
    let outcome = run(&FakePinboard::default(), &books, &pass).await;

    let (result, logs) = crate::test_support::capturing_logs(async { outcome.into_result() }).await;

    result.expect("one failed lookup is survivable");
    assert_eq!(
        crate::test_support::warnings(&logs),
        ["WARN 1 bookmark(s) skipped after a failed lookup; the rest were cleaned up"]
    );
}

#[tokio::test]
async fn a_refused_rewrite_is_counted_in_the_closing_warning() {
    let books = vec![bookmark("https://x/bad"), bookmark("https://x/mover")];
    let pass = FakePass(|bookmark: &Bookmark| {
        if bookmark.url.as_str().contains("bad") {
            Err(item_error())
        } else {
            Ok(Plan::Bookmark(Bookmark {
                url: u("https://x/bad"),
                ..unchanged_plan(bookmark)
            }))
        }
    });
    let pinboard = FakePinboard::default();

    let (outcome, logs) = crate::test_support::capturing_logs(run(&pinboard, &books, &pass)).await;

    assert_eq!(outcome.refused, 1, "{outcome:?}");
    assert_eq!(
        crate::test_support::warnings(&logs).last().copied(),
        Some("WARN 1 rewrite(s) not made, each logged above with why")
    );
}

#[tokio::test]
async fn a_half_applied_merge_names_how_many_absorbed_urls_remain() {
    let mut resident = bookmark("https://target/");
    resident.note = "resident".into();
    let movers: Vec<Bookmark> = ["https://mover-1/", "https://mover-2/", "https://mover-3/"]
        .into_iter()
        .map(|url| Bookmark {
            note: format!("from {url}"),
            ..bookmark(url)
        })
        .collect();
    let all: Vec<Bookmark> = movers.iter().cloned().chain([resident]).collect();
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard {
        fail_delete_urls: ["https://mover-2/".to_owned()].into(),
        ..FakePinboard::default()
    };

    let (outcome, logs) = crate::test_support::capturing_logs(run_over(
        &pinboard,
        &all,
        &movers,
        WriteMode::Live,
        &pass,
    ))
    .await;

    assert_eq!(outcome.write_failed, 1, "{outcome:?}");
    let errors: Vec<&str> = crate::test_support::complaints(&logs)
        .into_iter()
        .filter(|line| line.starts_with("ERROR"))
        .collect();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].starts_with("ERROR merged https://target/ but 1 absorbed URL(s) remain: "),
        "{errors:?}"
    );
}

#[tokio::test]
async fn a_live_run_prints_no_preview() {
    let books = vec![bookmark("https://x/a")];
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            title: "New".into(),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::default();

    let (outcome, out) = crate::test_support::capturing_stdout(run(&pinboard, &books, &pass)).await;

    assert_eq!(outcome.changed, 1, "{outcome:?}");
    assert!(outcome.preview.is_empty(), "{:?}", outcome.preview);
    assert_eq!(out, "");
}

/// A Pinboard that refuses every write to `https://target/` as too long, with a 414.
fn refusing_writes_to_the_target() -> FakePinboard {
    FakePinboard {
        too_long_urls: ["https://target/".to_owned()].into(),
        ..FakePinboard::trimming()
    }
}

/// Plans the mover onto the target and every other bookmark onto the mover's URL.
fn mover_onto_target_others_onto_mover() -> FakePass<impl Fn(&Bookmark) -> Result<Plan, SourceError>>
{
    FakePass(|bookmark: &Bookmark| {
        let to = match bookmark.url.as_str() {
            "https://mover/" => "https://target/",
            _ => "https://mover/",
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(to),
            ..unchanged_plan(bookmark)
        }))
    })
}

#[tokio::test]
async fn a_merge_refused_as_too_long_writes_nothing_and_then_converges() {
    let mut resident = bookmark("https://target/");
    resident.note = "the resident's own note".into();
    let mut mover = bookmark("https://mover/");
    mover.note = "the mover's own note".into();
    let mut other = bookmark("https://other/");
    other.note = "a bookmark heading for the mover's URL".into();
    let all = vec![resident.clone(), mover.clone(), other.clone()];
    let slice = vec![mover.clone(), other];
    let pass = mover_onto_target_others_onto_mover();

    let pinboard = refusing_writes_to_the_target();
    let first = run_over(&pinboard, &all, &slice, WriteMode::Live, &pass).await;
    assert!(pinboard.ops.borrow().is_empty(), "{:?}", pinboard.ops);
    assert_eq!(
        (first.changed, first.refused, first.write_failed),
        (0, 2, 0)
    );

    let pinboard = FakePinboard::trimming();
    run_over(&pinboard, &all, &slice, WriteMode::Live, &pass)
        .await
        .into_result()
        .unwrap();
    let settled = crate::test_support::replay(&all, &pinboard.ops.borrow());
    let target = settled
        .iter()
        .find(|bookmark| bookmark.url.as_str() == "https://target/")
        .expect("the target stays");
    assert_eq!(target.note, format!("{}\n\n{}", resident.note, mover.note));
}

#[tokio::test]
async fn a_move_refused_as_too_long_stays_where_it_is() {
    let books = vec![bookmark("https://mover/")];

    let pinboard = refusing_writes_to_the_target();
    let outcome = run(&pinboard, &books, &onto_target()).await;
    assert!(pinboard.ops.borrow().is_empty(), "{:?}", pinboard.ops);
    assert_eq!((outcome.changed, outcome.refused), (0, 1));
}

#[tokio::test]
async fn a_move_refused_as_too_long_is_not_written_over() {
    let books = vec![bookmark("https://mover/"), bookmark("https://other/")];

    let pinboard = refusing_writes_to_the_target();
    let outcome = run(&pinboard, &books, &mover_onto_target_others_onto_mover()).await;
    assert!(pinboard.ops.borrow().is_empty(), "{:?}", pinboard.ops);
    assert_eq!((outcome.changed, outcome.refused), (0, 2));
}

#[tokio::test]
async fn a_tags_only_rewrite_refused_as_too_long_writes_nothing() {
    let stored = bookmark("https://target/");
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            tags: tag_list(&["a", "b", "new"]),
            ..unchanged_plan(bookmark)
        }))
    });

    let pinboard = refusing_writes_to_the_target();
    let outcome = run(&pinboard, &[stored], &pass).await;
    assert!(pinboard.ops.borrow().is_empty(), "{:?}", pinboard.ops);
    assert_eq!((outcome.changed, outcome.refused), (0, 1));
}

#[tokio::test]
async fn a_three_member_merge_refused_as_too_long_protects_every_member() {
    let mut first = bookmark("https://m1/");
    first.note = "first".into();
    let mut second = bookmark("https://m2/");
    second.note = "second".into();
    let mut third = bookmark("https://m3/");
    third.note = "third".into();
    let mut heading_to_second = bookmark("https://other/");
    heading_to_second.note = "other".into();
    let books = vec![first, second, third, heading_to_second];
    let pass = FakePass(|bookmark: &Bookmark| {
        let to = match bookmark.url.as_str() {
            "https://other/" => "https://m2/",
            _ => "https://target/",
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(to),
            ..unchanged_plan(bookmark)
        }))
    });

    let pinboard = refusing_writes_to_the_target();
    let outcome = run(&pinboard, &books, &pass).await;
    assert!(pinboard.ops.borrow().is_empty(), "{:?}", pinboard.ops);
    assert_eq!(
        (outcome.changed, outcome.refused, outcome.write_failed),
        (0, 2, 0)
    );
}

/// The chain `a -> b -> c -> e`, written from its far end, with a fourth bookmark `d`
/// heading for `b` too and held back there: `a`'s note just fits on its own, and not beside
/// `d`'s. Checks that none is lost and `d` is left as stored, and returns the outcome.
async fn chain_with_a_held_back_plan(pinboard: &FakePinboard) -> PassOutcome {
    let a = with_note_just_under_the_budget(pinboard, &bookmark("https://a/"));
    let mut b = bookmark("https://b/");
    b.note = "b's own note".into();
    let mut c = bookmark("https://c/");
    c.note = "c's own note".into();
    let mut d = bookmark("https://d/");
    d.note = "d, longer than the room a leaves".into();
    let books = vec![a, b, c, d.clone()];
    let pass = FakePass(|bookmark: &Bookmark| {
        let to = match bookmark.url.as_str() {
            "https://b/" => "https://c/",
            "https://c/" => "https://e/",
            _ => "https://b/",
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(to),
            ..unchanged_plan(bookmark)
        }))
    });
    let outcome = run(pinboard, &books, &pass).await;
    let after = crate::test_support::replay(&books, &pinboard.ops.borrow());
    assert!(after.contains(&d), "{after:?}");
    for book in &books {
        let is_kept = after.iter().any(|kept| kept.note == book.note);
        assert!(is_kept, "{}: {after:?}", book.url);
    }
    outcome
}

/// The plan held back at `b` counts once, alone or with its group refused whole.
#[tokio::test]
async fn a_held_back_plan_counts_once_whichever_write_is_refused() {
    for (too_long, tally) in [
        (None, (3, 1, 0)),
        (Some("https://e/"), (0, 3, 0)),
        (Some("https://c/"), (1, 2, 0)),
        (Some("https://b/"), (2, 2, 0)),
    ] {
        let pinboard = FakePinboard {
            too_long_urls: too_long.iter().map(ToString::to_string).collect(),
            ..FakePinboard::trimming()
        };
        let outcome = chain_with_a_held_back_plan(&pinboard).await;
        assert_eq!(
            (outcome.changed, outcome.refused, outcome.write_failed),
            tally,
            "{too_long:?}: {outcome:?}"
        );
    }
}

/// A Pinboard that can't send a write to `https://target/` at all, too long even with no
/// note, and says so up front ([`BookmarkStore::can_write`]).
fn unable_to_write_the_target() -> FakePinboard {
    FakePinboard {
        unwritable_urls: ["https://target/".to_owned()].into(),
        ..FakePinboard::trimming()
    }
}

#[tokio::test]
async fn a_move_that_can_never_be_sent_is_refused_up_front_and_previewed() {
    let books = vec![bookmark("https://mover/")];
    let pinboard = unable_to_write_the_target();

    let dry = run_dry(&pinboard, &books, &onto_target()).await;
    assert_eq!((dry.changed, dry.refused), (0, 1));
    assert_eq!(
        dry.preview,
        vec![
            "[dry-run] https://target/",
            "          (refused: too long for Pinboard's request URL even with no note)",
        ]
    );

    let live = run(&pinboard, &books, &onto_target()).await;
    assert!(pinboard.ops.borrow().is_empty(), "{:?}", pinboard.ops);
    assert_eq!((live.changed, live.refused, live.write_failed), (0, 1, 0));
}

#[tokio::test]
async fn a_mover_whose_merge_can_never_be_sent_stays_where_it_is() {
    let mut resident = bookmark("https://target/");
    resident.note = "the resident's own note".into();
    let mut mover = bookmark("https://mover/");
    mover.note = "the mover's own note".into();
    let mut other = bookmark("https://other/");
    other.note = "a bookmark heading for the mover's URL".into();
    let all = vec![resident, mover.clone(), other.clone()];
    let slice = vec![mover, other];
    let pass = mover_onto_target_others_onto_mover();
    let pinboard = unable_to_write_the_target();

    let dry = run_over(&pinboard, &all, &slice, WriteMode::DryRun, &pass).await;
    assert_eq!((dry.changed, dry.refused), (0, 2), "{:?}", dry.preview);
    assert_eq!(
        dry.preview,
        vec![
            "[dry-run] https://mover/",
            "          (refused: would merge into https://target/, too long for \
             Pinboard's request URL even with no note)",
            "[dry-run] https://mover/",
            "          (refused: occupied by a bookmark whose rewrite is too long for \
             Pinboard's request URL)",
        ]
    );

    let live = run_over(&pinboard, &all, &slice, WriteMode::Live, &pass).await;
    assert!(pinboard.ops.borrow().is_empty(), "{:?}", pinboard.ops);
    assert_eq!((live.changed, live.refused, live.write_failed), (0, 2, 0));
}

#[tokio::test]
async fn a_swap_with_a_write_that_can_never_be_sent_writes_neither() {
    let books = vec![bookmark("https://a/"), bookmark("https://target/")];
    let pass = FakePass(|bookmark: &Bookmark| {
        let to = if bookmark.url.as_str() == "https://a/" {
            "https://target/"
        } else {
            "https://a/"
        };
        Ok(Plan::Bookmark(Bookmark {
            url: u(to),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = unable_to_write_the_target();

    let outcome = run(&pinboard, &books, &pass).await;
    assert!(pinboard.ops.borrow().is_empty(), "{:?}", pinboard.ops);
    assert_eq!(
        (outcome.changed, outcome.refused, outcome.write_failed),
        (0, 2, 0)
    );
    outcome.into_result().unwrap();
}

#[tokio::test]
async fn a_merge_that_only_absorbs_sends_no_write_and_still_absorbs() {
    let pinboard = unable_to_write_the_target();
    let (resident, mover) = long_resident_and_absorbable_mover();
    let all = vec![mover.clone(), resident.clone()];

    let outcome = run_over(&pinboard, &all, &[mover], WriteMode::Live, &onto_target()).await;
    assert_eq!(*pinboard.deleted.borrow(), strings(&["https://mover/"]));
    assert_eq!((outcome.changed, outcome.refused), (1, 0));
}

#[tokio::test]
async fn a_plan_that_writes_nothing_is_not_refused_however_long() {
    let books = vec![bookmark("https://target/")];
    let pass = FakePass(|bookmark: &Bookmark| Ok(Plan::Bookmark(unchanged_plan(bookmark))));
    let pinboard = unable_to_write_the_target();

    let outcome = run(&pinboard, &books, &pass).await;
    assert_eq!((outcome.changed, outcome.refused), (0, 0));

    let pinboard = unable_to_write_the_target();
    let books = vec![with_note_just_under_the_budget(
        &pinboard,
        &bookmark("https://target/"),
    )];
    let outcome = run(&pinboard, &books, &appending_a_link(&["a", "b"])).await;
    assert_eq!(
        (outcome.changed, outcome.refused),
        (0, 0),
        "an append past the cut stores nothing new, so nothing is sent"
    );
}

#[tokio::test]
async fn a_merge_whose_lead_can_never_be_sent_is_refused_whole() {
    let books = vec![bookmark("https://target/"), bookmark("https://mover/")];
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            title: "New".into(),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = unable_to_write_the_target();

    let dry = run_dry(&pinboard, &books, &pass).await;
    assert_eq!((dry.changed, dry.refused), (0, 1));
    assert_eq!(
        dry.preview,
        vec![
            "[dry-run] https://target/",
            "          (refused: too long for Pinboard's request URL even with no note)",
        ]
    );
    let live = run(&pinboard, &books, &pass).await;
    assert!(pinboard.ops.borrow().is_empty(), "{:?}", pinboard.ops);
    assert_eq!((live.changed, live.refused, live.write_failed), (0, 1, 0));
}

/// The record that stays can still be sent alone, and a duplicate must not freeze it.
#[tokio::test]
async fn a_mover_that_makes_a_merge_unsendable_is_held_back_alone() {
    let tagged = |url: &str, prefix: &str| Bookmark {
        note: String::new(),
        tags: (0..250).map(|n| format!("{prefix}-{n:07}")).collect(),
        ..bookmark(url)
    };
    let incumbent = tagged("https://target/", "incumbent");
    let mover = tagged("https://mover/", "moverxxxx");
    let books = vec![incumbent.clone(), mover.clone()];
    let pass = FakePass(|bookmark: &Bookmark| {
        Ok(Plan::Bookmark(Bookmark {
            url: u("https://target/"),
            title: "New".into(),
            ..unchanged_plan(bookmark)
        }))
    });
    let pinboard = FakePinboard::trimming();
    assert!(pinboard.can_write(&incumbent).is_ok() && pinboard.can_write(&mover).is_ok());

    let dry = run_dry(&pinboard, &books, &pass).await;
    assert_eq!((dry.changed, dry.refused), (1, 1), "{:?}", dry.preview);
    assert_eq!(
        dry.preview[..2],
        [
            "[dry-run] https://mover/",
            "          (refused: would merge into https://target/, too long for \
             Pinboard's request URL even with no note)",
        ]
    );

    let (live, logs) = crate::test_support::capturing_logs(run(&pinboard, &books, &pass)).await;
    assert_eq!((live.changed, live.refused, live.write_failed), (1, 1, 0));
    assert_eq!(pinboard.updated_urls(), ["https://target/"]);
    assert_eq!(pinboard.updated.borrow()[0].description, "New");
    assert!(pinboard.deleted.borrow().is_empty());
    let held = crate::test_support::warnings(&logs)[0];
    let size = held
        .strip_prefix(
            "WARN not merging https://mover/ into https://target/: the merge would be too long \
             for Pinboard's request URL even with no note (",
        )
        .and_then(|rest| rest.strip_suffix(" bytes without the note, over the 8201-byte limit)"))
        .unwrap_or_else(|| panic!("{held}"));
    assert!(size.parse::<usize>().unwrap() > 8201, "{held}");
}

/// With no record staying at the target, a mover that can be sent leads the merge, so one
/// too long to send alone joins it behind, whichever comes first.
#[tokio::test]
async fn with_no_record_staying_a_mover_that_can_be_sent_leads() {
    let long = Bookmark {
        title: "t".repeat(8300),
        ..bookmark("https://long/")
    };
    let short = bookmark("https://short/");
    let third = bookmark("https://third/");
    for books in [
        vec![long.clone(), short.clone()],
        vec![long.clone(), short.clone(), third.clone()],
        vec![short.clone(), long.clone(), third.clone()],
    ] {
        let mut deleted = vec!["https://short/", "https://long/", "https://third/"];
        deleted.truncate(books.len());
        let pinboard = FakePinboard::trimming();
        let outcome = run(&pinboard, &books, &onto_target()).await;
        assert_eq!(
            (outcome.changed, outcome.refused, outcome.write_failed),
            (1, 0, 0),
            "{books:?}"
        );
        assert_eq!(pinboard.updated_urls(), ["https://target/"]);
        assert_eq!(pinboard.updated.borrow()[0].description, short.title);
        assert_eq!(*pinboard.deleted.borrow(), strings(&deleted));
    }
}

#[tokio::test]
async fn with_no_record_staying_and_no_mover_that_can_be_sent_the_merge_is_refused() {
    let books: Vec<Bookmark> = ["https://one/", "https://two/"]
        .iter()
        .map(|url| Bookmark {
            title: "t".repeat(8300),
            ..bookmark(url)
        })
        .collect();
    let pinboard = FakePinboard::trimming();

    let outcome = run(&pinboard, &books, &onto_target()).await;
    assert!(pinboard.ops.borrow().is_empty(), "{:?}", pinboard.ops);
    assert_eq!(
        (outcome.changed, outcome.refused, outcome.write_failed),
        (0, 1, 0)
    );
}

/// A record staying at the target leads, so only how the whole merge would be sent decides.
#[tokio::test]
async fn a_mover_too_long_alone_still_merges_into_a_record_that_stays() {
    let resident = bookmark("https://target/");
    let long = Bookmark {
        title: "t".repeat(8300),
        ..bookmark("https://long/")
    };
    let short = bookmark("https://short/");
    let all = vec![resident, long.clone(), short.clone()];
    let pinboard = FakePinboard::trimming();

    let outcome = run_over(
        &pinboard,
        &all,
        &[long, short],
        WriteMode::Live,
        &onto_target(),
    )
    .await;
    assert_eq!(
        (outcome.refused, outcome.write_failed),
        (0, 0),
        "{outcome:?}"
    );
    assert_eq!(
        *pinboard.deleted.borrow(),
        strings(&["https://long/", "https://short/"])
    );
}

/// An incumbent leads its merge as a resident does, so the movers merge behind it in
/// snapshot order, one too long to send alone included.
#[tokio::test]
async fn a_mover_too_long_alone_still_merges_behind_an_incumbent() {
    let long = Bookmark {
        title: "t".repeat(8300),
        ..bookmark("https://long/")
    };
    let books = vec![
        long,
        bookmark("https://short/"),
        bookmark("https://target/"),
    ];
    let pinboard = FakePinboard::trimming();

    let outcome = run(&pinboard, &books, &onto_target()).await;
    assert_eq!(
        (outcome.refused, outcome.write_failed),
        (0, 0),
        "{outcome:?}"
    );
    assert_eq!(
        *pinboard.deleted.borrow(),
        strings(&["https://long/", "https://short/"])
    );
}

/// Merging off, as it is unless `merge_duplicates` turns it on.
mod leaving_duplicates_alone {
    use super::*;
    use crate::test_support::replay;
    use proptest::prelude::*;

    fn moving<'m>(moves: &'m [(&'m str, &'m str)]) -> impl CleanupPass + 'm {
        FakePass(move |b: &Bookmark| {
            let to = moves.iter().find(|(from, _)| u(from) == b.url);
            Ok(to.map_or(Plan::Unchanged, |(_, to)| {
                Plan::Bookmark(Bookmark {
                    url: u(to),
                    tags: tag_list(&["tidied"]),
                    ..b.clone()
                })
            }))
        })
    }

    /// What the account holds after a run, its outcome, and what a second run did.
    async fn settled(
        books: &[Bookmark],
        slice: &[Bookmark],
        moves: &[(&str, &str)],
    ) -> (Vec<Bookmark>, PassOutcome) {
        let pinboard = FakePinboard::default();
        let run = async |books: &[Bookmark], slice: &[Bookmark], mode| {
            let view = AccountView::new(books.to_vec());
            let store = CleanupStore::new(&pinboard, view, mode, OnDuplicate::LeaveAlone);
            let outcome = run_pass(&store, slice, "test", NO_DATING, &moving(moves)).await;
            (store.snapshot(|_| true), outcome)
        };
        let (previewed, dry) = run(books, slice, WriteMode::DryRun).await;
        let (after, outcome) = run(books, slice, WriteMode::Live).await;
        assert_eq!(previewed, after, "the dry run");
        assert_eq!(
            (dry.changed, dry.left_alone),
            (outcome.changed, outcome.left_alone)
        );

        let slice: Vec<Bookmark> = after
            .iter()
            .filter(|b| !books.contains(b) || slice.contains(b))
            .cloned()
            .collect();
        let (again, second) = run(&after, &slice, WriteMode::Live).await;
        assert_eq!(again, after, "a second run");
        assert_eq!(second.changed, 0, "a second run");
        assert_eq!(second.left_alone, outcome.left_alone, "a second run");
        (after, outcome)
    }

    /// What the account holds after one run, and its outcome.
    async fn once(
        pinboard: &FakePinboard,
        books: &[Bookmark],
        moves: &[(&str, &str)],
    ) -> (Vec<Bookmark>, PassOutcome) {
        let view = AccountView::new(books.to_vec());
        let store = CleanupStore::new(pinboard, view, WriteMode::Live, OnDuplicate::LeaveAlone);
        let outcome = run_pass(&store, books, "test", NO_DATING, &moving(moves)).await;
        (store.snapshot(|_| true), outcome)
    }

    fn urls(books: &[Bookmark]) -> Vec<&str> {
        let mut urls: Vec<&str> = books.iter().map(|b| b.url.as_str()).collect();
        urls.sort_unstable();
        urls
    }

    const A: &str = "https://a/";
    const B: &str = "https://b/";
    const T: &str = "https://t/";
    const U: &str = "https://u/";

    /// Whether the occupant is another source's or this pass's own, which is still tidied.
    #[tokio::test]
    async fn a_bookmark_whose_target_is_taken_stays_as_it_is() {
        let books = [bookmark(A), bookmark(T)];
        for (slice, changed) in [(&books[..1], 0), (&books[..], 1)] {
            let (after, outcome) = settled(&books, slice, &[(A, T), (T, T)]).await;

            assert_eq!(urls(&after), [A, T]);
            assert!(after.contains(&books[0]), "{after:?}");
            assert_eq!((outcome.changed, outcome.left_alone), (changed, 1));
            assert_eq!(outcome.refused, 0);
            outcome.into_result().unwrap();
        }
    }

    /// Even where a merge would store nothing and only delete.
    #[tokio::test]
    async fn an_exact_duplicate_is_not_deleted() {
        let books = [bookmark(A), bookmark(T)];
        let pass = FakePass(|b: &Bookmark| {
            Ok(Plan::Bookmark(Bookmark {
                url: u(T),
                ..b.clone()
            }))
        });
        for (on_duplicate, held) in [
            (OnDuplicate::Merge, &[T][..]),
            (OnDuplicate::LeaveAlone, &[A, T]),
        ] {
            let pinboard = FakePinboard::default();
            let view = AccountView::new(books.to_vec());
            let store = CleanupStore::new(&pinboard, view, WriteMode::Live, on_duplicate);
            let outcome = run_pass(&store, &books, "test", NO_DATING, &pass).await;
            assert_eq!(urls(&store.snapshot(|_| true)), held);
            assert_eq!(outcome.left_alone, held.len() - 1);
        }
    }

    #[tokio::test]
    async fn one_of_two_moves_to_a_free_url() {
        let books = [bookmark(A), bookmark(B)];

        let (after, outcome) = settled(&books, &books, &[(A, T), (B, T), (T, T)]).await;

        assert_eq!(urls(&after), [B, T]);
        assert!(after.contains(&books[1]), "{after:?}");
        assert_eq!((outcome.changed, outcome.left_alone), (1, 1));
    }

    #[tokio::test]
    async fn a_target_whose_occupant_moves_away_is_free() {
        for books in [[bookmark(A), bookmark(T)], [bookmark(T), bookmark(A)]] {
            let pinboard = FakePinboard::default();
            let (held, outcome) = once(&pinboard, &books, &[(A, T), (T, U)]).await;

            assert_eq!(urls(&held), [T, U]);
            assert_eq!((outcome.changed, outcome.left_alone), (2, 0));
        }
    }

    /// Nothing tells the copy a failed delete left behind from one the user made, so the next
    /// run leaves it; this one failed.
    #[tokio::test]
    async fn a_half_made_move_leaves_a_duplicate() {
        let books = [bookmark(A)];
        let pinboard = FakePinboard {
            fail_delete_urls: HashSet::from([A.to_owned()]),
            ..FakePinboard::default()
        };
        let (held, outcome) = once(&pinboard, &books, &[(A, T)]).await;
        assert_eq!(urls(&held), [A, T]);
        outcome.into_result().unwrap_err();

        let (after, outcome) = once(&FakePinboard::default(), &held, &[(A, T)]).await;

        assert_eq!(urls(&after), [A, T]);
        assert_eq!((outcome.changed, outcome.left_alone), (0, 1));
        outcome.into_result().unwrap();
    }

    /// Each is logged and previewed once with why, then counted, and a run that left none alone
    /// says nothing of it.
    #[tokio::test]
    async fn a_duplicate_is_reported_once_with_why() {
        let c = "https://c/";
        let taken = format!("it is a duplicate of {T}");
        let moves = format!("{A} would move to {T} too");
        let blocked = format!("it would move to {B}, occupied by a bookmark left alone");
        for (urls, table, left) in [
            (vec![A, T], vec![(A, T)], vec![(A, &taken)]),
            (vec![A, T], vec![(A, T), (T, T)], vec![(A, &taken)]),
            (vec![A, B], vec![(A, T), (B, T)], vec![(B, &moves)]),
            (
                vec![T, B, c],
                vec![(B, T), (c, B)],
                vec![(B, &taken), (c, &blocked)],
            ),
            (vec![A], vec![(A, T)], vec![]),
        ] {
            let books: Vec<_> = urls.into_iter().map(bookmark).collect();
            let pinboard = FakePinboard::default();
            let view = AccountView::new(books.clone());
            let store =
                CleanupStore::new(&pinboard, view, WriteMode::DryRun, OnDuplicate::LeaveAlone);
            let pass = moving(&table);
            let run = run_pass(&store, &books, "test", NO_DATING, &pass);
            let (outcome, logs) = crate::test_support::capturing_logs(run).await;

            let mut wanted: Vec<_> = left
                .iter()
                .map(|(url, why)| format!("INFO leaving {url} alone: {why}"))
                .collect();
            if !left.is_empty() {
                wanted.push(format!(
                    "INFO {} bookmark(s) left alone because of duplicates, each logged above; \
                     see `merge_duplicates`",
                    left.len()
                ));
            }
            let told = logs.iter().filter(|line| line.contains("alone"));
            assert_eq!(told.collect::<Vec<_>>(), wanted.iter().collect::<Vec<_>>());
            let preview = outcome.preview.join("\n");
            for (url, why) in &left {
                let line = format!("[dry-run] {url}\n          (left alone: {why})");
                assert_eq!(preview.matches(&line).count(), 1, "{preview}");
            }
        }
    }

    /// So nothing lands on the bookmark that never left.
    #[tokio::test]
    async fn a_target_whose_occupant_fails_to_move_stays_taken() {
        let books = [bookmark(A), bookmark(T)];
        let pinboard = FakePinboard {
            fail_update_urls: HashSet::from([U.to_owned()]),
            ..FakePinboard::default()
        };

        let (held, outcome) = once(&pinboard, &books, &[(A, T), (T, U)]).await;

        assert!(books.iter().all(|b| held.contains(b)), "{held:?}");
        assert_eq!((outcome.changed, outcome.write_failed), (0, 1));
    }

    /// B's way is blocked, so A's is too, in whichever order they are read.
    #[tokio::test]
    async fn a_target_whose_occupant_is_left_alone_stays_taken() {
        let books = [bookmark(A), bookmark(B), bookmark(T)];
        let reversed = [bookmark(T), bookmark(B), bookmark(A)];
        for books in [books, reversed] {
            let (after, outcome) = settled(&books, &books, &[(A, B), (B, T)]).await;

            assert_eq!(after.len(), 3);
            assert!(books.iter().all(|b| after.contains(b)), "{after:?}");
            assert_eq!((outcome.changed, outcome.left_alone), (0, 2));
            assert_eq!(outcome.refused, 0);
        }
    }

    /// However long the way to the one that can't move, and whichever is read first.
    #[tokio::test]
    async fn a_whole_chain_behind_a_duplicate_is_left_alone() {
        let c = "https://c/";
        let mut books = [bookmark(A), bookmark(B), bookmark(c), bookmark(T)];
        for _ in 0..2 {
            books.reverse();
            let (after, outcome) = settled(&books, &books, &[(A, B), (B, c), (c, T)]).await;

            assert_eq!(after, books);
            assert_eq!((outcome.changed, outcome.left_alone), (0, 3));
            assert_eq!(outcome.refused, 0);
        }
    }

    /// Two that would move to one URL, where the bookmark there stays for another reason.
    #[tokio::test]
    async fn neither_of_two_moves_to_a_url_that_stays_taken() {
        let c = "https://c/";
        let books = [bookmark(A), bookmark(B), bookmark(c), bookmark(T)];
        let (after, outcome) = settled(&books, &books, &[(A, c), (B, c), (c, T)]).await;
        assert_eq!(after, books);
        assert_eq!((outcome.left_alone, outcome.refused), (3, 0));

        let pass = FakePass(|b: &Bookmark| {
            if b.url == u(c) {
                return Err(item_error());
            }
            Ok(Plan::Bookmark(Bookmark {
                url: u(c),
                ..b.clone()
            }))
        });
        let pinboard = FakePinboard::default();
        let view = AccountView::new(books[..3].to_vec());
        let store = CleanupStore::new(&pinboard, view, WriteMode::Live, OnDuplicate::LeaveAlone);
        let outcome = run_pass(&store, &books[..3], "test", NO_DATING, &pass).await;
        assert_eq!(store.snapshot(|_| true), books[..3]);
        assert_eq!((outcome.left_alone, outcome.refused), (0, 1));
    }

    /// Whichever went first would be written over the other, which its own move might then
    /// fail to save.
    #[tokio::test]
    async fn a_swap_is_refused() {
        let books = [bookmark(A), bookmark(B)];

        let (held, outcome) = once(&FakePinboard::default(), &books, &[(A, B), (B, A)]).await;

        assert_eq!(held, books);
        assert_eq!((outcome.changed, outcome.refused), (0, 2));
        assert_eq!(outcome.left_alone, 0);
    }

    /// The occupant's old copy may be all that is left of an edit made meanwhile.
    #[tokio::test]
    async fn a_target_its_occupant_left_a_copy_at_stays_taken() {
        let books = [bookmark(A), bookmark(T)];
        let pinboard = FakePinboard {
            fail_delete_urls: HashSet::from([T.to_owned()]),
            ..FakePinboard::default()
        };

        let (held, outcome) = once(&pinboard, &books, &[(A, T), (T, U)]).await;

        assert_eq!(urls(&held), [A, T, U]);
        assert!(books.iter().all(|b| held.contains(b)), "{held:?}");
        assert_eq!((outcome.changed, outcome.write_failed), (1, 1));
        assert_eq!(outcome.refused, 1);
    }

    pub(super) const URLS: [&str; 6] = [A, B, "https://c/", "https://d/", T, U];

    #[derive(Debug, Clone, Copy, PartialEq)]
    pub(super) enum Saved {
        BeforeTheRun,
        /// Once the run has read the account.
        Meanwhile,
        Never,
    }

    /// One bookmark of a random account, at the URL of its position in [`URLS`].
    #[derive(Debug, Clone)]
    pub(super) struct Drawn {
        pub(super) saved: Saved,
        pub(super) is_scanned: bool,
        pub(super) public: bool,
        /// Where it is to move, or `None` for a failed lookup.
        pub(super) target: Option<usize>,
        /// What goes wrong at its URL.
        faults: Vec<Fault>,
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Fault {
        UpdateFails,
        DeleteFails,
        UpdateTooLong,
        NoWriteFits,
        UpdateMadeUnanswered,
        DeleteMadeUnanswered,
        MoveAnsweredOnRetry,
    }

    const FAULTS: [Fault; 7] = [
        Fault::UpdateFails,
        Fault::DeleteFails,
        Fault::UpdateTooLong,
        Fault::NoWriteFits,
        Fault::UpdateMadeUnanswered,
        Fault::DeleteMadeUnanswered,
        Fault::MoveAnsweredOnRetry,
    ];

    pub(super) fn drawn() -> impl Strategy<Value = Vec<Drawn>> {
        let fault = || proptest::bool::weighted(0.15);
        let one = (
            prop_oneof![
                8 => Just(Saved::BeforeTheRun),
                1 => Just(Saved::Meanwhile),
                1 => Just(Saved::Never),
            ],
            proptest::bool::weighted(0.8),
            any::<bool>(),
            proptest::option::weighted(0.9, 0..URLS.len()),
            std::array::from_fn::<_, { FAULTS.len() }, _>(|_| fault()),
        );
        let one = one.prop_map(|(saved, is_scanned, public, target, faults)| Drawn {
            saved,
            is_scanned,
            public,
            target,
            faults: FAULTS
                .into_iter()
                .zip(faults)
                .filter_map(|(fault, happens)| happens.then_some(fault))
                .collect(),
        });
        proptest::collection::vec(one, URLS.len())
    }

    /// How long the notes are, many about as long as a write can hold.
    fn note_lengths() -> impl Strategy<Value = Vec<usize>> {
        let one = prop_oneof![5 => Just(0), 3 => 6800..8000_usize, 1 => Just(9000)];
        proptest::collection::vec(one, URLS.len())
    }

    /// Each bookmark's note is its own, so that it can be told wherever it is. A long one ends
    /// with the paragraph it starts with.
    fn account(drawn: &[Drawn], note_lengths: &[usize]) -> Vec<Bookmark> {
        let held = drawn
            .iter()
            .zip(URLS)
            .zip(note_lengths)
            .filter(|((drawn, _), _)| drawn.saved == Saved::BeforeTheRun);
        held.map(|((drawn, url), length)| {
            let own = format!("the one at {url}");
            let note = if *length == 0 {
                own
            } else {
                let paragraph = format!("{own} {}", "b".repeat(400));
                [&*paragraph, &*"a".repeat(*length), &*paragraph].join("\n\n")
            };
            Bookmark {
                note,
                public: drawn.public,
                ..bookmark(url)
            }
        })
        .collect()
    }

    fn saved_meanwhile(drawn: &[Drawn]) -> Vec<Bookmark> {
        let drawn = drawn.iter().zip(URLS);
        let saved = drawn.filter(|(drawn, _)| drawn.saved == Saved::Meanwhile);
        saved
            .map(|(_, url)| Bookmark {
                note: format!("saved at {url}"),
                ..bookmark(url)
            })
            .collect()
    }

    pub(super) fn faulty(drawn: &[Drawn]) -> FakePinboard {
        let at = |fault: Fault| {
            let drawn = drawn.iter().zip(URLS);
            let faulty = drawn.filter(|(d, _)| d.faults.contains(&fault));
            faulty.map(|(_, url)| url.to_owned()).collect()
        };
        FakePinboard {
            fail_update_urls: at(Fault::UpdateFails),
            fail_delete_urls: at(Fault::DeleteFails),
            too_long_urls: at(Fault::UpdateTooLong),
            unwritable_urls: at(Fault::NoWriteFits),
            lose_update_answers: at(Fault::UpdateMadeUnanswered),
            lose_delete_answers: at(Fault::DeleteMadeUnanswered),
            retry_move_urls: at(Fault::MoveAnsweredOnRetry),
            saved_meanwhile: saved_meanwhile(drawn),
            ..FakePinboard::default()
        }
    }

    /// `b` as the pass plans it.
    fn plan_of(b: &Bookmark, targets: &[Option<usize>]) -> Option<Bookmark> {
        let at = URLS.iter().position(|url| u(url) == b.url)?;
        targets[at].map(|to| Bookmark {
            url: u(URLS[to]),
            tags: tag_list(&["tidied"]),
            ..b.clone()
        })
    }

    /// The account after a run over `books`, by the writes that landed, and its outcome.
    fn run_drawn(
        pinboard: &FakePinboard,
        books: &[Bookmark],
        scanned: &[Bookmark],
        targets: &[Option<usize>],
    ) -> (Vec<Bookmark>, PassOutcome) {
        let pass = FakePass(|b: &Bookmark| {
            let plan = plan_of(b, targets).ok_or_else(item_error)?;
            Ok(Plan::Bookmark(plan))
        });
        run_pass_over(pinboard, books, scanned, &pass, OnDuplicate::LeaveAlone)
    }

    /// The account after a run of `pass` over `books`, by the writes that landed, and its
    /// outcome.
    pub(super) fn run_pass_over(
        pinboard: &FakePinboard,
        books: &[Bookmark],
        scanned: &[Bookmark],
        pass: &impl CleanupPass,
        on_duplicate: OnDuplicate,
    ) -> (Vec<Bookmark>, PassOutcome) {
        let runtime = tokio::runtime::Builder::new_current_thread();
        let runtime = { runtime }.enable_all().build().unwrap();
        let view = AccountView::new(books.to_vec());
        let store = CleanupStore::new(pinboard, view, WriteMode::Live, on_duplicate);
        let outcome = runtime.block_on(run_pass(&store, scanned, "test", NO_DATING, pass));
        let account = [books, &pinboard.saved_meanwhile].concat();
        let held = replay(&account, &pinboard.ops.borrow());
        // What the run can't know of: a write or a delete without an answer, or someone's own.
        let is_known = |b: &&Bookmark| {
            let url = b.url.as_str();
            !(pinboard.lose_update_answers.contains(url)
                || pinboard.lose_delete_answers.contains(url)
                || pinboard.retry_move_urls.contains(url)
                || pinboard
                    .saved_meanwhile
                    .iter()
                    .any(|saved| saved.url == b.url))
        };
        let titled = |b: &Bookmark| Bookmark {
            title: if b.title.is_empty() {
                b.url.to_string()
            } else {
                b.title.clone()
            },
            ..b.clone()
        };
        let viewed = store.snapshot(|_| true);
        let viewed: Vec<_> = viewed.iter().filter(is_known).map(titled).collect();
        let known: Vec<_> = held.iter().filter(is_known).map(titled).collect();
        assert_eq!(viewed.len(), known.len(), "{viewed:?} {known:?}");
        assert!(
            viewed.iter().all(|b| known.contains(b)),
            "{viewed:?} {known:?}"
        );
        (held, outcome)
    }

    proptest! {
        #![proptest_config(crate::test_support::proptest_config())]

        /// Chains, cycles, notes too long to write, bookmarks other passes own or someone
        /// saves meanwhile, failed lookups, writes and deletes, and those made without an
        /// answer: each bookmark is where it was as it was, or whole where it was to go.
        #[test]
        fn no_bookmark_is_lost_or_written_over(
            drawn in drawn(),
            note_lengths in note_lengths(),
        ) {
            let books = account(&drawn, &note_lengths);
            let targets: Vec<_> = drawn.iter().map(|d| d.target).collect();
            let is_scanned = |b: &Bookmark| {
                drawn.iter().zip(URLS).any(|(d, url)| d.is_scanned && u(url) == b.url)
            };
            let scanned: Vec<_> = books.iter().filter(|b| is_scanned(b)).cloned().collect();
            let pinboard = FakePinboard { trims_notes: true, ..faulty(&drawn) };

            let (held, _) = run_drawn(&pinboard, &books, &scanned, &targets);

            for b in &books {
                let planned = plan_of(b, &targets).filter(|_| scanned.contains(b));
                let moved = planned.as_ref().is_some_and(|planned| held.contains(planned));
                prop_assert!(moved || held.contains(b), "{b:?} is lost: {held:?}");
            }
            for b in &pinboard.saved_meanwhile {
                prop_assert!(held.contains(b), "{b:?} is lost: {held:?}");
            }
            for b in held.iter().filter(|b| !pinboard.saved_meanwhile.contains(b)) {
                let origin = books.iter().find(|own| own.note == b.note).unwrap();
                prop_assert!(
                    b == origin || Some(b) == plan_of(origin, &targets).as_ref(),
                    "{b:?} is neither as it was nor as planned"
                );
            }
        }

        /// A real pass plans nothing more for a bookmark it moved, so here a target is where
        /// its own bookmark stays.
        #[test]
        fn a_second_run_writes_nothing(drawn in drawn()) {
            let books = account(&drawn, &[0; URLS.len()]);
            let settles = |to: usize| if drawn[to].public { to } else { 4 + to % 2 };
            let targets: Vec<_> = (0..URLS.len())
                .map(|at| Some(if at < 4 { settles(at) } else { at }))
                .collect();

            let (held, first) = run_drawn(&FakePinboard::default(), &books, &books, &targets);
            let again = FakePinboard::default();
            let (after, second) = run_drawn(&again, &held, &held, &targets);

            prop_assert_eq!(after, held);
            prop_assert_eq!(again.ops.borrow().len(), 0);
            prop_assert_eq!(second.changed, 0);
            prop_assert_eq!(second.left_alone, first.left_alone);
            prop_assert_eq!(second.refused, 0);
        }
    }
}

/// Merging on, the mode that deletes and writes over bookmarks.
mod merging_duplicates {
    use super::leaving_duplicates_alone::{drawn, faulty, run_pass_over, Drawn, Saved, URLS};
    use super::*;
    use proptest::prelude::*;
    use proptest::sample::select;

    /// The line the pass adds to a note, which one may have already.
    const LINK: &str = "HN Link: https://hn/link1q";
    const FILLER: &str = "ab cd ";

    /// Of a block of a note, what is the bookmark's own.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Own {
        Nothing,
        Start,
        End,
        All,
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Ending {
        LastBlock,
        FirstBlockAgain,
    }

    /// The text of a random bookmark. Every word that ends in `q` is looked for after a run, and
    /// each block ends in one.
    #[derive(Debug, Clone)]
    struct Text {
        is_titled: bool,
        /// Each block by its position in the account's shared ones, and what is added to it.
        blocks: Vec<(usize, Own)>,
        separator: &'static str,
        ending: Ending,
        /// How many bytes over what a write can hold the note is, padded to that.
        over_limit: Option<i32>,
        /// At what percentage of its length the note is stored cut, if it is.
        cut_at: Option<usize>,
        /// Tags besides its own two, which leave the note less room.
        tag_count: usize,
        gets_link: bool,
        read_later: bool,
    }

    fn text() -> impl Strategy<Value = Text> {
        let own = select(vec![Own::Nothing, Own::Start, Own::End, Own::All]);
        let tag_count = prop_oneof![7 => Just(0), 3 => 1..120_usize, 1 => 330..450_usize];
        (
            proptest::bool::weighted(0.8),
            proptest::collection::vec((0..5_usize, own), 0..5),
            select(vec!["\n\n", "\n\n", "\n\n\n", "\r\n\r\n"]),
            prop_oneof![7 => Just(Ending::LastBlock), 3 => Just(Ending::FirstBlockAgain)],
            proptest::option::weighted(0.2, -30..30),
            proptest::option::weighted(0.25, 0..=100_usize),
            tag_count,
            any::<bool>(),
            any::<bool>(),
        )
            .prop_map(
                |(
                    is_titled,
                    blocks,
                    separator,
                    ending,
                    over_limit,
                    cut_at,
                    tag_count,
                    gets_link,
                    read_later,
                )| Text {
                    is_titled,
                    blocks,
                    separator,
                    ending,
                    over_limit,
                    cut_at,
                    tag_count,
                    gets_link,
                    read_later,
                },
            )
    }

    /// The blocks several notes of one account may have, `sizes` long, some of which start
    /// alike.
    fn shared_blocks(sizes: [usize; 4]) -> Vec<String> {
        let starts = ["", "same start ", "same start of it all ", "> "];
        let sized = starts.iter().zip(sizes).enumerate();
        let blocks =
            sized.map(|(n, (start, size))| format!("{start}{}pool{n}q", FILLER.repeat(size)));
        blocks.chain([LINK.to_owned()]).collect()
    }

    /// The blocks of a note, and what follows its padding.
    fn note_of(at: usize, text: &Text, shared: &[String]) -> (String, String) {
        let blocks = text.blocks.iter().enumerate().map(|(n, (block, own))| {
            let (word, block) = (format!("own{at}x{n}q"), &shared[*block]);
            match own {
                Own::Nothing => block.clone(),
                Own::Start => format!("{word} {block}"),
                Own::End => format!("{block} {word}"),
                Own::All => word,
            }
        });
        let blocks: Vec<String> = blocks.collect();
        let again = blocks
            .first()
            .filter(|_| text.ending == Ending::FirstBlockAgain);
        let again = again.map(|block| format!("{}{block}", text.separator));
        (blocks.join(text.separator), again.unwrap_or_default())
    }

    /// The longest `b` may be padded, from 0, with its note still whole when written.
    fn room_left(b: &Bookmark, pinboard: &FakePinboard) -> usize {
        let fits = |padding: usize| {
            let note = format!("{}{}", b.note, "x".repeat(padding));
            pinboard
                .fit(Bookmark {
                    note: note.clone(),
                    ..b.clone()
                })
                .note
                == note
        };
        let (mut fitting, mut too_long) = (0, 8000);
        while too_long - fitting > 1 {
            let middle = usize::midpoint(fitting, too_long);
            if fits(middle) {
                fitting = middle;
            } else {
                too_long = middle;
            }
        }
        fitting
    }

    fn mark(at: usize) -> String {
        format!("mark{at}")
    }

    fn drawn_bookmark(
        at: usize,
        public: bool,
        text: &Text,
        shared: &[String],
        pinboard: &FakePinboard,
    ) -> Bookmark {
        let mut tags = tag_list(&["a", &mark(at)]);
        for n in 0..text.tag_count {
            tags.push(&format!("tag{at}-{n:03}-padding"));
        }
        let (note, again) = note_of(at, text, shared);
        let mut b = Bookmark {
            title: if text.is_titled {
                format!("Title {at}")
            } else {
                String::new()
            },
            note,
            tags,
            timestamp: crate::timefmt::from_unix(1_577_836_800 + i64::try_from(at).unwrap()),
            public,
            read_later: text.read_later,
            ..bookmark(URLS[at])
        };
        if text.over_limit.is_none() {
            b.note.push_str(&again);
        }
        if let Some(over_limit) = text.over_limit {
            let end = format!(" own{at}endq{again}");
            b.note.push_str(&end);
            let padding = i32::try_from(room_left(&b, pinboard)).unwrap() + over_limit;
            b.note.truncate(b.note.len() - end.len());
            b.note
                .push_str(&"x".repeat(usize::try_from(padding).unwrap_or_default()));
            b.note.push_str(&end);
        }
        if let Some(percent) = text.cut_at {
            let stored = pinboard.fit(b.clone()).note;
            let whole = stored.strip_suffix(TRUNCATION_MARKER).unwrap_or(&stored);
            let kept = &whole[..whole.len() * percent / 100];
            b.note = format!("{kept} own{at}cutq{TRUNCATION_MARKER}");
        }
        b
    }

    /// `books` for a message, without the filling of their notes.
    fn shown<'b>(books: impl IntoIterator<Item = &'b Bookmark>) -> String {
        let shown = books.into_iter().map(|b| {
            let note = b.note.replace(FILLER, "").replace("xx", "");
            let tags = b.tags.iter().filter(|tag| !tag.ends_with("-padding"));
            let (length, tags) = (b.note.len(), tags.collect::<Vec<_>>());
            let flags = (b.public, b.read_later);
            format!(
                "\n  {} {:?} {note:?} ({length}) {tags:?} {flags:?}",
                b.url, b.title
            )
        });
        shown.collect()
    }

    fn shown_ops(ops: &[Op]) -> String {
        let shown = ops.iter().map(|op| match op {
            Op::Write(b) => format!("\n  write{}", shown([b])),
            Op::Delete(url) => format!("\n  delete {url}"),
        });
        shown.collect()
    }

    /// The blocks of `note`, whatever ends its lines, less the marks of where it was cut.
    fn blocks(note: &str) -> Vec<String> {
        let note = note.replace("\r\n", "\n").replace(TRUNCATION_MARKER, "");
        let blocks = note.split("\n\n").map(|block| block.trim().to_owned());
        blocks.filter(|block| !block.is_empty()).collect()
    }

    /// Whether `held` has each block that of `owned` only `b` has as often as `b` does. One
    /// another has too may be written once for both.
    fn has_each_copy(held: &Bookmark, b: &Bookmark, owned: &[Bookmark]) -> bool {
        let others = owned.iter().filter(|other| other.url != b.url);
        let others: Vec<String> = others.flat_map(|other| blocks(&other.note)).collect();
        let (held, own) = (blocks(&held.note), blocks(&b.note));
        let copies = |of: &[String], block| of.iter().filter(|held| *held == block).count();
        own.iter()
            .filter(|block| *block != LINK && !others.contains(block))
            .all(|block| copies(&held, block) >= copies(&own, block))
    }

    /// The words of `note` a run may not lose.
    fn words(note: &str) -> HashSet<&str> {
        let words = note.split(|c: char| !c.is_ascii_alphanumeric());
        words.filter(|word| word.ends_with('q')).collect()
    }

    /// Where the bookmark at `URLS[from]` may be: there, or on the way of its moves.
    fn way_from(from: usize, targets: &[Option<usize>]) -> HashSet<Url> {
        let mut way = HashSet::new();
        let mut next = Some(from);
        while let Some(at) = next {
            if !way.insert(u(URLS[at])) {
                break;
            }
            next = targets[at];
        }
        way
    }

    fn slot(url: &Url) -> usize {
        URLS.iter().position(|own| u(own) == *url).unwrap()
    }

    /// Check `held`, what is left of `owned`, the bookmarks the user made, after any number of
    /// runs, however they went.
    fn assert_all_kept(
        owned: &[Bookmark],
        held: &[Bookmark],
        targets: &[Option<usize>],
    ) -> Result<(), TestCaseError> {
        for b in owned {
            let at = slot(&b.url);
            let holders: Vec<&Bookmark> = held.iter().filter(|h| h.tags.has(&mark(at))).collect();
            let wanted = words(&b.note);
            prop_assert!(
                holders.iter().any(|h| words(&h.note).is_superset(&wanted)
                    && has_each_copy(h, b, owned)
                    && b.tags.iter().all(|tag| h.tags.has(tag))),
                "lost:{} now:{}",
                shown([b]),
                shown(holders.iter().copied())
            );
            let way = way_from(at, targets);
            for h in holders {
                prop_assert_eq!(h.public, b.public, "{} now:{}", shown([b]), shown([h]));
                prop_assert!(way.contains(&h.url), "{} is in{}", shown([b]), shown([h]));
            }
        }
        for h in held {
            let of: Vec<_> = owned
                .iter()
                .filter(|b| h.tags.has(&mark(slot(&b.url))))
                .collect();
            let titles: Vec<_> = of
                .iter()
                .map(|b| &b.title)
                .filter(|t| !t.is_empty())
                .collect();
            prop_assert!(
                titles.contains(&&h.title) || (titles.is_empty() && is_no_title(&h.title, &h.url)),
                "none of {titles:?} is the title of{}",
                shown([h])
            );
            if let [b] = of[..] {
                prop_assert!(
                    h.note
                        .starts_with(b.note.strip_suffix(TRUNCATION_MARKER).unwrap_or(&b.note)),
                    "changed:{} now:{}",
                    shown([b]),
                    shown([h])
                );
                prop_assert_eq!(
                    (h.timestamp, h.read_later),
                    (b.timestamp, b.read_later),
                    "of{}",
                    shown([h])
                );
            }
        }
        Ok(())
    }

    /// Check one run by what `before` had at the URLs nothing left.
    fn assert_the_rest_stays(
        before: &[Bookmark],
        after: &[Bookmark],
        is_scanned: impl Fn(usize) -> bool,
        targets: &[Option<usize>],
    ) -> Result<(), TestCaseError> {
        for b in before {
            let at = slot(&b.url);
            if is_scanned(at) && targets[at].is_none() {
                prop_assert!(
                    after.contains(b),
                    "not looked up:{} now:{}",
                    shown([b]),
                    shown(after)
                );
            }
            if is_scanned(at) && targets[at] != Some(at) {
                continue;
            }
            let is_same = |h: &&Bookmark| {
                h.url == b.url
                    && (h.title == b.title || is_no_title(&b.title, &b.url))
                    && (h.timestamp, h.read_later) == (b.timestamp, b.read_later)
                    && b.tags.iter().all(|tag| h.tags.has(tag))
            };
            prop_assert!(
                after.iter().any(|h| is_same(&h)),
                "stays:{} now:{}",
                shown([b]),
                shown(after)
            );
            let is_joined = before.iter().any(|other| {
                let from = slot(&other.url);
                is_scanned(from) && targets[from] == Some(at)
            });
            prop_assert!(
                is_joined || after.contains(b),
                "left:{} now:{}",
                shown([b]),
                shown(after)
            );
        }
        Ok(())
    }

    proptest! {
        #![proptest_config(crate::test_support::proptest_config())]

        /// Duplicates, chains and rings of moves, notes that don't fit together, bookmarks other
        /// passes own or someone saves meanwhile, failed lookups, writes and deletes, and those
        /// made without an answer: all a user wrote in the bookmarks the run read is still in
        /// one bookmark, as public as it was, however often `cleanup` runs.
        ///
        /// In the end it has nothing left to do, which is only asked where no moves form a
        /// ring, about half the accounts. A bookmark saved meanwhile is not safe: one that
        /// moves to its URL is written over it.
        #[test]
        fn a_merge_loses_no_text_and_settles(
            drawn in drawn(),
            texts in proptest::collection::vec(text(), URLS.len()),
            sizes in std::array::from_fn(|_| select(vec![0, 0, 3, 40, 300, 700, 1100])),
        ) {
            let shared = shared_blocks(sizes);
            let mut pinboard = FakePinboard {
                saved_meanwhile: Vec::new(),
                trims_notes: true,
                ..faulty(&drawn)
            };
            let saved = |when: Saved| -> Vec<Bookmark> {
                let chosen = drawn.iter().zip(&texts).enumerate().filter(|(_, (d, _))| d.saved == when);
                chosen
                    .map(|(at, (d, text))| drawn_bookmark(at, d.public, text, &shared, &pinboard))
                    .collect()
            };
            let mut owned = saved(Saved::BeforeTheRun);
            let meanwhile = saved(Saved::Meanwhile);
            pinboard.saved_meanwhile = meanwhile.clone();
            let targets: Vec<_> = drawn.iter().map(|d| d.target).collect();
            let is_scanned = |at: usize| { let one: &Drawn = &drawn[at]; one.is_scanned };
            let pass = FakePass(|b: &Bookmark| {
                let at = slot(&b.url);
                let mut planned = Bookmark {
                    url: u(URLS[targets[at].ok_or_else(item_error)?]),
                    ..b.clone()
                };
                planned.tags.push("tidied");
                if texts[at].gets_link && !b.note.contains(LINK) {
                    if !planned.note.is_empty() {
                        planned.note.push_str("\n\n");
                    }
                    planned.note.push_str(LINK);
                }
                Ok(Plan::Bookmark(planned))
            });
            let run = |pinboard: &FakePinboard, books: &[Bookmark]| {
                let scanned: Vec<_> =
                    books.iter().filter(|b| is_scanned(slot(&b.url))).cloned().collect();
                run_pass_over(pinboard, books, &scanned, &pass, OnDuplicate::Merge)
            };

            let mut books = owned.clone();
            let mut is_settled = false;
            let mut last_ops = Vec::new();
            // With one gone from a ring of URLs, the rest go round it, as no real pass sends them.
            let is_ringed = (0..URLS.len()).any(|at| {
                targets[at] != Some(at)
                    && targets[at].is_some_and(|to| way_from(to, &targets).contains(&u(URLS[at])))
            });
            for round in 0..if is_ringed { 3 } else { 2 + 2 * URLS.len() } {
                let (held, _) = run(&pinboard, &books);
                if round == 0 {
                    for b in &meanwhile {
                        let there = held.iter().find(|h| h.url == b.url);
                        prop_assert!(there.is_some(), "lost:{} now:{}", shown([b]), shown(&held));
                    }
                    owned.extend(meanwhile.iter().filter(|b| held.contains(b)).cloned());
                }
                assert_all_kept(&owned, &held, &targets)?;
                assert_the_rest_stays(&books, &held, is_scanned, &targets)?;
                last_ops = pinboard.ops.take();
                is_settled = round > 1 && last_ops.is_empty();
                if is_settled {
                    break;
                }
                books = held;
                pinboard.saved_meanwhile.clear();
                if round == 1 {
                    pinboard = FakePinboard {
                        trimmer: pinboard.trimmer,
                        ..FakePinboard::trimming()
                    };
                }
            }
            prop_assert!(
                is_settled || is_ringed,
                "still writing:{} in:{}", shown_ops(&last_ops), shown(&books)
            );
        }
    }
}
