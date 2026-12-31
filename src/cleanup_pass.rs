//! The shared `cleanup` driver. Each source describes how to re-shape one bookmark (a
//! [`CleanupPass`]); [`run_pass`] owns the loop common to all of them: plan every
//! bookmark's end-state, group the plans by target URL, and write each group.
//!
//! A lone plan is fitted to what the store would keep ([`BookmarkStore::fit`]), skipped
//! when it would store nothing that writing its stored bookmark back wouldn't, and
//! otherwise written via [`BookmarkStore::apply_update`], deleting the old URL on a
//! rewrite. Plans landing on one URL, with any record already stored there, are
//! field-merged ([`merge_bookmarks`]) into one record, checked and written the same way via
//! [`BookmarkStore::apply_merge`], which deletes the absorbed URLs: Pinboard holds one
//! record per URL. A plan whose note the merged record can't hold whole, or whose tags
//! would cut the note there, is held back and left where it is. A plan that disagrees about
//! visibility with the record staying at its target is refused and left where it is; with
//! no record staying, plans that disagree with each other about `public` are all refused,
//! since a merge never picks a visibility. A bookmark planned to move *away* from a target
//! neither leads that merge nor blocks it. A write the store could never send
//! ([`BookmarkStore::can_write`]) is refused before any write, its members left in place.
//!
//! All of that is only for a store told to merge ([`OnDuplicate`]). Otherwise the record
//! stored at the target stays the only one there, or where none is, the plan that would have
//! led the merge moves alone ([`BookmarkStore::apply_move`]); the others are left as they
//! are, where they are. Nothing is written over either, so that no bookmark is lost,
//! whichever writes fail.
//!
//! A rewrite never deletes an old URL that another plan will write over, so chained rewrites
//! can't clobber each other. Every refusal decided before the first write is closed under
//! [`propagate_refusals`], which makes it order-independent; a write that did not land
//! re-closes it over the groups not yet written, so that is the one case where order shows.
//! Groups are written in [`write_order`], each after the group moving its target's occupant
//! away, so a failed move is protected before anything lands on the record it left behind.
//! A ring of moves, such as a swap, has no such order, so it is refused before any write
//! ([`HoldBacks::refuse_rings`]). The dry-run lines and tallies go into a
//! [`PassOutcome`], and [`PassOutcome::into_result`] decides whether the run failed.

use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, Result};
use log::{debug, error, info, warn};
use time::OffsetDateTime;
use url::Url;

use crate::bookmark::{
    is_no_title, warn_note_cut, Absorption, AccountState, Bookmark, BookmarkStore, OnDuplicate,
    TooLongToSend, WriteMode, WriteOutcome, Written,
};
use crate::pinboard::REQUEST_URL;
use crate::preview;
use crate::source::{Halt, SourceError};
use crate::stdout::outln;
use crate::timefmt::DateOpts;

mod merge;

use merge::{holds_block, incumbent_of, lost_a_copy, merge_bookmarks};

/// What a pass decided about one bookmark. [`Plan::Unchanged`] and [`Plan::Skipped`] both
/// write nothing, but only the first is an answer from the source, so only it shows the
/// source is reachable: that is how the driver tells one dead link from an outage.
#[derive(Debug, PartialEq, Eq)]
#[expect(
    clippy::large_enum_variant,
    reason = "a plan is returned and unpacked at once, never stored as a Plan"
)]
pub enum Plan {
    /// The bookmark's desired end-state; the driver diffs it and writes what changed.
    Bookmark(Bookmark),
    /// The source answered, and nothing about this bookmark needs to change.
    Unchanged,
    /// Not this pass's bookmark (a deep link, a foreign URL): no lookup was made, so it
    /// says nothing about whether the source is up.
    Skipped,
}

#[cfg(test)]
impl Plan {
    /// The planned bookmark, or `None` for the two write-nothing variants.
    pub fn bookmark(self) -> Option<Bookmark> {
        match self {
            Self::Bookmark(bookmark) => Some(bookmark),
            Self::Unchanged | Self::Skipped => None,
        }
    }
}

/// How a source re-shapes one bookmark during `cleanup`.
pub trait CleanupPass {
    /// The end-state for `bookmark` as a [`Plan`]: an answer from the source
    /// ([`Plan::Bookmark`], [`Plan::Unchanged`]) or a bookmark this pass does not handle
    /// ([`Plan::Skipped`]): how the driver tells one dead link from an unreachable source.
    ///
    /// [`SourceError::Other`] is a per-item failure: logged and counted, and the pass goes
    /// on. [`SourceError::Halted`] stops the pass, since every remaining lookup fails too.
    ///
    /// A plan's `timestamp` is only the candidate source date, which the driver resolves
    /// with the pass's [`DateOpts`]; `public`/`read_later` come from the stored bookmark
    /// (for a merge, by [`merge_bookmarks`]'s rules). The driver skips a plan that matches
    /// `bookmark`, so a pass needn't check for changes.
    async fn plan(&self, bookmark: &Bookmark) -> Result<Plan, SourceError>;

    /// The note the tool would write for `bookmark` today, or `None` when the pass can't say:
    /// how a store tells the tool's note from the user's before it converts one
    /// ([`BookmarkStore::may_convert`]). Asked after [`Self::plan`], from what that read.
    async fn own_note(&self, _bookmark: &Bookmark) -> Option<String> {
        None
    }

    /// The line of `planned`'s note without which the rest of the plan would lose something,
    /// so that a bookmark with no room for it is left alone.
    fn needed_line<'n>(&self, _planned: &'n Bookmark) -> Option<&'n str> {
        None
    }
}

/// What one pass did, `plan_failed` (the source not answering) kept apart from
/// `write_failed` (the store refusing a write). `must_use`: [`PassOutcome::into_result`]
/// decides the exit code, so dropping an outcome drops its failures.
#[must_use]
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PassOutcome {
    /// Bookmarks written, or in a dry run that would be.
    pub changed: usize,
    /// In a dry run, the per-bookmark preview lines as printed, less the closing tally, so
    /// tests can assert on what an operator reads before a real run.
    pub preview: Vec<String>,
    /// Rewrites declined, reported though not a failure: a target that must not be written
    /// ([`Refusal`]), or a plan held back over visibility, a cut note or a write too long
    /// to send. It counts abandoned writes, none twice: one per untouchable group, and one
    /// per held-back plan, unless its group is refused whole. A write refused as too long, up
    /// front ([`BookmarkStore::can_write`]) or when sent, adds one besides its held-back
    /// plans.
    pub refused: usize,
    /// Bookmarks left alone since merging is off and another has, or gets, the URL they would
    /// move to. Neither a refusal nor a failure: it is what was asked for.
    pub left_alone: usize,
    /// Bookmarks the source answered for ([`Plan::Bookmark`] or [`Plan::Unchanged`], never
    /// [`Plan::Skipped`]): the evidence that it is reachable.
    pub reached: usize,
    /// Bookmarks whose `plan` failed to read the source.
    pub plan_failed: usize,
    /// Bookmarks not merged since the store didn't say whether that would lose something
    /// ([`BookmarkStore::absorb_objection`]).
    pub unchecked: usize,
    /// Bookmarks whose write to the store failed.
    pub write_failed: usize,
    /// The store failed until it was sent nothing more ([`BookmarkStore::has_given_up`]), so
    /// what was left of the pass is not written.
    pub gave_up: bool,
    /// Set when the source stopped the pass. [`PassOutcome::into_result`] hands it back as
    /// [`SourceError::Halted`], so `cleanup` tells a dead credential from a quota or block.
    pub halted: Option<Halt>,
}

/// Why a rewrite was left in place rather than written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// The target holds a record the pass couldn't read (a failed lookup, or one a halt
    /// stopped it short of), so what is stored there may be stale.
    Unreadable,
    /// The target holds several bookmarks ([`AccountState::is_held_twice`]), and a write there
    /// could reach any of them.
    HeldTwice,
    /// The target and the bookmark there are in a ring of moves ([`HoldBacks::refuse_rings`]).
    InRing,
    /// The target holds a bookmark whose own rewrite was refused, so it never moved. A plan
    /// held back over visibility or a cut note lands here too: its reason is logged where
    /// it was refused, and the next group needs to know only that the URL is still taken.
    OccupiedByRefused,
    /// The target holds a bookmark left alone as a duplicate, or one that couldn't move
    /// because of one.
    LeftAlone,
    /// The target holds a bookmark whose own rewrite *failed*: apart from
    /// [`Refusal::OccupiedByRefused`], since the writes, not the plan, are the problem.
    WriteFailed,
    /// The target holds a bookmark whose own rewrite the store refused as too long
    /// ([`WriteOutcome::TooLong`]), so it is still there.
    TooLong,
    /// The target holds a bookmark whose own rewrite the store declined
    /// ([`WriteOutcome::Declined`]), or that would cut its note, so it is still there.
    Declined,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self {
            Self::Unreadable => "occupied by a bookmark this pass could not read",
            Self::HeldTwice => "occupied by several bookmarks, spelled differently",
            Self::InRing => {
                "it is in a ring of bookmarks that would each move to the next one's URL, and \
                 one failed write there would lose a bookmark"
            }
            Self::OccupiedByRefused => "occupied by a rewrite that was itself refused",
            Self::LeftAlone => "occupied by a bookmark left alone",
            Self::WriteFailed => "occupied by a bookmark whose own rewrite failed",
            Self::TooLong => {
                return write!(
                    f,
                    "occupied by a bookmark whose rewrite is too long for {REQUEST_URL}"
                )
            }
            Self::Declined => "occupied by a bookmark whose own rewrite was not made",
        };
        f.write_str(reason)
    }
}

