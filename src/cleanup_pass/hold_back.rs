//! What is decided before the first write: which plans are held back from their group, and
//! which targets must not be written ([`HoldBacks`]).

use std::collections::HashMap;

use anyhow::Result;
use log::{error, warn};
use url::Url;

use super::merge::incumbent_of;
use super::{
    Groups, Member, PassOutcome, Refusal, emit_preview, is_in_ring, kept_text, lead_of,
    leave_alone, merge_members, moves,
};
use crate::bookmark::{
    Absorption, AccountState, Bookmark, BookmarkStore, OnDuplicate, TooLongToSend, WriteMode,
};
use crate::pinboard::REQUEST_URL;
use crate::preview;

/// The hold-back phases' shared state: the store and the groups' residents they read, the
/// refusals they mark, the preview they add to and how many plans each target lost.
pub(super) struct HoldBacks<'h, 'p, S> {
    pub(super) store: &'h S,
    pub(super) residents: &'h HashMap<&'p Url, Bookmark>,
    pub(super) untouchable: &'h mut HashMap<Url, Refusal>,
    pub(super) mode: WriteMode,
    pub(super) outcome: &'h mut PassOutcome,
    pub(super) held_from: HashMap<Url, usize>,
}

/// What [`HoldBacks::hold_back`] decided besides the groups it left.
pub(super) struct HeldBackPlans {
    /// How many plans each target lost.
    pub(super) from: HashMap<Url, usize>,
    /// See [`GroupWriter::kept`](super::GroupWriter::kept).
    pub(super) kept: HashMap<Url, Url>,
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
    pub(super) async fn hold_back(mut self, groups: &mut Groups<'p>) -> HeldBackPlans {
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
    /// its bookmarks stay ([`write_order`](super::write_order)), as do those that would
    /// merge into one of them. [`propagate_refusals`](super::propagate_refusals) then
    /// keeps those further back in a chain that ends there. Last, since a plan held back
    /// breaks the ring it was in.
    fn refuse_rings(&mut self, groups: &Groups<'p>) {
        let moves = moves(groups);
        for key in groups.keys() {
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
    fn leave_duplicates_alone(&mut self, groups: &mut Groups<'p>) {
        for (key, members) in &mut *groups {
            if self.untouchable.contains_key(*key) {
                continue;
            }
            let resident = self.residents.contains_key(key);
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
    fn hold_back_visibility_mismatches(&mut self, groups: &mut Groups<'p>) {
        let residents = self.residents;
        let mut held_back: Vec<HeldBack> = Vec::new();
        for (key, members) in &mut *groups {
            if self.untouchable.contains_key(*key) {
                continue;
            }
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
    fn lead_with_an_active_mover(&self, groups: &mut Groups<'p>) {
        for members in groups.values_mut() {
            members.sort_by_key(|member| self.store.is_archived(&member.stored.url));
        }
    }

    /// Hold back the members whose merge would delete a bookmark the store must keep
    /// ([`BookmarkStore::absorb_objection`]), marking each one's URL occupied. A record that
    /// stays is the one the others are merged into. Where none does, it can be any member, so
    /// one that lets every other be deleted is looked for, the leading one first; returns
    /// those that aren't the leading one. Settled last, over the members that will merge.
    async fn hold_back_unabsorbable(&mut self, groups: &mut Groups<'p>) -> HashMap<Url, Url> {
        let mut kept_instead = HashMap::new();
        for (key, members) in &mut *groups {
            // Nothing will be written either way.
            if self.store.has_given_up() {
                break;
            }
            if self.untouchable.contains_key(*key) {
                continue;
            }
            let stays = self.residents.contains_key(key) || incumbent_of(members, key).is_some();
            let movers = members.clone();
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
                members.retain(|member| member.stored.url != mover);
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
    /// leads it, adding the others in merge order and keeping each only when, with it,
    /// what the target will hold still has all of the note a lone rewrite of each member
    /// would keep, short of plan text the member doesn't store that the leading plan has
    /// too ([`Merge::would_lose`](super::Merge::would_lose)), and the leading note keeps
    /// all it would keep on its own: other members' tags take room from the note too.
    ///
    /// Absorbing a member deletes it, and another group may write over its URL, so text the
    /// cut lost would be gone either way; a cut leading note loses its tail for good. Built
    /// up one member at a time, so a member that adds nothing is never held back for
    /// another's sake. Before any write, so the fixpoint closes over it and the outcome is
    /// order-free.
    fn hold_back_cut_notes(&mut self, groups: &mut Groups<'p>) {
        let (store, residents) = (self.store, self.residents);
        if !store.cuts_notes() {
            return;
        }
        for (key, members) in &mut *groups {
            if self.untouchable.contains_key(*key) {
                continue;
            }
            let resident = residents.get(key);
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
    /// a note that matters ([`note_cuts`](super::note_cuts)).
    ///
    /// A merge is built up from its lead as in [`Self::hold_back_cut_notes`], holding back
    /// each member whose joining would make it unsendable, so a duplicate can't freeze the
    /// cleanup of the record that stays. A group whose lead can't be sent even alone, or a
    /// lone plan that can't, is emptied, counting one refused write. Settled last, once the
    /// other hold-backs have fixed what each group merges, and before the fixpoint.
    fn hold_back_unwritable(&mut self, groups: &mut Groups<'p>) {
        let (store, residents) = (self.store, self.residents);
        for (key, members) in &mut *groups {
            if self.untouchable.contains_key(*key) {
                continue;
            }
            let resident = residents.get(key);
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
    fn lead_with_a_sendable_mover(&self, groups: &mut Groups<'p>) {
        for (key, members) in &mut *groups {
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
    /// It would cut a note that matters ([`note_cuts`](super::note_cuts)).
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
