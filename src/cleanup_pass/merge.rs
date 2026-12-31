//! How a collision group becomes one record: which member is the incumbent already
//! stored at the target, and the field-merge rules [`run_pass`](super::run_pass) writes.

use url::Url;

use super::Member;
use crate::bookmark::Bookmark;
use crate::tags::Tags;

/// The index in `members` of the *incumbent*, the member already stored at the target. It
/// is the record that stays, as a resident would be: its plan leads, and its reading state
/// and date survive the merge. A group has at most one of the two, since a resident is by
/// definition unplanned, and whether the occupant is inside the pass's slice must not
/// decide whether it is protected.
pub(super) fn incumbent_of(members: &[Member<'_>], target: &Url) -> Option<usize> {
    members
        .iter()
        .position(|member| member.stored.url == *target)
}

/// Field-merge the plans of a collision group, `lead` then `rest`, into one bookmark: tags
/// an ordered, case-sensitive union; the note `lead`'s verbatim plus, of each of the rest in
/// turn, the blank-line blocks it lacks by then; the first non-empty title, which
/// `merge_members` replaces where that is only an address; the earliest timestamp. Privacy
/// never widens: `public` only if every member is, `read_later` if any is.
pub(super) fn merge_bookmarks(lead: &Bookmark, rest: &[&Bookmark]) -> Bookmark {
    let group = || std::iter::once(lead).chain(rest.iter().copied());
    let url = lead.url.clone();

    let mut tags = Tags::default();
    for b in group() {
        tags.push_all(&b.tags);
    }

    // The lead's note is carried byte for byte: its spacing is the user's. Blocks compare
    // trimmed, so re-merging settles even when the base ends in a newline; a group whose
    // old URL is never absorbed re-merges every run. A cut note's fragment matches no
    // block, so its cut blocks come back here, and the driver's fit almost always trims
    // them off again.
    let mut note = lead.note.clone();
    for b in rest {
        // Against the note before `b`, so a block `b` itself repeats, such as a code fence, is
        // kept each time.
        let before = note.clone();
        for block in blocks(&b.note) {
            if holds_block(&before, block) {
                continue;
            }
            if !note.is_empty() {
                note.push_str("\n\n");
            }
            // Untrimmed: its indentation (a Markdown code block) is the user's writing.
            note.push_str(block);
        }
    }

    let title = group()
        .map(|b| b.title.as_str())
        .find(|t| !t.is_empty())
        .unwrap_or_default()
        .to_owned();

    let timestamp = group().filter_map(|b| b.timestamp).min();

    Bookmark {
        url,
        title,
        note,
        tags,
        timestamp,
        public: group().all(|b| b.public),
        read_later: group().any(|b| b.read_later),
    }
}

/// The blocks of `note`, between its blank lines. A browser ends the lines of a note saved
/// in it with a CRLF.
fn blocks(note: &str) -> impl Iterator<Item = &str> {
    note.split("\n\n").flat_map(|part| part.split("\r\n\r\n"))
}

/// `block` as blocks are compared: trimmed, whatever ends its lines.
fn plain(block: &str) -> String {
    block.trim().replace("\r\n", "\n")
}

/// Whether each block of `text` is blank or already a block of `note`, compared as
/// [`merge_bookmarks`] compares them.
pub(super) fn holds_block(note: &str, text: &str) -> bool {
    blocks(text)
        .map(plain)
        .all(|wanted| wanted.is_empty() || blocks(note).any(|held| plain(held) == wanted))
}

/// Whether a cut took a copy of a block that `note` repeats: `held`, what is left of `uncut`,
/// has the block, but less often than both `note` and `uncut` do.
pub(super) fn lost_a_copy(held: &str, uncut: &str, note: &str) -> bool {
    let count = |text: &str, wanted: &str| blocks(text).filter(|b| plain(b) == wanted).count();
    blocks(note)
        .map(plain)
        .filter(|block| !block.is_empty())
        .any(|block| {
            let left = count(held, &block);
            left > 0 && left < count(uncut, &block).min(count(note, &block))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{stored_at, strings, tag_list, url as u};

    fn bookmark(url: &str) -> Bookmark {
        Bookmark {
            title: "Title".into(),
            note: "notes".into(),
            tags: tag_list(&["a", "b"]),
            timestamp: crate::timefmt::from_unix(1_577_836_800), // 2020-01-01T00:00:00Z
            ..stored_at(url)
        }
    }

    #[test]
    fn merge_bookmarks_is_idempotent_for_notes() {
        // Merging is not a one-shot: a group whose old URL can't be absorbed re-merges
        // every run, so feeding a merged note back in must not append the same block
        // again. Whole-string dedup missed this and grew the note without bound.
        let mut resident = bookmark("https://t/");
        resident.note = "R".into();
        let mut mover = bookmark("https://t/");
        mover.note = "M".into();

        let once = merge_bookmarks(&resident, &[&mover]);
        assert_eq!(once.note, "R\n\nM");

        // Second run: the resident now holds the merged note, the mover still holds "M".
        let twice = merge_bookmarks(&once, &[&mover]);
        assert_eq!(twice.note, "R\n\nM", "the note must not grow on re-merge");
    }

    /// A note saved in a browser has CRLF line ends.
    #[test]
    fn merge_bookmarks_takes_a_note_with_other_line_ends_for_the_same() {
        let noted = |note: &str| Bookmark {
            note: note.into(),
            ..bookmark("https://t/")
        };
        for (resident, mover, wanted) in [
            ("R\r\n\r\nM\r\n2", "M\n2", "R\r\n\r\nM\r\n2"),
            ("R\n\nM\n2", "M\r\n2\r\n\r\nN", "R\n\nM\n2\n\nN"),
            ("R", "M\r\n2", "R\n\nM\r\n2"),
        ] {
            let merged = merge_bookmarks(&noted(resident), &[&noted(mover)]);
            assert_eq!(merged.note, wanted);
        }
    }

    #[test]
    fn merge_bookmarks_keeps_a_block_a_note_repeats_but_one_of_each_members() {
        let noted = |note: &str| Bookmark {
            note: note.into(),
            ..bookmark("https://t/")
        };
        for (movers, wanted) in [
            (&["```\n\ncode\n\n```"][..], "R\n\n```\n\ncode\n\n```"),
            (
                &["a\n\n---\n\nb\n\n---\n\nc"],
                "R\n\na\n\n---\n\nb\n\n---\n\nc",
            ),
            (&["```\r\n\r\ncode\r\n\r\n```"], "R\n\n```\n\ncode\n\n```"),
            (&["same\n\nM", "N\n\nsame"], "R\n\nsame\n\nM\n\nN"),
            (&["M\n\nR"], "R\n\nM"),
        ] {
            let movers: Vec<Bookmark> = movers.iter().map(|note| noted(note)).collect();
            let rest: Vec<&Bookmark> = movers.iter().collect();

            let once = merge_bookmarks(&noted("R"), &rest);
            assert_eq!(once.note, wanted);
            let twice = merge_bookmarks(&once, &rest);
            assert_eq!(twice.note, wanted, "the note must not grow on re-merge");
        }
    }

    #[test]
    fn merge_bookmarks_keeps_the_first_note_byte_for_byte() {
        // The first member is the record that stays, so its note is carried verbatim: a
        // hand-written note's own spacing is the user's, not ours to normalize. Splitting
        // it into blocks and rejoining them collapsed a deliberate run of blank lines and
        // dropped its trailing whitespace.
        let mut resident = bookmark("https://t/");
        resident.note = "one\n\n\n\ntwo  ".into();
        let mut mover = bookmark("https://t/");
        mover.note = "three".into();

        let once = merge_bookmarks(&resident, &[&mover]);
        assert_eq!(once.note, "one\n\n\n\ntwo  \n\nthree");

        // And re-merging that unusual shape still has to settle, or the note grows every
        // run for any group whose old URL is never absorbed.
        let twice = merge_bookmarks(&once, &[&mover]);
        assert_eq!(twice.note, once.note, "the note must not grow on re-merge");
    }

    #[test]
    fn merge_bookmarks_keeps_a_later_members_block_verbatim() {
        // Carrying the first member's note byte for byte is only half of it: an absorbed
        // member's blocks are the user's writing too. Comparing them trimmed is what makes
        // re-merging settle, but appending them trimmed dedents a Markdown code block --
        // Pinboard renders notes as markup, so that changes what the note says.
        let mut resident = bookmark("https://t/");
        resident.note = "A".into();
        let mut mover = bookmark("https://t/");
        mover.note = "    let x = 1;\n    let y = 2;".into();

        let once = merge_bookmarks(&resident, &[&mover]);
        assert_eq!(once.note, "A\n\n    let x = 1;\n    let y = 2;");
        let twice = merge_bookmarks(&once, &[&mover]);
        assert_eq!(twice.note, once.note, "the note must not grow on re-merge");
    }

    #[test]
    fn merge_bookmarks_settles_when_a_note_ends_in_a_newline() {
        // A base ending in a newline puts three newlines before the appended block, which
        // splits as a block with a leading newline rather than the block itself. Comparing
        // blocks trimmed is what keeps that from re-appending forever.
        let mut resident = bookmark("https://t/");
        resident.note = "base\n".into();
        let mut mover = bookmark("https://t/");
        mover.note = "extra".into();

        let once = merge_bookmarks(&resident, &[&mover]);
        assert_eq!(once.note, "base\n\n\nextra");
        let twice = merge_bookmarks(&once, &[&mover]);
        assert_eq!(twice.note, once.note, "the note must not grow on re-merge");
    }

    #[test]
    fn merge_bookmarks_tag_union_is_case_sensitive() {
        // Pinboard treats tags case-sensitively, so `Rust` and `rust` are two tags and the
        // union must keep both. Folding them would silently drop one of the user's.
        let mut first = bookmark("https://t/");
        first.tags = tag_list(&["Rust"]);
        let mut second = bookmark("https://t/");
        second.tags = tag_list(&["rust", "Rust"]);

        assert_eq!(
            merge_bookmarks(&first, &[&second]).tags,
            strings(&["Rust", "rust"])
        );
    }

    #[test]
    fn merge_bookmarks_drops_an_empty_planned_tag() {
        let mut first = bookmark("https://t/");
        first.tags = tag_list(&["", "a"]);
        let mut second = bookmark("https://t/");
        second.tags = tag_list(&["b", ""]);

        assert_eq!(
            merge_bookmarks(&first, &[&second]).tags,
            strings(&["a", "b"])
        );
    }

    #[test]
    fn merge_bookmarks_does_not_lead_an_empty_note_with_a_blank_line() {
        // A survivor with no note contributes nothing to lead with, so the first real block
        // must start the note rather than being pushed down by a separator.
        let mut empty = bookmark("https://t/");
        empty.note = String::new();
        let mut has_note = bookmark("https://t/");
        has_note.note = "only note".into();

        assert_eq!(merge_bookmarks(&empty, &[&has_note]).note, "only note");
    }

    #[test]
    fn merge_bookmarks_applies_field_rules() {
        let ts_early = crate::timefmt::from_unix(1_000);
        let ts_late = crate::timefmt::from_unix(2_000);
        let a = Bookmark {
            url: u("https://collide/"),
            title: String::new(),
            note: "from A".into(),
            tags: tag_list(&["x", "shared"]),
            timestamp: ts_late,
            public: false,
            read_later: true,
        };
        let b = Bookmark {
            url: u("https://collide/"),
            title: "Title B".into(),
            note: "from B".into(),
            tags: tag_list(&["shared", "y"]),
            timestamp: ts_early,
            public: true,
            read_later: false,
        };
        let c = Bookmark {
            url: u("https://collide/"),
            title: "Title C".into(),
            // A duplicate of B's note must not be repeated in the join.
            note: "from B".into(),
            tags: tag_list(&["z"]),
            timestamp: None,
            public: false,
            read_later: false,
        };

        let merged = merge_bookmarks(&a, &[&b, &c]);
        assert_eq!(merged.url.as_str(), "https://collide/");
        // Order-preserving, case-sensitive union across the group.
        assert_eq!(merged.tags, vec!["x", "shared", "y", "z"]);
        // Distinct non-empty notes in order, joined by a blank line.
        assert_eq!(merged.note, "from A\n\nfrom B");
        // First non-empty title.
        assert_eq!(merged.title, "Title B");
        // Earliest present timestamp.
        assert_eq!(merged.timestamp, ts_early);
        // Privacy never widens: A is private, so the merge is private though B is public.
        assert!(!merged.public);
        // read_later is the OR across the group: A wants it, so the merge does too.
        assert!(merged.read_later);
    }

    #[test]
    fn merge_bookmarks_passes_a_single_note_through() {
        let a = Bookmark {
            note: "only note".into(),
            ..bookmark("https://collide/")
        };
        let b = Bookmark {
            note: String::new(),
            ..bookmark("https://collide/")
        };
        let merged = merge_bookmarks(&a, &[&b]);
        assert_eq!(merged.note, "only note");
    }

    #[test]
    fn merge_bookmarks_public_absorbing_private_stays_private() {
        // A public member absorbing a private one must not leak the private content as
        // public: privacy is the AND across the group, so one private member wins.
        let public = Bookmark {
            public: true,
            ..bookmark("https://collide/")
        };
        let private = Bookmark {
            public: false,
            ..bookmark("https://collide/")
        };
        assert!(!merge_bookmarks(&public, &[&private]).public);
        // Order-independent: private first is equally private.
        assert!(!merge_bookmarks(&private, &[&public]).public);
    }
}