impl PassOutcome {
    /// The run's verdict. A failed lookup alone is logged and skipped, so one dead URL
    /// can't wedge a scheduled service; a [`Halt`], a failed write, or a majority of failed
    /// lookups (`plan_failed > reached.max(1)`) fails it. So does a store given up on: what
    /// was left was never tried.
    ///
    /// A majority, not every lookup, since permanent per-item conditions arrive as
    /// [`Plan`]s, leaving `plan_failed` to post-retry 5xx, network trouble and unlabelled
    /// throttling. The `max(1)` keeps one failure survivable for a pass of one or two, like
    /// the discussion-link pass. It returns a [`SourceError`], so `cleanup` fires the hook
    /// for a dead credential, and only for that.
    pub fn into_result(self) -> Result<(), SourceError> {
        if let Some(halt) = self.halted {
            // The halt leads, but the message must still carry the other failures: these
            // counts are their only record.
            let mut also = Vec::new();
            if self.plan_failed > 0 {
                also.push(format!("{} lookup(s)", self.plan_failed));
            }
            if self.write_failed > 0 {
                also.push(format!("{} write(s)", self.write_failed));
            }
            if self.unchecked > 0 {
                also.push(format!("checking {} merge(s)", self.unchecked));
            }
            if self.gave_up {
                also.push("the writes after them, not tried".to_owned());
            }
            if also.is_empty() {
                return Err(halt.into());
            }
            let also = also.join(", ");
            return Err(halt
                .map_message(|message| format!("{message} (also failed: {also})"))
                .into());
        }
        let mut failures = Vec::new();
        if self.write_failed > 0 {
            failures.push(format!("{} bookmark(s) failed to write", self.write_failed));
        }
        if self.unchecked > 0 {
            failures.push(format!(
                "{} bookmark(s) could not be checked for a merge",
                self.unchecked
            ));
        }
        if self.gave_up {
            failures.push("the rest were not tried, as the destination stopped working".into());
        }
        if !failures.is_empty() {
            return Err(anyhow!(failures.join(", and ")).into());
        }
        if self.plan_failed > self.reached.max(1) {
            return Err(anyhow!(
                "{} of {} lookup(s) failed — the source looks unreachable",
                self.plan_failed,
                self.plan_failed + self.reached
            )
            .into());
        }
        if self.plan_failed > 0 {
            warn!(
                "{} bookmark(s) skipped after a failed lookup; the rest were cleaned up",
                self.plan_failed
            );
        }
        Ok(())
    }
}

/// Combine two passes' `(name, verdict)`s, each reached on its own so neither vouches for
/// the other. Both failures are reported, the one that doesn't lead after
/// `; and for <name>: `. The first leads unless the second outranks it: a dead credential
/// outranks any other halt, since only the outer variant survives to decide the hook, and
/// any halt an ordinary failure, since why a pass stopped is the headline.
pub fn two_pass_verdict(
    (first_name, first): (&str, Result<(), SourceError>),
    (second_name, second): (&str, Result<(), SourceError>),
) -> Result<(), SourceError> {
    let (first, second) = match (first, second) {
        (Err(first), Err(second)) => (first, second),
        (Err(e), Ok(())) | (Ok(()), Err(e)) => return Err(e),
        (Ok(()), Ok(())) => return Ok(()),
    };
    let rank = |error: &SourceError| match error {
        SourceError::Other(_) => 0,
        SourceError::Halted(Halt::RateLimited(_) | Halt::Blocked(_)) => 1,
        SourceError::Halted(Halt::Reauth(_)) => 2,
    };
    let (lead, other, other_name) = if rank(&second) > rank(&first) {
        (second, first, first_name)
    } else {
        (first, second, second_name)
    };
    let note = |message: String| format!("{message}; and for {other_name}: {other:#}");
    Err(match lead {
        SourceError::Halted(halt) => halt.map_message(note).into(),
        SourceError::Other(error) => SourceError::Other(anyhow!(note(format!("{error:#}")))),
    })
}

/// Run `pass` over `bookmarks`, the source's slice with each URL once, as
/// [`AccountState::snapshot`] gives it; in a dry run, print what would change. `noun` names
/// the source in the log. Never fails outright: every failure, a dead credential included,
/// is tallied into the [`PassOutcome`].
///
/// Residency is asked of `store`, whose view covers the whole account as earlier passes
/// left it: a plan can target a URL outside its filter (an HN story moved to its article),
/// and `cleanup --all` runs three sources on one account.
pub async fn run_pass<S: BookmarkStore + AccountState, C: CleanupPass>(
    store: &S,
    bookmarks: &[Bookmark],
    noun: &str,
    dates: DateOpts,
    pass: &C,
) -> PassOutcome {
    let mode = store.write_mode();
    let dry_prefix = if mode.is_dry_run() { "[dry-run] " } else { "" };
    info!(
        "{dry_prefix}scanning {} {noun} bookmark(s)",
        bookmarks.len()
    );

    if store.has_given_up() {
        return PassOutcome {
            gave_up: true,
            ..PassOutcome::default()
        };
    }
    let mut outcome = PassOutcome::default();
    let mut plans = plan_all(store, bookmarks, dates, pass, &mut outcome).await;
    settle_targets(store, pass, &mut plans).await;
    let Planned {
        pairs,
        mut untouchable,
    } = plans;
    let (first_appearance, mut groups) = group_by_target(&pairs);
    let group_order = write_order(&first_appearance, &groups);
    let residents = residents_of(store, &pairs, &group_order, &untouchable);
    let HeldBackPlans {
        from: held_back,
        kept,
    } = HoldBacks {
        store,
        group_order: &group_order,
        residents: &residents,
        untouchable: &mut untouchable,
        mode,
        outcome: &mut outcome,
        held_from: HashMap::new(),
    }
    .hold_back(&mut groups)
    .await;

    // The URLs a planned write still owns, whose old record a rewrite never deletes. After
    // the hold-backs: an emptied group owns nothing, and keeping its key would leave a
    // bookmark moving away from it at both URLs for good.
    let targets: HashSet<&Url> = group_order
        .iter()
        .filter(|key| groups.get(*key).is_some_and(|members| !members.is_empty()))
        .copied()
        .collect();
    let mut writer = GroupWriter {
        store,
        targets,
        kept,
        mode,
        outcome,
    };

    propagate_refusals(&group_order, &groups, &mut untouchable);

    for key in &group_order {
        if store.has_given_up() {
            break;
        }
        #[expect(
            clippy::expect_used,
            reason = "`group_order` holds each key of `groups` once"
        )]
        let group = groups.remove(*key).expect("key came from group_order");
        // One abandoned write per held-back plan, unless the group is refused whole.
        let held_here = held_back.get(*key).copied().unwrap_or(0);
        // Nothing left to refuse or write; refusing it would count its plans twice. This
        // also guarantees `write_merge` a member to lead.
        if group.is_empty() {
            writer.outcome.refused += held_here;
            continue;
        }
        // Unlike the `targets` delete-guard, this protects a URL no plan may land on.
        if let Some(reason) = untouchable.get(key) {
            writer.skip_group(key, &group, *reason);
            continue;
        }
        // Something else is still there, such as a copy whose delete failed, and a store that
        // has it moved away first would stop at it.
        if let Some(why) = conflict_at(store, key, &group, residents.contains_key(key)) {
            writer.refuse_group(key, &group, &why);
            for member in &group {
                let from = member.stored.url.clone();
                untouchable
                    .entry(from)
                    .or_insert(Refusal::OccupiedByRefused);
            }
            propagate_refusals(&group_order, &groups, &mut untouchable);
            continue;
        }
        writer.outcome.refused += held_here;
        // Pinboard keys on URL, so what is stored at the target joins the group.
        let resident = residents.get(key);
        let stranded = match (resident, &group[..]) {
            (None, [lone]) => writer.write_single(lone.stored, lone.planned).await,
            _ => writer.write_merge(key, &group, resident).await,
        };
        // A failed or refused write left its bookmarks in place, where a later group would
        // overwrite them: protect them and re-close the refusals over the groups left.
        if !stranded.is_empty() {
            for (url, reason) in stranded {
                untouchable.entry(url).or_insert(reason);
            }
            propagate_refusals(&group_order, &groups, &mut untouchable);
        }
    }

    let mut outcome = writer.outcome;
    outcome.gave_up = store.has_given_up();
    summarize(&outcome, mode);
    outcome
}

fn summarize(outcome: &PassOutcome, mode: WriteMode) {
    if mode.is_dry_run() {
        outln!("[dry-run] {} bookmark(s) would change.", outcome.changed);
    } else {
        info!("done: updated {} bookmark(s)", outcome.changed);
    }
    if outcome.left_alone > 0 {
        info!(
            "{} bookmark(s) left alone because of duplicates, each logged above; see \
             `merge_duplicates`",
            outcome.left_alone
        );
    }
    if outcome.refused > 0 {
        warn!(
            "{} rewrite(s) not made, each logged above with why",
            outcome.refused
        );
    }
}

/// Tally, log and preview the bookmark at `url`, which merging would have moved or absorbed.
fn leave_alone(outcome: &mut PassOutcome, mode: WriteMode, url: &Url, why: &str) {
    outcome.left_alone += 1;
    info!("leaving {url} alone: {why}");
    if mode.is_dry_run() {
        let line = preview::detail(format!("(left alone: {why})"));
        emit_preview(&mut outcome.preview, url, [line]);
    }
}

/// One of the plans heading for a target URL, with its stored record. A group holds its
/// members in snapshot order.
#[derive(Clone, Copy)]
struct Member<'p> {
    stored: &'p Bookmark,
    planned: &'p Bookmark,
    cut: &'p LoneCut,
}

/// A bookmark this pass planned: its stored record, and the end-state planned for it.
struct PlannedPair<'b> {
    stored: &'b Bookmark,
    planned: Bookmark,
    cut: LoneCut,
}

/// What a lone rewrite of a bookmark would cut from its note for good, from [`note_cuts`].
#[derive(Default)]
struct LoneCut {
    /// Whether it would cut the stored note, or what is left of one cut before.
    note: bool,
    /// The plan's [`CleanupPass::needed_line`], if it would cut that.
    line: Option<String>,
}

fn has_line(note: &str, wanted: &str) -> bool {
    note.lines().any(|line| line == wanted)
}

/// The plans beside their stored records, and the URLs the pass couldn't read.
struct Planned<'b> {
    pairs: Vec<PlannedPair<'b>>,
    /// Where a lookup failed or a halt stopped short: nothing may be written there. Owned,
    /// since the fixpoint grows it.
    untouchable: HashMap<Url, Refusal>,
}

