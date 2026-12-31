//! A bookmark's [`Tags`]. An empty tag means disabled, and no tag holds whitespace or a
//! comma: Pinboard splits on whitespace and forbids commas.

use indexmap::IndexSet;
use indexmap::set::Iter;

/// A bookmark's tags, each once, in the order first added, case-sensitive as Pinboard's.
/// Adding skips an empty (disabled) tag. Equality sees order; [`Tags::differs_from`]
/// compares as sets.
#[derive(Debug, Clone, Default)]
pub struct Tags(IndexSet<String>);

impl Tags {
    /// The tags in Pinboard's space-separated tag string.
    pub fn parse(stored: &str) -> Self {
        Self(stored.split_whitespace().map(String::from).collect())
    }

    /// Pinboard's space-separated form, the inverse of [`Tags::parse`].
    pub fn joined(&self) -> String {
        self.0
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Append `tag` unless it is empty or already here. A stored tag is never empty, so an
    /// empty one would make a cleanup plan differ from storage every run.
    pub fn push(&mut self, tag: &str) {
        if !tag.is_empty() {
            self.0.insert(tag.to_owned());
        }
    }

    pub fn push_all<'t>(&mut self, tags: impl IntoIterator<Item = &'t String>) {
        for tag in tags {
            self.push(tag);
        }
    }

    /// Append [`prefixed`]`(prefix, value)`, if there is one.
    pub fn push_prefixed(&mut self, prefix: &str, value: &str) {
        self.0.extend(prefixed(prefix, value));
    }

    pub fn retain(&mut self, keep: impl FnMut(&String) -> bool) {
        self.0.retain(keep);
    }

    /// Sort the tags, for a plan whose order is canonical.
    pub fn sort(&mut self) {
        self.0.sort_unstable();
    }

    pub fn iter(&self) -> Iter<'_, String> {
        self.0.iter()
    }

    /// The tags, in order, as a `Vec`.
    pub fn to_vec(&self) -> Vec<String> {
        self.0.iter().cloned().collect()
    }

    pub fn has(&self, tag: &str) -> bool {
        self.0.contains(tag)
    }

    /// Whether the two hold different tags, whatever their order.
    pub fn differs_from(&self, other: &Self) -> bool {
        self.0 != other.0
    }
}

impl PartialEq for Tags {
    fn eq(&self, other: &Self) -> bool {
        self.0.iter().eq(&other.0)
    }
}

impl Eq for Tags {}

impl<'t> IntoIterator for &'t Tags {
    type Item = &'t String;
    type IntoIter = Iter<'t, String>;

    fn into_iter(self) -> Iter<'t, String> {
        self.0.iter()
    }
}

#[cfg(test)]
impl From<Vec<String>> for Tags {
    fn from(tags: Vec<String>) -> Self {
        Self(tags.into_iter().collect())
    }
}

impl FromIterator<String> for Tags {
    fn from_iter<I: IntoIterator<Item = String>>(tags: I) -> Self {
        Self(tags.into_iter().collect())
    }
}

#[cfg(test)]
impl<T> PartialEq<Vec<T>> for Tags
where
    String: PartialEq<T>,
{
    fn eq(&self, other: &Vec<T>) -> bool {
        self.0.iter().eq(other)
    }
}

#[cfg(test)]
impl<T, const N: usize> PartialEq<[T; N]> for Tags
where
    String: PartialEq<T>,
{
    fn eq(&self, other: &[T; N]) -> bool {
        self.0.iter().eq(other)
    }
}

/// How a store tells tags apart. A cleanup looks for the tags its own sync writes by this, as
/// a store that ignores case can hold them in a spelling it was given first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagCase {
    Exact,
    Ignored,
}

/// What two tags have in common when linkding counts them as one, which goes beyond their
/// case: the micro sign and the Greek mu are one letter to it, and so are both forms of a
/// small sigma. A letter that becomes several in the other case stays as it is, since to
/// linkding a sharp s isn't `ss`, and so does the dotless i, which isn't an `i` there.
pub fn folded(tag: &str) -> String {
    fn only(mut letters: impl Iterator<Item = char>) -> Option<char> {
        letters.next().filter(|_| letters.next().is_none())
    }
    let fold = |letter: char| {
        if letter == '\u{131}' {
            return letter;
        }
        let capital = only(letter.to_uppercase()).unwrap_or(letter);
        only(capital.to_lowercase()).unwrap_or(capital)
    };
    tag.chars().map(fold).collect()
}

impl TagCase {
    /// What two tags that are one to the store have in common.
    fn key(self, tag: &str) -> String {
        match self {
            Self::Exact => tag.to_owned(),
            Self::Ignored => folded(tag),
        }
    }

