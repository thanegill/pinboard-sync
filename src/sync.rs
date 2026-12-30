//! The sync write path: the drafts a destination doesn't hold, written in turn, since
//! Pinboard rate-limits `posts/add`. The caller reads the sources, concurrently. Generic
//! over the ports, for the in-memory fakes.

use std::collections::{HashMap, HashSet};

use log::{debug, error, info, warn};
use time::OffsetDateTime;
use url::Url;

use crate::bookmark::{AddError, AddOutcome, Bookmark, BookmarkStore, WriteMode};
use crate::config::SyncLimit;
use crate::preview::{self, INDENT};
use crate::source::{BookmarkDraft, UrlKey};
use crate::stdout::outln;
use crate::timefmt::DateOpts;

/// The drafts not already among `existing`, by `source`'s [`UrlKey::dedup_key`]. A draft left
/// out only for a bookmark at another URL is logged at debug, so a wrong match can be found.
pub fn filter_new<S: UrlKey>(
    source: &S,
    drafts: Vec<BookmarkDraft>,
    existing: &[Bookmark],
) -> Vec<BookmarkDraft> {
    let mut held: HashMap<_, Vec<&Url>> = HashMap::new();
    for bookmark in existing {
        if let Some(key) = source.dedup_key(&bookmark.url) {
            held.entry(key).or_default().push(&bookmark.url);
        }
    }
    drafts
        .into_iter()
        .filter(|draft| {
            let Some(held_urls) = held.get(&draft.dedup_key) else {
                return true;
            };
            let url = &draft.bookmark.url;
            if let Some(held_url) = held_urls.first().filter(|_| !held_urls.contains(&url)) {
                debug!("not adding {url}: already bookmarked as {held_url}");
            }
            false
        })
        .collect()
}

/// One sync job's resolved settings: how much to read and write, the flags stamped on each
/// new bookmark, and the post-date policy.
#[derive(Debug, Clone, Copy)]
pub struct JobSettings {
    pub limit: SyncLimit,
    /// Set by `--toread` / `toread`.
    pub read_later: bool,
    /// Set by `--public` / `public`.
    pub public: bool,
    pub dates: DateOpts,
}

/// The new drafts for one account, ready to write:
/// - those the destination doesn't hold ([`filter_new`]);
/// - each `dedup_key` once, the first kept as in [`merge_deduped`], so `limit` counts
///   distinct items;
/// - stamped with the account's `read_later`/`public` and its post date, which
///   [`DateOpts::sync_date`] keeps, or clears so the destination dates the bookmark now;
/// - cut to the per-job `limit`, if any, keeping the newest.
///
/// Returned oldest first, so a run cut short leaves the newest unwritten: they sit on the
/// source's first pages, where the next run's caught-up check sees them and pages on down.
/// Newest first, an interrupted backfill would leave page 1 written, and the next run would
/// stop there and never reach the older items.
pub fn prepare_new_drafts<S: UrlKey>(
    source: &S,
    drafts: Vec<BookmarkDraft>,
    existing: &[Bookmark],
    settings: &JobSettings,
    now: OffsetDateTime,
) -> Vec<BookmarkDraft> {
    let mut new = filter_new(source, drafts, existing);
    let mut seen = HashSet::new();
    new.retain(|d| seen.insert(d.dedup_key.clone()));
    for d in &mut new {
        d.bookmark.read_later = settings.read_later;
        d.bookmark.public = settings.public;
        d.bookmark.timestamp = settings.dates.sync_date(d.bookmark.timestamp, now);
    }
    if let Some(limit) = settings.limit.write_cap() {
        new.truncate(limit.get());
    }
    new.reverse();
    new
}

/// Every job's drafts as one batch, in order, keeping the first of each `dedup_key`, as
/// [`filter_new`] matches: two fresh drafts of one item (an article as `http://x` and
/// `https://x`) would otherwise both be written.
pub fn merge_deduped(per_job: Vec<Vec<BookmarkDraft>>) -> Vec<BookmarkDraft> {
    let mut seen = HashSet::new();
    per_job
        .into_iter()
        .flatten()
        .filter(|draft| seen.insert(draft.dedup_key.clone()))
        .collect()
}