/// Plan every bookmark, tallying `reached`, `plan_failed` and `halted`, and resolve each
/// plan's date and privacy flags against its stored record.
async fn plan_all<'b, S: BookmarkStore, C: CleanupPass>(
    store: &S,
    bookmarks: &'b [Bookmark],
    dates: DateOpts,
    pass: &C,
    outcome: &mut PassOutcome,
) -> Planned<'b> {
    let now = OffsetDateTime::now_utc().truncate_to_second();
    let mut pairs: Vec<PlannedPair<'_>> = Vec::new();
    let mut untouchable: HashMap<Url, Refusal> = HashMap::new();
    for (index, bookmark) in bookmarks.iter().enumerate() {
        let shown = Bookmark {
            note: store.note_for_sources(bookmark),
            ..bookmark.clone()
        };
        let mut planned = match pass.plan(&shown).await {
            Ok(Plan::Bookmark(p)) => {
                outcome.reached += 1;
                p
            }
            Ok(Plan::Unchanged) => {
                outcome.reached += 1;
                continue;
            }
            Ok(Plan::Skipped) => continue,
            // Every later lookup would fail too: stop, but still write the plans made. A
            // record never looked at must not be written over, so protect this one and
            // every one after it.
            Err(SourceError::Halted(halt)) => {
                outcome.halted = Some(halt);
                #[expect(clippy::indexing_slicing, reason = "`index` is from `enumerate`")]
                untouchable.extend(
                    bookmarks[index..]
                        .iter()
                        .map(|b| (b.url.clone(), Refusal::Unreadable)),
                );
                break;
            }
            // The pass goes on. Its end-state is unknown, so no rewrite may land on it.
            Err(e @ SourceError::Other(_)) => {
                outcome.plan_failed += 1;
                untouchable.insert(bookmark.url.clone(), Refusal::Unreadable);
                error!("looking up bookmark {}: {e:#}", bookmark.url);
                continue;
            }
        };

        let own = if store.may_convert(bookmark) {
            pass.own_note(&shown).await
        } else {
            None
        };
        planned.note = store.planned_note(bookmark, planned.note, own.as_deref());
        planned.timestamp = dates.cleanup_date(planned.timestamp, now, bookmark.timestamp);

        // Cleanup never re-shapes privacy, so a plan can't flip it.
        planned.public = bookmark.public;
        planned.read_later = bookmark.read_later;

        pairs.push(PlannedPair {
            stored: bookmark,
            planned,
            cut: LoneCut::default(),
        });
    }
    Planned { pairs, untouchable }
}

/// Note what each plan, as settled, would lose for good by being written ([`fit_plan`]): the
/// end of the stored note, or the [`CleanupPass::needed_line`]. The note may be whole, as one
/// saved on Pinboard's website, which has no length limit, or cut before. The tool's own
/// ([`CleanupPass::own_note`]) may be cut.
async fn note_cuts<S: BookmarkStore, C: CleanupPass>(
    store: &S,
    pass: &C,
    pairs: &mut [PlannedPair<'_>],
) {
    if !store.cuts_notes() {
        return;
    }
    for pair in pairs {
        let (stored, planned) = (pair.stored, &pair.planned);
        let written = fit_plan(store, Some(stored), planned).note;
        let needed = pass.needed_line(planned);
        let lost = needed.filter(|line| !has_line(&written, line));
        pair.cut.line = lost.map(str::to_owned);
        let kept = kept_text(store, &stored.note);
        if !planned.note.contains(&kept) || written.contains(&kept) {
            continue;
        }
        let own = pass.own_note(stored).await;
        pair.cut.note = !own.is_some_and(|own| own == planned.note || own.starts_with(&kept));
    }
}

/// Settle the URL each plan ends up with, and what depends on it: its tags, whether anything
/// may be written there, and what of its note a write would cut.
async fn settle_targets<S: BookmarkStore + AccountState, C: CleanupPass>(
    store: &S,
    pass: &C,
    plans: &mut Planned<'_>,
) {
    settle_spellings(store, &mut plans.pairs);
    // By the settled URL: a plan only respelling its own is no change.
    for PlannedPair {
        stored, planned, ..
    } in &mut plans.pairs
    {
        if planned.url != stored.url && is_no_title(&planned.title, &stored.url) {
            // The old address would pass for a title a user gave once it is moved again.
            planned.title.clear();
        }
        planned.tags = store.planned_tags(stored, planned).await;
        if store.is_held_twice(&planned.url) {
            let target = planned.url.clone();
            plans.untouchable.insert(target, Refusal::HeldTwice);
        }
    }
    note_cuts(store, pass, &mut plans.pairs).await;
}

/// Give plans whose URLs the store takes for one ([`BookmarkStore::url_identity`]) one
/// spelling, so the rest of the pass can compare URLs as they are: the plan's own when a
/// bookmark is stored under it, else a stored one, the planned bookmark's before another's,
/// else that of the first such plan. So a plan that only respells a URL leaves it.
fn settle_spellings<S: BookmarkStore + AccountState>(store: &S, pairs: &mut [PlannedPair<'_>]) {
    let mut first_planned: HashMap<String, Url> = HashMap::new();
    for PlannedPair {
        stored, planned, ..
    } in pairs
    {
        let held = store.spellings(&planned.url);
        if held.contains(&planned.url) {
            continue;
        }
        let own = held.iter().find(|url| **url == stored.url);
        planned.url = own.or(held.first()).cloned().unwrap_or_else(|| {
            first_planned
                .entry(store.url_identity(&planned.url))
                .or_insert_with(|| planned.url.clone())
                .clone()
        });
    }
}

/// The plans grouped by target URL, with the groups' first-appearance order (and snapshot
/// order within each group).
fn group_by_target<'p>(
    pairs: &'p [PlannedPair<'p>],
) -> (Vec<&'p Url>, HashMap<&'p Url, Vec<Member<'p>>>) {
    let mut group_order: Vec<&Url> = Vec::new();
    let mut groups: HashMap<&Url, Vec<Member<'_>>> = HashMap::new();
    for PlannedPair {
        stored,
        planned,
        cut,
    } in pairs
    {
        let key = &planned.url;
        groups
            .entry(key)
            .or_insert_with(|| {
                group_order.push(key);
                Vec::new()
            })
            .push(Member {
                stored,
                planned,
                cut,
            });
    }
    (group_order, groups)
}

/// The members of the group at `key`, which must be a key of `groups`, as every
/// [`write_order`] key is.
#[expect(
    clippy::expect_used,
    reason = "`group_order` holds only keys of `groups`"
)]
fn members_at<'g, 'p>(
    groups: &'g mut HashMap<&'p Url, Vec<Member<'p>>>,
    key: &Url,
) -> &'g mut Vec<Member<'p>> {
    groups.get_mut(key).expect("key came from group_order")
}

/// The groups in write order: each after the group moving its target's occupant away, so a
/// URL is vacated before a record lands on it, and a failed move leaves its record where
/// [`propagate_refusals`] still protects it. Otherwise first-appearance order, so a dry
/// run's preview is deterministic.
///
/// A ring, such as a swap, has no safe order: one write lands on a record not yet moved,
/// which is lost if a later write in the ring fails or is refused as too long. None is
/// written ([`HoldBacks::refuse_rings`]).
fn write_order<'p>(
    first_appearance: &[&'p Url],
    groups: &HashMap<&'p Url, Vec<Member<'p>>>,
) -> Vec<&'p Url> {
    let leaving_to = moves(first_appearance, groups);
    let mut placed: HashSet<&Url> = HashSet::with_capacity(first_appearance.len());
    let mut order = Vec::with_capacity(first_appearance.len());
    for key in first_appearance {
        let mut chain = Vec::new();
        let mut next = Some(*key);
        while let Some(url) = next {
            if !placed.insert(url) {
                break;
            }
            chain.push(url);
            next = leaving_to.get(url).copied();
        }
        order.extend(chain.into_iter().rev());
    }
    order
}

/// Where each bookmark that is to leave its URL goes, by that URL.
fn moves<'p>(
    group_order: &[&'p Url],
    groups: &HashMap<&'p Url, Vec<Member<'p>>>,
) -> HashMap<&'p Url, &'p Url> {
    group_order
        .iter()
        .flat_map(|key| groups[*key].iter().map(|member| (&member.stored.url, *key)))
        .filter(|(from, to)| from != to)
        .collect()
}

/// Whether following `moves` from `start` leads back to it.
fn is_in_ring(start: &Url, moves: &HashMap<&Url, &Url>) -> bool {
    let mut passed: HashSet<&Url> = HashSet::new();
    let mut next = moves.get(start);
    while let Some(url) = next {
        if *url == start {
            return true;
        }
        if !passed.insert(url) {
            return false;
        }
        next = moves.get(url);
    }
    false
}

/// Whether a write may replace what is still at a URL whose bookmark was moved away. Not with
/// merging off, where the old copy may be all that is left of an edit made meanwhile.
fn may_write_over<S: BookmarkStore + AccountState>(store: &S) -> bool {
    store.overwrites() && store.on_duplicate() == OnDuplicate::Merge
}

/// Why nothing may move to `key`: [`BookmarkStore::conflict_at`], or a bookmark still there
/// that may not be written over ([`may_write_over`]). `None` for a group whose record is there
/// already, a resident or its incumbent.
fn conflict_at<S: BookmarkStore + AccountState>(
    store: &S,
    key: &Url,
    group: &[Member<'_>],
    has_resident: bool,
) -> Option<String> {
    if has_resident || incumbent_of(group, key).is_some() {
        return None;
    }
    let moving: Vec<&Url> = group.iter().map(|member| &member.stored.url).collect();
    store.conflict_at(key, &moving).or_else(|| {
        (!may_write_over(store) && store.resident(key).is_some())
            .then(|| "the bookmark there has not moved away".to_owned())
    })
}

/// Every group's resident, before any write: the live view's record at its target that the
/// pass neither planned nor failed to read. A bookmark is never a resident of its own plan:
/// merging its stored record back in would resurrect what the plan removed. Reading them up
/// front is safe: group keys are distinct, and a write deletes only planned URLs.
fn residents_of<'p, S: AccountState>(
    store: &S,
    pairs: &[PlannedPair<'_>],
    group_order: &[&'p Url],
    untouchable: &HashMap<Url, Refusal>,
) -> HashMap<&'p Url, Bookmark> {
    let planned_originals: HashSet<&Url> = pairs.iter().map(|pair| &pair.stored.url).collect();
    group_order
        .iter()
        .filter(|key| !untouchable.contains_key(**key) && !planned_originals.contains(*key))
        .filter_map(|key| store.resident(key).map(|resident| (*key, resident)))
        .collect()
}

/// The hold-back phases' shared state: the store and the groups' residents they read, the
/// refusals they mark, the preview they add to and how many plans each target lost.
struct HoldBacks<'h, 'p, S> {
    store: &'h S,
    group_order: &'h [&'p Url],
    residents: &'h HashMap<&'p Url, Bookmark>,
    untouchable: &'h mut HashMap<Url, Refusal>,
    mode: WriteMode,
    outcome: &'h mut PassOutcome,
    held_from: HashMap<Url, usize>,
}

