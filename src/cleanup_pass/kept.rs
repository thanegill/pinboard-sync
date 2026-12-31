//! Whether the note a merge leaves at its target still holds what a lone rewrite of each
//! member would keep of its own: what [`Merge::would_lose`](super::Merge::would_lose) and
//! [`Merge::holds_stored_note`](super::Merge::holds_stored_note) go by.

use super::kept_text;
use super::merge::{holds_block, lost_a_copy};
use crate::bookmark::BookmarkStore;

/// The note a merge's target keeps, for [`holds_what_it_keeps`].
pub(super) struct HeldNote<'n> {
    pub(super) kept: &'n str,
    /// The stored note the merge was fitted against.
    pub(super) stored: &'n str,
    /// The merged note before the store's fit.
    pub(super) uncut: &'n str,
    /// The note of the record leading the merge.
    pub(super) carried: &'n str,
}

/// A member's note, for [`holds_what_it_keeps`].
pub(super) struct MemberNote<'n> {
    pub(super) stored: &'n str,
    pub(super) planned: &'n str,
    /// As a lone rewrite of the member would keep it.
    pub(super) kept: &'n str,
}

/// Whether the target `held` tells of holds what a lone rewrite of `member` would keep of
/// its note: each of its blocks, and for a cut note the start of the block the cut fell
/// in, credited only to that same block, held whole or cut inside it no earlier. The notes
/// each was cut from say which block a cut fell in: `stored` or `uncut` for the target,
/// and `stored` or `planned` for the member. The stored note comes first: a cut text that
/// starts it is its own, since [`fit_plan`](super::fit_plan) then put it in place of the
/// plan's, which may start the same way but go on in another block.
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
pub(super) fn holds_what_it_keeps<S: BookmarkStore>(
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