#[must_use]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WriteTally {
    pub written: usize,
    pub failed: usize,
    /// Those of `failed` that no later success gave a second try.
    pub tried_once: usize,
    /// Drafts not tried, once the store was taken to be down.
    pub left: usize,
}

/// What came of [`write_in_turn`], the lists being of the drafts' URLs.
#[must_use]
#[derive(Debug, Default)]
pub struct WriteReport {
    pub tally: WriteTally,
    pub written: Vec<Url>,
    /// Those the store turned out to hold already, which it left as they were.
    pub already_there: Vec<Url>,
}

/// How many [`AddError::Service`] failures with no success between them it takes to doubt the
/// store. Going on while it is down would wait out the retries of every draft, and write
/// newer ones above the failed ones, where a later incremental read never gets to them.
const MAX_FAILURES_IN_A_ROW: usize = 3;

/// Whether a later run gets to a bookmark this one failed to write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaterRuns {
    /// It reads everything again.
    ReachAll,
    /// It stops reading a source at the page it is caught up on, which newer bookmarks,
    /// once written, put above this one.
    MayStopAbove,
}

/// Write a sync's `drafts` with [`write_in_turn`].
pub async fn write_drafts<P: BookmarkStore>(
    store: &P,
    drafts: &[BookmarkDraft],
    mode: WriteMode,
) -> WriteTally {
    let report = write_in_turn(store, drafts, mode, LaterRuns::MayStopAbove).await;
    report.tally
}

/// Write `drafts` in turn (the store paces its own calls), or in [`WriteMode::DryRun`] only
/// print them as [`BookmarkStore::fit`] keeps them.
///
/// One the store refuses is logged and counted, and the rest still go. One that fails
/// because the store isn't working waits until the store takes another, and is then tried a
/// second and last time, before newer drafts bury it.
///
/// [`MAX_FAILURES_IN_A_ROW`] can be a store that is down, or that many bookmarks it never
/// takes, which every run meets first. The newest draft tells which: if the store takes it,
/// the writing goes on, else it stops. The newest, since the drafts next in line may be ones
/// it never takes too, and since its page stays unfinished, so a later read still gets past
/// it to the ones left.
pub async fn write_in_turn<P: BookmarkStore>(
    store: &P,
    drafts: &[BookmarkDraft],
    mode: WriteMode,
    later_runs: LaterRuns,
) -> WriteReport {
    if mode.is_dry_run() {
        for draft in drafts {
            preview_draft(&store.fit_new(draft.bookmark.clone()));
        }
        return WriteReport::default();
    }

    let mut writer = Writer {
        store,
        later_runs,
        report: WriteReport::default(),
    };
    let mut untried = drafts.iter().map(|draft| &draft.bookmark);
    let mut waiting = Vec::new();
    let mut failures_in_a_row = 0;
    while let Some(bookmark) = untried.next() {
        match writer.try_first(bookmark, &mut waiting).await {
            Attempt::Written => {
                failures_in_a_row = writer.try_again(&mut waiting).await;
            }
            Attempt::Failed => failures_in_a_row += 1,
            Attempt::Settled => {}
        }
        if failures_in_a_row < MAX_FAILURES_IN_A_ROW {
            continue;
        }
        if !writer.takes_newest(&mut untried, &mut waiting).await {
            break;
        }
        writer.try_again(&mut waiting).await;
        failures_in_a_row = 0;
    }

    let mut report = writer.report;
    let tally = &mut report.tally;
    tally.left = untried.len();
    if tally.left > 0 {
        error!(
            "{MAX_FAILURES_IN_A_ROW} writes failed in a row, and then the newest bookmark's, so \
             {} more were not written",
            tally.left
        );
    }
    for bookmark in waiting {
        tally.failed += 1;
        tally.tried_once += 1;
        error!("{} was not written", bookmark.url);
    }
    report
}

/// How a draft's write went, once it is logged and counted.
enum Attempt {
    Written,
    /// Refused or already saved, which says nothing of whether the store can write: the
    /// linkding client answers the latter from its own read.
    Settled,
    /// The store isn't working, or not for this bookmark.
    Failed,
}

/// Writes to `store`, logging and counting each.
struct Writer<'s, P> {
    store: &'s P,
    later_runs: LaterRuns,
    report: WriteReport,
}