/// What [`HoldBacks::hold_back`] decided besides the groups it left.
struct HeldBackPlans {
    /// How many plans each target lost.
    from: HashMap<Url, usize>,
    /// See [`GroupWriter::kept`].
    kept: HashMap<Url, Url>,
}

/// A plan [`HoldBacks::hold_back_visibility_mismatches`] drops from its group.
struct HeldBack<'p> {
    /// The held-back bookmark's stored URL, which it keeps.
    mover: Url,
    target: &'p Url,
    mover_public: bool,
    /// Whether the record staying at `target` is public, or `None` when nothing stays there
    /// and the plans heading for it disagreed with each other.
    staying: Option<bool>,
}

impl<'p, S: BookmarkStore + AccountState> HoldBacks<'_, 'p, S> {
    /// After leading each group with no record staying with a sendable mover where it has
    /// one, runs each hold-back on the groups the last left: with merging off, all that a
    /// merge would delete; then visibility, cut notes, writes that can't be sent, bookmarks
    /// a merge may not delete, and rings of moves.
    async fn hold_back(mut self, groups: &mut HashMap<&'p Url, Vec<Member<'p>>>) -> HeldBackPlans {
        self.lead_with_an_active_mover(groups);
        self.lead_with_a_sendable_mover(groups);
        if self.store.on_duplicate() == OnDuplicate::LeaveAlone {
            self.leave_duplicates_alone(groups);
        }
        self.hold_back_visibility_mismatches(groups);
        self.hold_back_cut_notes(groups);
        self.hold_back_unwritable(groups);
        let kept = self.hold_back_unabsorbable(groups).await;
        self.refuse_rings(groups);
        HeldBackPlans {
            from: self.held_from,
            kept,
        }
    }

    /// Mark every target in a ring of moves, such as a swap, as not to be written, so that
    /// its bookmarks stay ([`write_order`]), as do those that would merge into one of them.
    /// [`propagate_refusals`] then keeps those further back in a chain that ends there. Last,
    /// since a plan held back breaks the ring it was in.
    fn refuse_rings(&mut self, groups: &HashMap<&'p Url, Vec<Member<'p>>>) {
        let moves = moves(self.group_order, groups);
        for key in self.group_order {
            if is_in_ring(key, &moves) {
                self.untouchable
                    .entry((*key).clone())
                    .or_insert(Refusal::InRing);
            }
        }
    }

    /// Drop from each group all that a merge would delete, marking each one's URL occupied:
    /// every mover where a record stays, else all but the one that leads. So no group left
    /// has anything to merge.
    fn leave_duplicates_alone(&mut self, groups: &mut HashMap<&'p Url, Vec<Member<'p>>>) {
        for key in self.group_order {
            if self.untouchable.contains_key(*key) {
                continue;
            }
            let resident = self.residents.contains_key(key);
            let members = members_at(groups, key);
            let lead = lead_of(members, key, resident).map(|at| members.remove(at));
            let why = match lead {
                Some(lead) if lead.stored.url != **key => {
                    format!("{} would move to {key} too", lead.stored.url)
                }
                _ => format!("it is a duplicate of {key}"),
            };
            for mover in std::mem::replace(members, lead.into_iter().collect()) {
                let mover = &mover.stored.url;
                leave_alone(self.outcome, self.mode, mover, &why);
                self.untouchable
                    .entry(mover.clone())
                    .or_insert(Refusal::LeftAlone);
            }
        }
    }

    /// Drop from each group the plans that disagree about visibility with what stays at its
    /// target, marking each one's own URL occupied.
    ///
    /// A merge fuses notes and tags, so a bookmark joins only when it agrees with the
    /// record that stays about who may read it: widening would publish a private note,
    /// narrowing unshare a shared bookmark, and neither is ours to decide.
    ///
    /// Only that bookmark drops out, not its group: blocking the record that stays would
    /// let one mismatched duplicate freeze an unrelated bookmark's cleanup for good. Before
    /// the fixpoint, since a refused mover keeps its URL occupied as a refused group does.
    fn hold_back_visibility_mismatches(&mut self, groups: &mut HashMap<&'p Url, Vec<Member<'p>>>) {
        let residents = self.residents;
        let mut held_back: Vec<HeldBack> = Vec::new();
        for key in self.group_order {
            if self.untouchable.contains_key(*key) {
                continue;
            }
            let members = &groups[key];
            // The record that stays sets the visibility. With none (an empty target, or an
            // occupant moving away) the plans must agree with each other, or none writes: a
            // merge would pick a visibility with nothing to justify it.
            #[expect(clippy::indexing_slicing, reason = "`incumbent_of` returns a position")]
            let staying = residents
                .get(key)
                .map(|resident| resident.public)
                .or_else(|| incumbent_of(members, key).map(|at| members[at].planned.public));
            let agreed = staying.or_else(|| {
                members
                    .first()
                    .map(|member| member.planned.public)
                    .filter(|first| members.iter().all(|m| m.planned.public == *first))
            });
            let members = members_at(groups, key);
            let (kept, refused): (Vec<_>, Vec<_>) = agreed.map_or_else(
                || (Vec::new(), members.clone()),
                |public| {
                    members
                        .iter()
                        .copied()
                        .partition(|member| member.planned.public == public)
                },
            );
            if refused.is_empty() {
                continue;
            }
            held_back.extend(refused.iter().map(|member| HeldBack {
                mover: member.stored.url.clone(),
                target: key,
                mover_public: member.planned.public,
                staying,
            }));
            *members = kept;
        }
        for HeldBack {
            mover,
            target,
            mover_public,
            staying,
        } in held_back
        {
            let describe = |public| if public { "public" } else { "private" };
            let (why, preview_tail) = staying.map_or_else(
                || {
                    (
                        format!(
                            "the bookmarks moving there disagree about whether it should be \
                             public, and nothing is stored at {target} to settle it"
                        ),
                        " with bookmarks that disagree about visibility".to_owned(),
                    )
                },
                |staying| {
                    (
                        format!(
                            "it is {}, but {target} is {}",
                            describe(mover_public),
                            describe(staying)
                        ),
                        format!(", which is {}", describe(staying)),
                    )
                },
            );
            self.hold_back_mover(
                &mover,
                target,
                &why,
                &preview_tail,
                Refusal::OccupiedByRefused,
            );
        }
    }

    /// Put the archived members of each group after the active ones, so an active one leads
    /// where no record stays.
    fn lead_with_an_active_mover(&self, groups: &mut HashMap<&'p Url, Vec<Member<'p>>>) {
        for key in self.group_order {
            members_at(groups, key)
                .sort_by_key(|member| self.store.is_archived(&member.stored.url));
        }
    }

    /// Hold back the members whose merge would delete a bookmark the store must keep
    /// ([`BookmarkStore::absorb_objection`]), marking each one's URL occupied. A record that
    /// stays is the one the others are merged into. Where none does, it can be any member, so
    /// one that lets every other be deleted is looked for, the leading one first; returns
    /// those that aren't the leading one. Settled last, over the members that will merge.
    async fn hold_back_unabsorbable(
        &mut self,
        groups: &mut HashMap<&'p Url, Vec<Member<'p>>>,
    ) -> HashMap<Url, Url> {
        let mut kept_instead = HashMap::new();
        for key in self.group_order {
            // Nothing will be written either way.
            if self.store.has_given_up() {
                break;
            }
            if self.untouchable.contains_key(*key) {
                continue;
            }
            let stays =
                self.residents.contains_key(key) || incumbent_of(&groups[key], key).is_some();
            let members = groups[key].iter();
            let movers: Vec<Member<'p>> = members.copied().collect();
            let candidates = if stays {
                vec![*key]
            } else {
                movers.iter().map(|member| &member.stored.url).collect()
            };
            let mut objections = Vec::new();
            for (index, into) in candidates.into_iter().enumerate() {
                let found = self.objections(&movers, into, key).await;
                if index == 0 {
                    objections = found;
                } else if found.is_empty() {
                    kept_instead.insert((*key).clone(), into.clone());
                    objections.clear();
                }
                if objections.is_empty() {
                    break;
                }
            }
            for (mover, why) in objections {
                match why {
                    Ok(why) => self.hold_back_mover(
                        &mover,
                        key,
                        &why,
                        &format!(": {why}"),
                        Refusal::OccupiedByRefused,
                    ),
                    Err(error) => {
                        self.outcome.unchecked += 1;
                        error!("not merging {mover} into {key}: {error:#}");
                        if self.mode.is_dry_run() {
                            let line = format!("(not merged into {key}: could not check it)");
                            let preview = &mut self.outcome.preview;
                            emit_preview(preview, &mover, [preview::detail(line)]);
                        }
                        self.untouchable
                            .entry(mover.clone())
                            .or_insert(Refusal::WriteFailed);
                    }
                }
                members_at(groups, key).retain(|member| member.stored.url != mover);
            }
        }
        kept_instead
    }

    /// Those of `movers` but `into` that can't be merged into it at `target` and deleted, with
    /// why, or the error that left it open.
    async fn objections(
        &self,
        movers: &[Member<'_>],
        into: &Url,
        target: &Url,
    ) -> Vec<(Url, Result<String>)> {
        let mut objections = Vec::new();
        for Member {
            stored, planned, ..
        } in movers.iter().filter(|mover| mover.stored.url != *into)
        {
            let objection = self
                .store
                .absorb_objection(Absorption {
                    url: &stored.url,
                    note: &planned.note,
                    into,
                    target,
                })
                .await;
            if let Some(why) = objection.transpose() {
                objections.push((stored.url.clone(), why));
            }
        }
        objections
    }

    /// Drop from each merging group the members that would make the merge lose text,
    /// marking each one's own URL occupied. The merge is built up from the record that
    /// leads it, adding the others in merge order and keeping each only when, with it, what
    /// the target will hold still has all of the note a lone rewrite of each member would
    /// keep, short of plan text the member doesn't store that the leading plan has too
    /// ([`Merge::would_lose`]), and the leading note keeps all it would keep on its own:
    /// other members' tags take room from the note too.
    ///
    /// Absorbing a member deletes it, and another group may write over its URL, so text the
    /// cut lost would be gone either way; a cut leading note loses its tail for good. Built
    /// up one member at a time, so a member that adds nothing is never held back for
    /// another's sake. Before any write, so the fixpoint closes over it and the outcome is
    /// order-free.
    fn hold_back_cut_notes(&mut self, groups: &mut HashMap<&'p Url, Vec<Member<'p>>>) {
        let (store, residents) = (self.store, self.residents);
        if !store.cuts_notes() {
            return;
        }
        for key in self.group_order {
            if self.untouchable.contains_key(*key) {
                continue;
            }
            let resident = residents.get(key);
            let members = members_at(groups, key);
            // A lone plan with nothing stored at its target is a rewrite, which loses
            // nothing a rewrite of it alone wouldn't.
            if members.is_empty() || (resident.is_none() && members.len() == 1) {
                continue;
            }
            let lead = lead_of(members, key, resident.is_some());
            #[expect(
                clippy::indexing_slicing,
                reason = "`lead_of` returns a position, or 0 of the non-empty `members`"
            )]
            let mut merging: Vec<Member<'p>> = lead.map(|at| vec![members[at]]).unwrap_or_default();
            let lead_note = kept_text(store, merge_members(store, key, &merging, resident).kept());
            let mut held: Vec<Url> = Vec::new();
            for (at, member) in members.iter().enumerate() {
                if Some(at) == lead {
                    continue;
                }
                merging.push(*member);
                let merge = merge_members(store, key, &merging, resident);
                let (why, preview_tail) = if merge.would_lose(store, member) {
                    (
                        format!(
                            "its note would not all fit in {REQUEST_URL} there, and merging it would \
                             lose the rest"
                        ),
                        format!(", with no room for its note in {REQUEST_URL}"),
                    )
                } else if merging.iter().any(|other| merge.would_lose(store, other))
                    || !kept_text(store, merge.kept()).starts_with(&lead_note)
                {
                    (
                        format!(
                            "merging it would cut the note of a bookmark merging there, to fit \
                             {REQUEST_URL}"
                        ),
                        format!(", cutting a note there to fit {REQUEST_URL}"),
                    )
                } else {
                    continue;
                };
                merging.pop();
                self.hold_back_mover(
                    &member.stored.url,
                    key,
                    &why,
                    &preview_tail,
                    Refusal::OccupiedByRefused,
                );
                held.push(member.stored.url.clone());
            }
            members.retain(|member| !held.contains(&member.stored.url));
        }
    }

    /// Hold back the plans the store could never send ([`BookmarkStore::can_write`]),
    /// marking each one's URL occupied: the store would refuse them anyway, but only after
    /// the writes before them, and unseen by a dry run. With them go the plans that would cut
    /// a note that matters ([`note_cuts`]).
    ///
    /// A merge is built up from its lead as in [`Self::hold_back_cut_notes`], holding back
    /// each member whose joining would make it unsendable, so a duplicate can't freeze the
    /// cleanup of the record that stays. A group whose lead can't be sent even alone, or a
    /// lone plan that can't, is emptied, counting one refused write. Settled last, once the
    /// other hold-backs have fixed what each group merges, and before the fixpoint.
    fn hold_back_unwritable(&mut self, groups: &mut HashMap<&'p Url, Vec<Member<'p>>>) {
        let (store, residents) = (self.store, self.residents);
        for key in self.group_order {
            if self.untouchable.contains_key(*key) {
                continue;
            }
            let resident = residents.get(key);
            let members = members_at(groups, key);
            if members.is_empty() {
                continue;
            }
            let sendable = |merging: &[Member<'p>]| {
                let merge = merge_members(store, key, merging, resident);
                if merge.rewrite {
                    Unwritable::check(store, &merge.fitted)?;
                }
                let cuts_a_note = |member: &Member<'p>| merge.cuts_note_of(store, member);
                if merging.iter().any(cuts_a_note) {
                    return Err(Unwritable::CutsNote);
                }
                Ok(())
            };
            let mut held: Vec<Url> = Vec::new();
            let lead = lead_of(members, key, resident.is_some());
            #[expect(
                clippy::indexing_slicing,
                reason = "`lead_of` returns a position, or 0 of the non-empty `members`"
            )]
            let mut merging: Vec<Member<'p>> = lead.map(|at| vec![members[at]]).unwrap_or_default();
            if let Err(why) = sendable(&merging) {
                self.refuse_unwritable(key, members, &why);
                continue;
            }
            for (at, member) in members.iter().enumerate() {
                if Some(at) == lead {
                    continue;
                }
                merging.push(*member);
                let Err(why) = sendable(&merging) else {
                    continue;
                };
                merging.pop();
                self.hold_back_mover(
                    &member.stored.url,
                    key,
                    &match &why {
                        Unwritable::TooLong(..) => format!("the merge would be {why}"),
                        Unwritable::Refused(why) => format!("the merge can't be stored: {why}"),
                        Unwritable::CutsNote => why.to_string(),
                    },
                    &format!(", {}", why.brief()),
                    why.refusal(),
                );
                held.push(member.stored.url.clone());
            }
            members.retain(|member| !held.contains(&member.stored.url));
        }
    }

    /// Put first, in each group with no record staying, the first mover the store could
    /// send alone, its note uncut ([`Self::hold_back_unwritable`]). The first mover leads,
    /// so an unsendable one would otherwise take the rest down with it, and which did would
    /// depend on snapshot order; behind a sendable lead it may still join. Runs first: the
    /// hold-backs build on a lead.
    fn lead_with_a_sendable_mover(&self, groups: &mut HashMap<&'p Url, Vec<Member<'p>>>) {
        for key in self.group_order {
            let members = members_at(groups, key);
            if self.untouchable.contains_key(*key)
                || self.residents.contains_key(key)
                || members.len() < 2
                || incumbent_of(members, key).is_some()
            {
                continue;
            }
            let sendable_alone = members.iter().position(|member| {
                let alone = merge_members(self.store, key, std::slice::from_ref(member), None);
                !alone.cuts_note_of(self.store, member)
                    && Unwritable::check(self.store, &alone.fitted).is_ok()
            });
            if let Some(at) = sendable_alone {
                #[expect(clippy::indexing_slicing, reason = "`at` is from `position`")]
                members[..=at].rotate_right(1);
            }
        }
    }

    /// Hold `mover` back from its merge at `target` for `why`, counting it against the
    /// target and previewing `preview_tail` after the target's URL, and mark its own URL
    /// occupied for `reason`: it didn't move, so no other rewrite may land there.
    fn hold_back_mover(
        &mut self,
        mover: &Url,
        target: &Url,
        why: &str,
        preview_tail: &str,
        reason: Refusal,
    ) {
        *self.held_from.entry(target.clone()).or_default() += 1;
        warn!("not merging {mover} into {target}: {why}");
        if self.mode.is_dry_run() {
            emit_preview(
                &mut self.outcome.preview,
                mover,
                [preview::detail(format!(
                    "(refused: would merge into {target}{preview_tail})"
                ))],
            );
        }
        self.untouchable.entry(mover.clone()).or_insert(reason);
    }

    /// Log, preview and empty `members`, a group whose leading write to `key` can't be made
    /// (`why`), counting one refused write and marking each member's URL occupied.
    fn refuse_unwritable(&mut self, key: &Url, members: &mut Vec<Member<'_>>, why: &Unwritable) {
        let from: Vec<&str> = members
            .iter()
            .map(|member| member.stored.url.as_str())
            .collect();
        warn!(
            "skipping cleanup write to {key} from {}: {why}",
            from.join(" ")
        );
        if self.mode.is_dry_run() {
            emit_preview(
                &mut self.outcome.preview,
                key,
                [preview::detail(format!("(refused: {})", why.brief()))],
            );
        }
        *self.held_from.entry(key.clone()).or_default() += 1;
        for member in members.drain(..) {
            self.untouchable
                .entry(member.stored.url.clone())
                .or_insert(why.refusal());
        }
    }
}