    pub fn is_same(self, one: &str, other: &str) -> bool {
        self.key(one) == self.key(other)
    }

    pub fn has(self, tags: &Tags, tag: &str) -> bool {
        tags.iter().any(|held| self.is_same(held, tag))
    }

    /// Whether `tag` starts with `prefix`; none starts with an empty (disabled) one.
    pub fn has_prefix(self, tag: &str, prefix: &str) -> bool {
        !prefix.is_empty() && self.key(tag).starts_with(&self.key(prefix))
    }
}

/// `prefix + value`, with each internal run of whitespace and commas in `value`
/// collapsed to `-` (Pinboard tags can't contain either -- the API splits on whitespace,
/// and its docs forbid commas). `None` if `prefix` is empty or `value` is nothing but
/// whitespace and commas.
pub fn prefixed(prefix: &str, value: &str) -> Option<String> {
    let value = crate::htmltext::collapse_whitespace(&value.replace(',', " "), "-");
    (!prefix.is_empty() && !value.is_empty()).then(|| format!("{prefix}{value}"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use proptest::prelude::*;

    use super::*;
    use crate::test_support::strings;

    fn tags(tags: &[&str]) -> Tags {
        strings(tags).into()
    }

    #[test]
    fn joined_keeps_each_tag_once_in_first_seen_order() {
        assert_eq!(tags(&["b", "a", "b", "c", "a"]).joined(), "b a c");
    }

    #[test]
    fn push_prefixed_slugs_internal_whitespace() {
        let mut tags = Tags::default();
        tags.push_prefixed("lang:", "Jupyter Notebook");
        tags.push_prefixed("x:", "  spaced  out ");
        tags.push_prefixed("y:", "   "); // all whitespace -> skipped
        tags.push_prefixed("", "v"); // empty prefix -> skipped
        assert_eq!(tags, ["lang:Jupyter-Notebook", "x:spaced-out"]);
    }

    #[test]
    fn push_prefixed_slugs_commas_like_whitespace() {
        let mut tags = Tags::default();
        tags.push_prefixed("f:", "Help, Question");
        tags.push_prefixed("g:", "a,,b");
        tags.push_prefixed("h:", " , "); // nothing but separators -> skipped
        assert_eq!(tags, ["f:Help-Question", "g:a-b"]);
    }

    #[test]
    fn push_skips_a_disabled_tag() {
        let mut held = Tags::default();
        held.push("reddit");
        held.push("");
        held.push_all(&strings(&["", "x"]));
        assert_eq!(held, ["reddit", "x"]);
    }

    #[test]
    fn push_all_skips_empty_and_duplicate_tags() {
        let mut acc = tags(&["reddit"]);
        // An empty base tag (config `tags = [""]`) must not add a literal "" -- stored
        // tags can never contain one, so it would diff against storage forever.
        acc.push_all(&strings(&["", "reddit", "rust"]));
        assert_eq!(acc, ["reddit", "rust"]);
    }

    #[test]
    fn a_store_that_ignores_case_takes_two_spellings_for_one_tag() {
        use TagCase::{Exact, Ignored};
        let held = tags(&["GitHub-Star", "Lang:Rust"]);
        for (case, is_known) in [(Exact, false), (Ignored, true)] {
            assert_eq!(case.has(&held, "github-star"), is_known);
            assert_eq!(case.has_prefix("Lang:Rust", "lang:"), is_known);
            assert!(case.has(&held, "GitHub-Star"));
            assert!(case.has_prefix("Lang:Rust", "Lang:"));
            assert!(!case.has(&held, "github"));
            assert!(!case.has(&held, ""));
            assert!(!case.has_prefix("a-lang:rust", "lang:"));
            assert!(!case.has_prefix("Lang:Rust", ""));
        }
    }

    /// The pairs are from linkding 1.47.0's own comparison.
    #[test]
    fn a_folded_tag_is_the_same_for_every_spelling_linkding_counts_as_one() {
        for (one, other) in [
            ("\u{b5}-ziq", "\u{3bc}-ziq"),
            ("\u{39c}-ZIQ", "\u{b5}-ziq"),
            ("\u{3bf}\u{3c2}", "\u{3bf}\u{3c3}"),
            ("\u{39f}\u{3a3}", "\u{3bf}\u{3c2}"),
            ("\u{17f}et", "Set"),
            ("\u{3d1}", "\u{398}"),
            ("\u{1e9e}", "\u{df}"),
            ("\u{c9}t\u{e9}", "\u{e9}T\u{c9}"),
        ] {
            assert_eq!(folded(one), folded(other), "{one} {other}");
        }
        for (one, other) in [
            ("stra\u{df}e", "strasse"),
            ("\u{131}", "i"),
            ("\u{130}", "i"),
            ("\u{e9}", "e"),
        ] {
            assert_ne!(folded(one), folded(other), "{one} {other}");
        }
    }

    #[test]
    fn has_matches_a_whole_tag_case_sensitively() {
        let held = tags(&["reddit", "subreddit:rust"]);
        assert!(held.has("reddit"), "{held:?}");
        assert!(!held.has("Reddit"), "{held:?}");
        assert!(!held.has("subreddit"), "{held:?}");
        assert!(!held.has(""), "{held:?}");
    }

    #[test]
    fn differs_from_is_set_based() {
        let differs = |a: &[&str], b: &[&str]| tags(a).differs_from(&tags(b));
        assert!(
            !differs(&["reddit"], &["reddit", "reddit"]),
            "a duplicate on one side"
        );
        assert!(!differs(&["a", "b"], &["b", "a"]), "another order");
        assert!(
            differs(&["reddit"], &["reddit", "rust"]),
            "an extra tag on one side"
        );
        assert!(differs(&["a", "a"], &["a", "b"]), "a different tag");
    }

    #[test]
    fn a_repeated_tag_is_written_once_at_its_first_place() {
        assert_eq!(Tags::parse("a b a").joined(), "a b");
        let mut held = tags(&["b", "a"]);
        held.push("b");
        held.push_all(&strings(&["c", "a"]));
        assert_eq!(held.joined(), "b a c");
    }

    #[test]
    fn parse_holds_a_repeated_tag_once() {
        assert_eq!(Tags::parse("a b a"), ["a", "b"]);
    }

    #[test]
    fn sort_orders_the_written_tags() {
        let mut held = Tags::parse("b c a b");
        held.sort();
        assert_eq!(held.joined(), "a b c");
    }

    #[test]
    fn retain_drops_every_copy_of_a_tag() {
        let mut held = Tags::parse("a b a c");
        held.retain(|tag| tag != "a");
        assert_eq!(held.joined(), "b c");
    }

    #[test]
    fn equality_sees_order() {
        assert_ne!(tags(&["a", "b"]), tags(&["b", "a"]));
        assert_eq!(tags(&["a", "b"]), tags(&["a", "b"]));
    }

    #[test]
    fn parse_and_joined_round_trip_pinboards_tag_string() {
        let parsed = Tags::parse("  reddit  subreddit:rust ");
        assert_eq!(parsed, ["reddit", "subreddit:rust"]);
        assert_eq!(parsed.joined(), "reddit subreddit:rust");
    }

    /// A tag as config or a source supplies it: no whitespace, which Pinboard splits on.
    const TAG: &str = "\\S{1,12}";

    /// A tag from an alphabet small enough that two short lists often hold the same set.
    const SMALL_TAG: &str = "[ab]{1,2}";

    fn as_set(tags: &Tags) -> BTreeSet<&String> {
        tags.iter().collect()
    }

    proptest! {
        #![proptest_config(crate::test_support::proptest_config())]

        #[test]
        fn parse_reads_back_what_joined_wrote(words in prop::collection::vec(TAG, 0..8)) {
            let mut written = Tags::default();
            for word in &words {
                written.push(word);
            }
            prop_assert_eq!(Tags::parse(&written.joined()), written);
        }

        #[test]
        fn joined_is_stable_under_a_parse(stored in any::<String>()) {
            let parsed = Tags::parse(&stored);
            prop_assert_eq!(Tags::parse(&parsed.joined()), parsed);
        }

        #[test]
        fn differs_from_compares_as_sets(
            a in prop::collection::vec(SMALL_TAG, 0..5),
            b in prop::collection::vec(SMALL_TAG, 0..5),
        ) {
            let (a, b) = (Tags::from(a), Tags::from(b));
            let mut sorted = a.clone();
            sorted.sort();
            prop_assert!(!a.differs_from(&a));
            prop_assert!(!a.differs_from(&sorted));
            prop_assert_eq!(a.differs_from(&b), b.differs_from(&a));
            prop_assert_eq!(a.differs_from(&b), as_set(&a) != as_set(&b));
        }

        #[test]
        fn prefixed_makes_one_tag(
            prefix in "[^\\s,]{1,6}",
            value in prop_oneof![any::<String>(), "[\\s,]{1,4}"],
        ) {
            let separator = |c: char| c.is_whitespace() || c == ',';
            let tag = prefixed(&prefix, &value);
            prop_assert_eq!(tag.is_some(), !value.chars().all(separator), "{:?}", value);
            if let Some(tag) = tag {
                prop_assert!(!tag.contains(separator), "{tag:?}");
                prop_assert_eq!(Tags::parse(&tag), [tag.clone()]);
            }
        }
    }
}