impl<P: BookmarkStore> Writer<'_, P> {
    /// Write `bookmark`, adding it to `waiting` if the store isn't working.
    async fn try_first<'b>(
        &mut self,
        bookmark: &'b Bookmark,
        waiting: &mut Vec<&'b Bookmark>,
    ) -> Attempt {
        match self.store.add(bookmark).await {
            Ok(outcome) => self.record(bookmark, outcome),
            Err(AddError::Refused(e)) => {
                self.record_failure(bookmark, &e);
                Attempt::Settled
            }
            Err(AddError::RefusedForNow(e)) => {
                self.record_buried(bookmark, &e);
                Attempt::Settled
            }
            Err(AddError::Service(e)) => {
                warn!("adding bookmark {}: {e:#}", bookmark.url);
                waiting.push(bookmark);
                Attempt::Failed
            }
        }
    }

    /// Give each of `waiting` its last try, oldest first. Returns how many failed since the
    /// last one written.
    async fn try_again(&mut self, waiting: &mut Vec<&Bookmark>) -> usize {
        let mut failures_in_a_row = 0;
        for bookmark in waiting.drain(..) {
            match self.store.add(bookmark).await {
                Ok(outcome) => {
                    if let Attempt::Written = self.record(bookmark, outcome) {
                        failures_in_a_row = 0;
                    }
                }
                Err(AddError::Refused(e)) => self.record_failure(bookmark, &e),
                Err(AddError::RefusedForNow(e)) => self.record_buried(bookmark, &e),
                Err(AddError::Service(e)) => {
                    self.record_buried(bookmark, &e);
                    failures_in_a_row += 1;
                }
            }
        }
        failures_in_a_row
    }

    /// Whether the store takes the newest of `untried`, going on to the next newest while the
    /// answer doesn't tell.
    async fn takes_newest<'b>(
        &mut self,
        untried: &mut impl DoubleEndedIterator<Item = &'b Bookmark>,
        waiting: &mut Vec<&'b Bookmark>,
    ) -> bool {
        while let Some(bookmark) = untried.next_back() {
            match self.try_first(bookmark, waiting).await {
                Attempt::Written => return true,
                Attempt::Failed => return false,
                Attempt::Settled => {}
            }
        }
        false
    }

    fn record(&mut self, bookmark: &Bookmark, outcome: AddOutcome) -> Attempt {
        let url = &bookmark.url;
        match outcome {
            AddOutcome::Written => {
                self.report.tally.written += 1;
                self.report.written.push(url.clone());
                debug!("added {url}  [{}]", bookmark.tags.joined());
                return Attempt::Written;
            }
            AddOutcome::AlreadyExists => info!("{url} is already saved; left as it is"),
            AddOutcome::Unconfirmed => info!(
                "{url} is saved, by an earlier attempt at this write or since the run began; \
                 left as it is"
            ),
        }
        self.report.already_there.push(url.clone());
        Attempt::Settled
    }

    /// [`Self::record_failure`], for one a later run could write if it got to it.
    fn record_buried(&mut self, bookmark: &Bookmark, error: &anyhow::Error) {
        self.record_failure(bookmark, error);
        if self.later_runs == LaterRuns::MayStopAbove {
            warn!(
                "later runs may not reach {}, but one with `--limit all` will",
                bookmark.url
            );
        }
    }

    fn record_failure(&mut self, bookmark: &Bookmark, error: &anyhow::Error) {
        self.report.tally.failed += 1;
        error!("adding bookmark {}: {error:#}", bookmark.url);
    }
}

/// Print `bookmark` as a dry run shows one it would add.
pub fn preview_draft(bookmark: &Bookmark) {
    outln!("{}", preview::header(&bookmark.url));
    outln!("{INDENT}title: {}", bookmark.title);
    if !bookmark.note.is_empty() {
        outln!("{INDENT}notes: {}", preview::excerpt(&bookmark.note));
    }
    outln!("{INDENT}tags:  {}", preview::tags(&bookmark.tags));
    if let Some(dt) = bookmark.timestamp.and_then(crate::timefmt::to_pinboard_dt) {
        outln!("{INDENT}date:  {dt}");
    }
}

#[cfg(test)]
mod tests;