/// Why [`HoldBacks::hold_back_unwritable`] refuses a write.
enum Unwritable {
    TooLong(TooLongToSend),
    /// The store's own reason ([`BookmarkStore::write_objection`]).
    Refused(String),
    /// It would cut a note that matters ([`note_cuts`]).
    CutsNote,
}

impl Unwritable {
    fn check<S: BookmarkStore>(store: &S, b: &Bookmark) -> Result<(), Self> {
        store.can_write(b).map_err(Self::TooLong)?;
        store
            .write_objection(b)
            .map_or(Ok(()), |why| Err(Self::Refused(why)))
    }

    /// The reason in a preview, short.
    fn brief(&self) -> String {
        match self {
            Self::TooLong(_) => format!("too long for {REQUEST_URL} even with no note"),
            Self::Refused(why) => why.clone(),
            Self::CutsNote => format!("it would cut the end off a note to fit {REQUEST_URL}"),
        }
    }

    const fn refusal(&self) -> Refusal {
        match self {
            Self::TooLong(_) => Refusal::TooLong,
            Self::Refused(_) | Self::CutsNote => Refusal::Declined,
        }
    }
}

impl std::fmt::Display for Unwritable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.brief())?;
        match self {
            Self::TooLong(lengths) => write!(f, " ({lengths})"),
            Self::Refused(_) | Self::CutsNote => Ok(()),
        }
    }
}

/// The index among `members` of the one that leads their merge at `key`: none when a
/// resident leads, else the incumbent, else the first.
fn lead_of(members: &[Member<'_>], key: &Url, resident: bool) -> Option<usize> {
    if resident {
        return None;
    }
    incumbent_of(members, key).or(Some(0))
}

/// What of `note` a store keeps: all of it, or the part before the cut.
fn kept_text<S: BookmarkStore>(store: &S, note: &str) -> String {
    store.kept_of_cut(note).unwrap_or(note).to_owned()
}

/// The writing phase's shared state: the store, the URLs planned writes still own, the
/// write mode and the tally the writes go into.
struct GroupWriter<'s, 'p, S> {
    store: &'s S,
    /// URLs a write's record will live at, so a rewrite never deletes them.
    targets: HashSet<&'p Url>,
    /// By target, the bookmark that lives on in a merge where none is stored yet, if not the
    /// one that leads it.
    kept: HashMap<Url, Url>,
    mode: WriteMode,
    outcome: PassOutcome,
}

impl<S: BookmarkStore + AccountState> GroupWriter<'_, '_, S> {
    /// Tally a write refused as too long.
    fn tally_too_long(&mut self, what: &str) {
        self.outcome.refused += 1;
        warn!("{what}: the write is too long for {REQUEST_URL}");
    }

    /// Tally a write the store declined for `why`, its members stored at `stored`, and return
    /// them as still there.
    fn tally_declined<'u>(
        &mut self,
        what: &str,
        why: &str,
        stored: impl IntoIterator<Item = &'u Url>,
    ) -> Vec<(Url, Refusal)> {
        self.outcome.refused += 1;
        warn!("{what}: {why}");
        let stored = stored.into_iter();
        stored.map(|url| (url.clone(), Refusal::Declined)).collect()
    }

    /// Whether a write that empties `url` deletes the bookmark there: not when another plan's
    /// write will replace it.
    fn deletes(&self, url: &Url) -> bool {
        !(may_write_over(self.store) && self.targets.contains(url))
    }

    /// Tally a group whose target must not be written: one refusal covering its members and
    /// the plans held back from it. If its occupant was left alone, so are its members.
    fn skip_group(&mut self, key: &Url, group: &[Member<'_>], reason: Refusal) {
        if reason != Refusal::LeftAlone {
            self.refuse_group(key, group, reason);
            return;
        }
        let why = format!("it would move to {key}, {reason}");
        for member in group {
            leave_alone(&mut self.outcome, self.mode, &member.stored.url, &why);
        }
    }

    /// Count, log and preview a group whose target must not be written at all.
    fn refuse_group(&mut self, key: &Url, group: &[Member<'_>], reason: impl std::fmt::Display) {
        self.outcome.refused += 1;
        let from: Vec<&str> = group
            .iter()
            .map(|member| member.stored.url.as_str())
            .collect();
        warn!(
            "skipping cleanup write to {key} from {}: {reason}",
            from.join(" ")
        );
        // A refusal is part of what a dry run previews.
        if self.mode.is_dry_run() {
            emit_preview(
                &mut self.outcome.preview,
                key,
                [preview::detail(format!("(refused: {reason})"))],
            );
        }
    }

    /// Write a lone plan with nothing stored at its target, unless it stores nothing new
    /// ([`stores_nothing_new`]), deleting the old URL when it moved and no other plan
    /// targets it. Returns the stored URLs a failed or too-long write left occupied, with
    /// why, for the caller to protect.
    async fn write_single(
        &mut self,
        original: &Bookmark,
        planned: &Bookmark,
    ) -> Vec<(Url, Refusal)> {
        let fitted = fit_plan(self.store, Some(original), planned);
        if stores_nothing_new(self.store, original, &fitted) {
            return Vec::new();
        }
        let changes = original.diff(&fitted);
        warn_if_cut(self.store, planned, &fitted);
        let planned = &fitted;
        let delete_old = planned.url != original.url && self.deletes(&original.url);

        if self.mode.is_dry_run() {
            let moved = self.store.moves_note(original, &planned.note);
            let lines = changes
                .iter()
                .map(|(label, value)| preview::field(label, value))
                .chain(moved.map(moved_line));
            emit_preview(&mut self.outcome.preview, &original.url, lines);
        }

        // Through the store even in a dry run: it withholds the network, and advances the
        // view a later pass previews from.
        let write = if delete_old && !may_write_over(self.store) {
            self.store.apply_move(planned, &original.url).await
        } else {
            let old_url = delete_old.then_some(&original.url);
            self.store.apply_update(planned, old_url).await
        };
        match write {
            WriteOutcome::Declined(why) => {
                let what = format!("not rewriting {}", original.url);
                self.tally_declined(&what, &why, [&original.url])
            }
            WriteOutcome::TargetTaken(why) => {
                leave_alone(&mut self.outcome, self.mode, &original.url, &why);
                vec![(original.url.clone(), Refusal::LeftAlone)]
            }
            WriteOutcome::TooLong => {
                self.tally_too_long(&format!("not rewriting {}", original.url));
                vec![(original.url.clone(), Refusal::TooLong)]
            }
            WriteOutcome::Written(Written {
                delete_error: None, ..
            }) => {
                self.outcome.changed += 1;
                debug!(
                    "updated {} -> {} [{}]",
                    original.url,
                    planned.url,
                    planned.tags.joined()
                );
                Vec::new()
            }
            // Half-applied: the record landed and only the old URL's delete failed.
            WriteOutcome::Written(Written {
                delete_error: Some(e),
                ..
            }) => {
                self.outcome.changed += 1;
                self.outcome.write_failed += 1;
                error!("rewrote {} to {} but: {e:#}", original.url, planned.url);
                Vec::new()
            }
            // The move didn't happen, so the record is still at its old URL.
            WriteOutcome::Failed(e) => {
                self.outcome.write_failed += 1;
                error!("rewriting bookmark {}: {e:#}", original.url);
                vec![(original.url.clone(), Refusal::WriteFailed)]
            }
        }
    }

    /// Field-merge a group, with any record staying at its target, write it and delete the
    /// absorbed URLs, so a later run sees one bookmark and converges. A merge storing
    /// nothing new ([`stores_nothing_new`]) only deletes, and with nothing to absorb is
    /// skipped. Returns the stored URLs a failed or too-long write left occupied, with why.
    async fn write_merge(
        &mut self,
        key: &Url,
        group: &[Member<'_>],
        resident: Option<&Bookmark>,
    ) -> Vec<(Url, Refusal)> {
        let Merge {
            merged,
            fitted,
            rewrite,
            unarchives,
            stored_at_target: stays_at,
            ..
        } = merge_members(self.store, key, group, resident);
        let target = &fitted.url;

        // Never the target or another write's target, whose record that would clobber.
        let mut old_urls: Vec<&Url> = Vec::new();
        for Member { stored, .. } in group {
            if stored.url != *target && self.deletes(&stored.url) {
                old_urls.push(&stored.url);
            }
        }

        if let Some(at) = self
            .kept
            .get(key)
            .and_then(|kept| old_urls.iter().position(|url| *url == kept))
        {
            #[expect(clippy::indexing_slicing, reason = "`at` is from `position`")]
            old_urls[..=at].rotate_right(1);
        }

        // Nothing to write or absorb: returning keeps a converged state from rewriting
        // itself every run.
        if !rewrite && old_urls.is_empty() {
            return Vec::new();
        }
        if rewrite {
            warn_if_cut(self.store, &merged, &fitted);
        }
        let merged = &fitted;

        if self.mode.is_dry_run() {
            let moves_first = stays_at.is_none() && !self.store.overwrites();
            let mut stored = group.iter().map(|member| member.stored);
            let moved = stays_at
                .or_else(|| stored.find(|stored| old_urls.first() == Some(&&stored.url)))
                .and_then(|stays| self.store.moves_note(stays, &merged.note));
            let lines = merge_preview(merged, rewrite, moved, unarchives, &old_urls, moves_first);
            emit_preview(&mut self.outcome.preview, target, lines);
        }

        let done = if rewrite { "merged" } else { "absorbed into" };
        // Always through the store -- see `write_single`.
        let write = if rewrite {
            self.store.apply_merge(merged, &old_urls).await
        } else {
            self.store.apply_absorb(merged, &old_urls).await
        };
        match write {
            WriteOutcome::Declined(why) | WriteOutcome::TargetTaken(why) => {
                let stored = group.iter().map(|member| &member.stored.url);
                self.tally_declined(&format!("not merging into {target}"), &why, stored)
            }
            // Nothing was written or absorbed: every member is still at its URL.
            WriteOutcome::TooLong => {
                self.tally_too_long(&format!("not merging into {target}"));
                group
                    .iter()
                    .map(|member| (member.stored.url.clone(), Refusal::TooLong))
                    .collect()
            }
            WriteOutcome::Written(Written {
                deleted,
                delete_error: None,
            }) => {
                self.outcome.changed += 1;
                let absorbed: Vec<&str> = deleted.iter().map(Url::as_str).collect();
                debug!("{done} {target} <- [{}]", absorbed.join(" "));
                Vec::new()
            }
            // Half-applied: the record is at the target and an absorbed URL survived. Name
            // that, not the merge, or the operator chases a record that is fine.
            WriteOutcome::Written(Written {
                deleted,
                delete_error: Some(e),
            }) => {
                if rewrite || !deleted.is_empty() {
                    self.outcome.changed += 1;
                }
                self.outcome.write_failed += 1;
                let stranded = old_urls.iter().filter(|url| !deleted.contains(url)).count();
                error!("{done} {target} but {stranded} absorbed URL(s) remain: {e:#}");
                Vec::new()
            }
            // Every member, not `old_urls`, which leaves out the URLs other groups target:
            // exactly the ones in danger now.
            WriteOutcome::Failed(e) => {
                self.outcome.write_failed += 1;
                error!("merging into {target}: {e:#}");
                group
                    .iter()
                    .map(|member| (member.stored.url.clone(), Refusal::WriteFailed))
                    .collect()
            }
        }
    }
}

/// The line a dry run shows for a write that moves a note between the store's fields.
fn moved_line([from, to]: [&str; 2]) -> String {
    preview::detail(format!("move the note from {from} to {to}"))
}

/// The lines a dry run shows for a merge. `moved` has the fields for [`moved_line`], and
/// `moves_first` says that the first of `old_urls` is moved to the target, not deleted.
fn merge_preview(
    merged: &Bookmark,
    rewrite: bool,
    moved: Option<[&str; 2]>,
    unarchives: bool,
    old_urls: &[&Url],
    moves_first: bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    if rewrite {
        lines.extend([
            preview::field("title", &merged.title),
            preview::field("notes", preview::note(&merged.note)),
            preview::field("tags", preview::tags(&merged.tags)),
        ]);
        if let Some(date) = merged.timestamp.and_then(crate::timefmt::to_pinboard_dt) {
            lines.push(preview::field("date", date));
        }
        lines.push(preview::field("public", merged.public));
        lines.push(preview::field("toread", merged.read_later));
    }
    lines.extend(moved.map(moved_line));
    if unarchives {
        lines.push(preview::detail("unarchive"));
    }
    lines.extend(old_urls.iter().enumerate().map(|(at, old)| {
        let what = if at == 0 && moves_first {
            "move"
        } else {
            "absorb"
        };
        preview::detail(format!("{what} {old}"))
    }));
    lines
}

/// A collision group merged into the one record its target would hold.
struct Merge<'p> {
    /// The field-merge, before the store's fit.
    merged: Bookmark,
    /// `merged` as the store would keep it: what a rewrite writes.
    fitted: Bookmark,
    /// Whether writing `fitted` stores anything new; if not, the stored record stays.
    rewrite: bool,
    /// Whether the record staying is archived and an active one joins it, which makes the
    /// merged one active.
    unarchives: bool,
    /// The record stored at the target: the resident, or the incumbent's stored record.
    stored_at_target: Option<&'p Bookmark>,
    /// With no record staying, the member whose note the merge starts from: the merge is
    /// fitted against its stored record, as a lone rewrite of it would be.
    base: Option<&'p Url>,
    /// The note of the record that leads the merge: the resident's stored note, or the
    /// incumbent's or base's plan.
    lead_note: String,
    /// The stored record `fitted` was fitted against: the one at the target, or the base's.
    fitted_from: Option<&'p Bookmark>,
}

impl Merge<'_> {
    /// The note the target will hold: the stored one when the merge only absorbs.
    fn kept(&self) -> &str {
        match self.stored_at_target {
            Some(stored) if !self.rewrite => &stored.note,
            _ => &self.fitted.note,
        }
    }

    /// Whether merging `member` would lose text: it leaves its URL, and the target will not
    /// hold all of the note it would keep on its own, as a lone rewrite of it fits it. A
    /// plan longer than any write can store loses only what it could keep.
    fn would_lose<S: BookmarkStore>(&self, store: &S, member: &Member<'_>) -> bool {
        if member.stored.url == self.fitted.url || self.base == Some(&member.stored.url) {
            return false;
        }
        let alone = fit_plan(store, Some(member.stored), member.planned);
        let fitted_from = self.fitted_from.map_or("", |record| record.note.as_str());
        let held = HeldNote {
            kept: self.kept(),
            stored: fitted_from,
            uncut: &self.merged.note,
            carried: &self.lead_note,
        };
        let member = MemberNote {
            stored: &member.stored.note,
            planned: &member.planned.note,
            kept: &alone.note,
        };
        !holds_what_it_keeps(store, &held, &member)
    }

    /// Whether this merge, which `member` is in, would lose what a lone rewrite of it would
    /// cut ([`LoneCut`]). What only the merge would cut is [`Self::would_lose`]'s to
    /// check.
    fn cuts_note_of<S: BookmarkStore>(&self, store: &S, member: &Member<'_>) -> bool {
        let is_written = self.rewrite || member.stored.url != self.fitted.url;
        let cuts_note = member.cut.note && !self.holds_stored_note(store, member);
        let line = member.cut.line.as_ref();
        is_written && (cuts_note || line.is_some_and(|line| !has_line(self.kept(), line)))
    }

    /// Whether the target will hold all of `member`'s stored note, in one piece or, as a
    /// merge may leave it, block by block.
    fn holds_stored_note<S: BookmarkStore>(&self, store: &S, member: &Member<'_>) -> bool {
        let stored = member.stored.note.as_str();
        let fitted_from = self.fitted_from.map_or("", |record| record.note.as_str());
        let held = HeldNote {
            kept: self.kept(),
            stored: fitted_from,
            uncut: &self.merged.note,
            carried: "",
        };
        let member = MemberNote {
            stored,
            planned: &member.planned.note,
            kept: stored,
        };
        self.kept().contains(&kept_text(store, stored))
            || holds_what_it_keeps(store, &held, &member)
    }
}

/// The note a merge's target keeps, for [`holds_what_it_keeps`].
struct HeldNote<'n> {
    kept: &'n str,
    /// The stored note the merge was fitted against.
    stored: &'n str,
    /// The merged note before the store's fit.
    uncut: &'n str,
    /// The note of the record leading the merge.
    carried: &'n str,
}

/// A member's note, for [`holds_what_it_keeps`].
struct MemberNote<'n> {
    stored: &'n str,
    planned: &'n str,
    /// As a lone rewrite of the member would keep it.
    kept: &'n str,
}

/// Whether the target `held` tells of holds what a lone rewrite of `member` would keep of its
/// note: each of its blocks, and for a cut note the start of the block the cut fell in,
/// credited only to that same block, held whole or cut inside it no earlier. The notes each
/// was cut from say which block a cut fell in: `stored` or `uncut` for the target, and
/// `stored` or `planned` for the member. The stored note comes first: a cut text that starts
/// it is its own, since [`fit_plan`] then put it in place of the plan's, which may start the
/// same way but go on in another block.
///
/// A block or fragment that `carried` also has is excused when the member does not store it
/// itself: what a plan adds and the lead's plan adds too is the lead's to keep, while what
/// the member stores is lost with it. The member stores the start of a block, as far as its
/// `kept` has it, that the target does not hold when a block of its stored note the target
/// does not hold starts the same way at the same place, or begins that kept start or begins
/// with it anywhere, or when the block begins with its stored cut: when `kept` starts with
/// the stored note's kept text, only the block in the cut's place, the one it was cut from;
/// otherwise any block.
///
/// Of a block with a copy left there must be as many as both the member's `kept` and `uncut`
/// have ([`lost_a_copy`]): one copy says nothing of another the cut fell in. A block with
/// none left is judged as above.
fn holds_what_it_keeps<S: BookmarkStore>(
    store: &S,
    held: &HeldNote<'_>,
    member: &MemberNote<'_>,
) -> bool {
    if lost_a_copy(&kept_text(store, held.kept), held.uncut, member.kept) {
        return false;
    }
    let carried = Kept::of(store, held.carried, [held.carried, ""]);
    let stored_kept = Kept::of(store, member.stored, [member.stored, ""]);
    let kept = Kept::of(store, member.kept, [member.stored, member.planned]);
    let note_text = store.kept_of_cut(member.kept).unwrap_or(member.kept);
    let held = Kept::of(store, held.kept, [held.stored, held.uncut]);
    let stored_cut_index = store
        .kept_of_cut(member.stored)
        .filter(|stored_text| note_text.starts_with(stored_text))
        .map(|_| stored_kept.whole_count());
    let stores = |block: &str, index: usize, kept_of_block: &str| {
        let start_lost =
            |start: &str| !start.is_empty() && !held.holds_start(&kept, index, block, start);
        #[expect(
            clippy::string_slice,
            reason = "`shared_prefix_len` ends on a char boundary of its first argument"
        )]
        let stored_in_place = stored_kept
            .block_at(index)
            .filter(|own| !held.holds(own))
            .is_some_and(|own| {
                start_lost(kept_of_block[..shared_prefix_len(kept_of_block, own)].trim_end())
            });
        stored_in_place
            || (stored_cut_index.is_none_or(|own| own == index)
                && block.starts_with(stored_kept.cut)
                && start_lost(stored_kept.cut))
            || stored_kept
                .whole_blocks()
                .map(str::trim)
                .filter(|own| !held.holds(own))
                .any(|own| {
                    (kept_of_block.starts_with(own) && start_lost(own))
                        || (own.starts_with(kept_of_block) && start_lost(kept_of_block))
                })
    };
    for (index, raw) in kept.whole_blocks().enumerate() {
        let block = raw.trim();
        if !held.holds(block) && (stores(block, index, block) || !carried.holds(block)) {
            return false;
        }
    }
    if kept.cut.is_empty() {
        return true;
    }
    let index = kept.whole_count();
    let Some(block) = kept.cut_block else {
        // Cut from a note already cut there, so only this start of the block is known.
        // Blocks before it count in any order: a merge appends what its lead lacks.
        return held.starts_like(&kept);
    };
    held.holds_start(&kept, index, block, kept.cut)
        || (!stores(block, index, kept.cut) && carried.holds_start(&kept, index, block, kept.cut))
}

/// The length of the longest common prefix of `a` and `b`, on a char boundary.
fn shared_prefix_len(a: &str, b: &str) -> usize {
    a.char_indices()
        .zip(b.chars())
        .find(|((_, x), y)| x != y)
        .map_or(a.len().min(b.len()), |((at, _), _)| at)
}

/// A note as a store keeps it: its whole blocks, and for a cut note the start of the block
/// the cut fell in (trimmed; empty when the note is whole or the cut fell between blocks),
/// with that block whole when a note it was cut from has it.
struct Kept<'n> {
    whole: &'n str,
    cut: &'n str,
    cut_block: Option<&'n str>,
}

impl<'n> Kept<'n> {
    /// `note` as kept, with `sources`, the notes it may have been cut from, to find its cut
    /// block in. A block of a source that was itself cut there is not known whole.
    fn of<S: BookmarkStore>(store: &S, note: &'n str, sources: [&'n str; 2]) -> Self {
        let Some(kept) = store.kept_of_cut(note) else {
            return Kept {
                whole: note,
                cut: "",
                cut_block: None,
            };
        };
        let (whole, cut) = kept.rsplit_once("\n\n").unwrap_or(("", kept));
        Kept {
            whole,
            cut: cut.trim(),
            cut_block: block_cut_from(kept, sources)
                .filter(|block| store.kept_of_cut(block).is_none()),
        }
    }

    /// Its whole blocks, untrimmed, in order.
    fn whole_blocks(&self) -> impl Iterator<Item = &'n str> {
        (!self.whole.is_empty())
            .then_some(self.whole)
            .into_iter()
            .flat_map(|whole| whole.split("\n\n"))
    }

    /// How many whole blocks it holds.
    fn whole_count(&self) -> usize {
        self.whole_blocks().count()
    }

    /// Its blocks, whole then the cut one, trimmed, in order.
    fn blocks(&self) -> impl Iterator<Item = &'n str> {
        self.whole_blocks()
            .map(str::trim)
            .chain((!self.cut.is_empty()).then_some(self.cut))
    }

    /// Its block at `index`, whole or the cut one, trimmed.
    fn block_at(&self, index: usize) -> Option<&'n str> {
        self.blocks().nth(index)
    }

    /// Whether it starts with `other`'s whole blocks, in any order and as many times each,
    /// then a block that starts with `other`'s cut, blank blocks aside ([`sorted_blocks`]).
    fn starts_like(&self, other: &Kept<'_>) -> bool {
        let own = sorted_blocks(other.whole_blocks());
        let mut blocks = self.blocks().filter(|block| !block.is_empty());
        sorted_blocks(blocks.by_ref().take(own.len())) == own
            && blocks
                .next()
                .is_some_and(|block| block.starts_with(other.cut))
    }

    /// Whether it holds `block` whole.
    fn holds(&self, block: &str) -> bool {
        holds_block(self.whole, block)
    }

    /// Whether it holds `block`, `note`'s block at `index`, up to the end of `fragment`, a
    /// start of it: whole, or cut inside that same block no earlier. Its cut is that same
    /// block when it was cut from it, or, when its own block isn't known whole, when
    /// `block` starts with its cut and its whole blocks are `note`'s before `index`, in any
    /// order and as many times each, blank ones aside ([`sorted_blocks`]).
    fn holds_start(&self, note: &Kept<'_>, index: usize, block: &str, fragment: &str) -> bool {
        if self.holds(block) {
            return true;
        }
        if self.cut.is_empty() || !self.cut.starts_with(fragment) {
            return false;
        }
        if let Some(own) = self.cut_block {
            return own == block;
        }
        block.starts_with(self.cut)
            && sorted_blocks(self.whole_blocks()) == sorted_blocks(note.blocks().take(index))
    }
}

/// `blocks`, trimmed and sorted, less the blank ones, which take no place, as in
/// [`holds_block`]: a merge never appends one, and the lead's may sit anywhere.
fn sorted_blocks<'n>(blocks: impl Iterator<Item = &'n str>) -> Vec<&'n str> {
    let mut blocks: Vec<&str> = blocks
        .map(str::trim)
        .filter(|block| !block.is_empty())
        .collect();
    blocks.sort_unstable();
    blocks
}

/// The whole block of one of `sources` that `kept`, a cut note's kept text, was cut inside:
/// in the first source `kept` starts, the block running from the boundary before the cut.
#[expect(
    clippy::string_slice,
    reason = "`source` starts with `kept`, and `start` follows a `\\n\\n` found in it"
)]
fn block_cut_from<'n>(kept: &str, sources: [&'n str; 2]) -> Option<&'n str> {
    let source = sources
        .into_iter()
        .find(|source| source.starts_with(kept))?;
    let start = source[..kept.len()]
        .rfind("\n\n")
        .map_or(0, |boundary| boundary + 2);
    let block = &source[start..];
    Some(block.split("\n\n").next().unwrap_or(block).trim())
}

/// Merge `members` heading for `key`, with `resident` if one is stored there, and fit the
/// result to what `store` would keep.
fn merge_members<'p, S: BookmarkStore>(
    store: &S,
    key: &Url,
    members: &[Member<'p>],
    resident: Option<&'p Bookmark>,
) -> Merge<'p> {
    // The record that stays leads: the resident, else the member stored here, whose *plan*
    // leads, since merging its stored record back in would resurrect what the plan removed.
    let lifted = resident
        .is_none()
        .then(|| incumbent_of(members, key))
        .flatten();
    #[expect(clippy::indexing_slicing, reason = "`incumbent_of` returns a position")]
    let survivor = resident.or_else(|| lifted.map(|at| members[at].planned));
    let mut movers = members
        .iter()
        .enumerate()
        .filter(|(at, _)| Some(*at) != lifted)
        .map(|(_, member)| member);
    let base = if survivor.is_none() {
        movers.next()
    } else {
        None
    };
    #[expect(
        clippy::expect_used,
        reason = "every caller passes a resident or at least one member"
    )]
    let lead = survivor
        .or(base.map(|member| member.planned))
        .expect("a resident or at least one member");
    let mut rest: Vec<&Bookmark> = movers.map(|member| member.planned).collect();
    // An active bookmark wins over an archived one, even over the one that stays.
    let active = survivor
        .filter(|_| store.is_archived(key))
        .and_then(|_| members.iter().find(|m| !store.is_archived(&m.stored.url)))
        .map(|member| member.planned);
    let survivor = active.or(survivor);
    let lead = active.map_or(lead, |active| {
        rest.retain(|other| !std::ptr::eq(*other, active));
        rest.insert(0, lead);
        active
    });
    // Else the address an untitled one was given would beat the real title of a duplicate.
    let says_nothing = |planned: &Bookmark| {
        let member = members.iter().find(|m| std::ptr::eq(m.planned, planned));
        let url = member.map_or(&planned.url, |member| &member.stored.url);
        is_no_title(&planned.title, url)
    };
    let title = std::iter::once(lead)
        .chain(rest.iter().copied())
        .find(|planned| !says_nothing(planned))
        .unwrap_or(lead)
        .title
        .clone();
    let lead_note = lead.note.clone();
    let mut noted = lead_note.clone();
    let rest: Vec<Bookmark> = rest
        .into_iter()
        .map(|other| {
            let note = store.note_to_merge(&other.note, &noted);
            noted.push_str("\n\n");
            noted.push_str(&note);
            Bookmark {
                note,
                ..other.clone()
            }
        })
        .collect();
    let mut merged = merge_bookmarks(lead, &rest.iter().collect::<Vec<_>>());
    merged.title = title;
    if survivor.is_none() {
        // None is stored at the target to keep its own, but the archived ones still don't
        // decide the date and flag of an active one.
        let active = members
            .iter()
            .filter(|m| !store.is_archived(&m.stored.url))
            .map(|m| m.planned);
        if active.clone().next().is_some() {
            merged.read_later = active.clone().any(|b| b.read_later);
            let earliest = active.filter_map(|b| b.timestamp).min();
            merged.timestamp = earliest.or(merged.timestamp);
        }
    }
    if let Some(survivor) = survivor {
        // The survivor keeps its own flags and date over the merge's rules: cleanup never
        // re-shapes them, and with dating off nothing may re-date a bookmark. `public`
        // already matches every member, so the all()-rule can't change it.
        merged.read_later = survivor.read_later;
        // With no stored date, an undated write would make Pinboard date it now: keep the
        // earliest the merge found.
        merged.timestamp = survivor.timestamp.or(merged.timestamp);
    }
    // The stored record, not the incumbent's plan: what the merge is fitted against.
    #[expect(clippy::indexing_slicing, reason = "`lifted` is from `incumbent_of`")]
    let stored_at_target = resident.or_else(|| lifted.map(|at| members[at].stored));
    let fitted_from = stored_at_target.or(base.map(|member| member.stored));
    let fitted = fit_plan(store, fitted_from, &merged);
    // A merge that stores nothing new only absorbs: rewriting would store nothing, and cut
    // a whole note longer than a write allows.
    let rewrite =
        !stored_at_target.is_some_and(|stored| stores_nothing_new(store, stored, &fitted));
    Merge {
        merged,
        fitted,
        rewrite,
        unarchives: active.is_some(),
        stored_at_target,
        base: base.map(|member| &member.stored.url),
        lead_note,
        fitted_from,
    }
}

/// `planned` as `store` would keep it. When the cut would leave only part of the stored
/// note (a plan appending to a note just under the limit), writing it would shorten the
/// stored note and keep none of the plan's text, so the plan's other fields go over the
/// stored note instead, fitted, whole if it still fits beside them. A note dropped whole,
/// with no room even for the cut marker, counts as such a cut.
fn fit_plan<S: BookmarkStore>(
    store: &S,
    stored: Option<&Bookmark>,
    planned: &Bookmark,
) -> Bookmark {
    let fitted = store.fit(planned.clone());
    let Some(stored) = stored else {
        return fitted;
    };
    let kept = if fitted.note.is_empty() {
        Some("")
    } else {
        store.kept_of_cut(&fitted.note)
    };
    let only_shortens =
        fitted.note != planned.note && kept.is_some_and(|kept| stored.note.starts_with(kept));
    if !only_shortens {
        return fitted;
    }
    debug!(
        "using the stored note of {} in place of the plan's, which would be cut inside it to \
         fit {REQUEST_URL}",
        stored.url
    );
    store.fit(Bookmark {
        note: stored.note.clone(),
        ..planned.clone()
    })
}

/// Whether writing `fitted`, from [`fit_plan`], stores nothing that writing `stored` back
/// wouldn't: an identical plan, a note already stored cut, or a change wholly past the cut,
/// which a write would lose while cutting a whole note for nothing.
fn stores_nothing_new<S: BookmarkStore>(store: &S, stored: &Bookmark, fitted: &Bookmark) -> bool {
    store.fit(stored.clone()).diff(fitted).is_empty()
}

/// Log that `fitted` cuts `planned`'s note or tags: the store, handed them already cut, can't.
fn warn_if_cut<S: BookmarkStore>(store: &S, planned: &Bookmark, fitted: &Bookmark) {
    warn_note_cut(store, &planned.url, &planned.note, &fitted.note);
    store.warn_cut_tags(planned);
}

/// Print one bookmark's dry-run preview, its `[dry-run] <url>` line and then its detail
/// `lines`, and keep it in `kept`.
fn emit_preview(kept: &mut Vec<String>, url: &Url, lines: impl IntoIterator<Item = String>) {
    for line in std::iter::once(preview::header(url)).chain(lines) {
        outln!("{line}");
        kept.push(line);
    }
}

/// Close `untouchable` under "a refused group's members keep their URLs occupied", to a
/// fixpoint, since each refusal can occupy the URL that refuses the next: that makes the
/// result independent of write order.
///
/// Called before any write and after each write that didn't land, which strands its group
/// as a refusal does. Skipping that is worse than no protection: it refuses a group whose
/// own members are then left unprotected, one lost record for several.
fn propagate_refusals(
    group_order: &[&Url],
    groups: &HashMap<&Url, Vec<Member<'_>>>,
    untouchable: &mut HashMap<Url, Refusal>,
) {
    loop {
        let newly_occupied: Vec<(Url, Refusal)> = group_order
            .iter()
            .filter_map(|key| Some((untouchable.get(*key)?, groups.get(*key)?)))
            .flat_map(|(reason, members)| members.iter().map(move |member| (member, *reason)))
            .filter(|(member, _)| !untouchable.contains_key(&member.stored.url))
            .map(|(member, reason)| {
                let reason = if reason == Refusal::LeftAlone {
                    Refusal::LeftAlone
                } else {
                    Refusal::OccupiedByRefused
                };
                (member.stored.url.clone(), reason)
            })
            .collect();
        if newly_occupied.is_empty() {
            break;
        }
        untouchable.extend(newly_occupied);
    }
}

#[cfg(test)]
mod tests;
