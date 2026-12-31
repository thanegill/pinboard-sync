//! Rewriting, moving and merging the bookmarks linkding holds, each by its id. A move keeps
//! the bookmark, with its page copies and all else it holds, and is never an add and a
//! delete.
//!
//! linkding has no write that depends on what is stored, so a bookmark is read again as the
//! last request before it is changed or deleted, and left alone when it isn't as this run
//! last saw it. What changes in the moment between the two is not seen: an edit to a
//! bookmark just before its PATCH or DELETE, and one to the bookmark another was merged into
//! just before that other's last read, which comes between.
//!
//! linkding itself can save a whole bookmark from an old copy. A page copy does so when it
//! ends, but shows as pending until then, and nothing is merged into its bookmark meanwhile.
//! A refresh of a bookmark's metadata does too, and so does the fetch of its page that ends
//! another program's add. Neither shows anywhere.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, anyhow, bail};
use log::{debug, warn};
use reqwest::header::AUTHORIZATION;
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use time::{Duration, OffsetDateTime};
use tokio::time::Instant;
use url::Url;

use super::{
    ATTEMPTS, Access, ClashKey, LinkdingBookmark, LinkdingClient, Listing, MAX_TAG_CHARS, Page,
    RETRY_DELAY, WHOLE_LISTING, clash_key, fitted_title, id_of, latest_change_among, merge_key,
    page_query,
};
use crate::bookmark::{Absorption, Bookmark, WriteOutcome, Written};
use crate::config::{NoteField, QuoteStyle};
use crate::github::gists::FILES;
use crate::hackernews::HN_LINK;
use crate::htmltext::{has_one_quote_apart, markdown_quote_to_html, quotes_to_markdown};
use crate::http::{answered_a_retry, redact};
use crate::reddit::model::THREAD;
use crate::tags::{Tags, folded};
use crate::timefmt::{parse_rfc3339, to_rfc3339, utc_whole_seconds};

/// A stored bookmark as this run last read or wrote it.
#[derive(Debug, Clone)]
struct Known {
    id: i64,
    /// Its URL, or `None` for one this run can't work on: unparseable, or saved since.
    url: Option<Url>,
    clash_key: ClashKey,
    stored: LinkdingBookmark,
    /// When it last changed. A page copy or a file added to it changes this alone.
    modified: Option<String>,
}

impl Known {
    fn new(id: i64, url: Option<Url>, raw: &Value, stored: LinkdingBookmark) -> Self {
        let modified = raw.get("date_modified").and_then(Value::as_str);
        Self {
            id,
            url,
            clash_key: clash_key(&stored.url),
            stored,
            modified: modified.map(str::to_owned),
        }
    }

    fn is_as(&self, before: &Self) -> bool {
        self.stored == before.stored && self.modified == before.modified
    }
}

/// How [`LinkdingClient`]'s cleanup has fared with linkding, retries included.
#[derive(Debug, Default)]
pub(super) struct Failures {
    /// The reads that failed in a row, and the writes.
    reads: Cell<usize>,
    writes: Cell<usize>,
    /// Whether any write of the run was made.
    has_written: Cell<bool>,
    /// The reads answered only once retried, over the whole run.
    retried_reads: Cell<usize>,
    /// The time spent on requests that failed, over the whole run.
    wasted: Cell<std::time::Duration>,
    token_refused: Cell<bool>,
    /// The questions for automatic tags left unanswered. linkding fetches the page to answer,
    /// so one says little about linkding.
    tag_questions: Cell<usize>,
}

/// After this many reads failed in a row, linkding is taken to be down. After this many
/// writes did, a write is no longer tried more than once, since one linkding never takes
/// looks the same as an outage and others may still go through ([`Failures::allow_a_retry`]).
const FAILURES_IN_A_ROW: usize = 3;
/// After this many writes failed in a row, nothing more is sent.
const WRITE_FAILURES_IN_A_ROW: usize = 10;
/// After this long spent on failed requests, in a row or not, nothing more is sent.
const MAX_WASTED: std::time::Duration = std::time::Duration::from_mins(5);
/// After this many questions for automatic tags went unanswered, no more are asked.
const MAX_TAG_QUESTIONS_FAILED: usize = 3;

impl Failures {
    fn count(kind: &Cell<usize>, failed: bool) {
        kind.set(if failed { kind.get() + 1 } else { 0 });
    }

    fn waste(&self, time: std::time::Duration) {
        self.wasted.set(self.wasted.get() + time);
    }

    fn saw(&self, status: StatusCode) {
        if status == StatusCode::UNAUTHORIZED {
            self.token_refused.set(true);
        }
    }

    /// Whether to try a write again after `attempts`. Once linkding took another and still
    /// answers the read before each, the fault is likely with that one bookmark, and waiting
    /// for each such would use up [`MAX_WASTED`] on every run.
    const fn allow_a_retry(&self, attempts: u32) -> bool {
        attempts < ATTEMPTS && !self.has_written.get() && self.writes.get() < FAILURES_IN_A_ROW
    }

    fn have_ended_it(&self) -> bool {
        self.token_refused.get()
            || self.reads.get() >= FAILURES_IN_A_ROW
            || self.writes.get() >= WRITE_FAILURES_IN_A_ROW
            || self.wasted.get() >= MAX_WASTED
    }
}

/// The bookmarks linkding holds, by [`ClashKey`], under which it can hold several.
#[derive(Default)]
pub struct HeldByUrl(HashMap<ClashKey, Vec<(i64, LinkdingBookmark)>>);

impl HeldByUrl {
    #[cfg(test)]
    pub fn from_stored(stored: impl Iterator<Item = LinkdingBookmark>) -> Self {
        let mut held = Self::default();
        for (id, stored) in (1..).zip(stored) {
            let at = held.0.entry(clash_key(&stored.url)).or_default();
            at.push((id, stored));
        }
        held
    }

    /// The one spelled just as `url`, else the first linkding saved, the one it would
    /// overwrite.
    pub fn get(&self, url: &Url) -> Option<&LinkdingBookmark> {
        let at = self.0.get(&clash_key(url.as_str()))?;
        let is_spelled_so = |(_, held): &&(i64, LinkdingBookmark)| held.url == url.as_str();
        let first = || at.iter().min_by_key(|(id, _)| *id);
        at.iter()
            .find(is_spelled_so)
            .or_else(first)
            .map(|(_, held)| held)
    }
}

/// What the run knows of the bookmarks linkding holds.
#[derive(Default)]
pub(super) struct Records {
    known: Vec<Known>,
    /// Each tag as linkding spells it, by its [`folded`] form.
    tags: HashMap<String, String>,
    /// A time, by linkding's clock, up to which every change is known.
    latest_change: Option<OffsetDateTime>,
}

impl Records {
    pub(super) fn up_to(latest_change: Option<OffsetDateTime>) -> Self {
        Self {
            latest_change,
            ..Self::default()
        }
    }

    /// Take in a bookmark just read, `raw` as linkding sent it, that the run works on when
    /// it has a `url`.
    pub(super) fn read(
        &mut self,
        id: i64,
        url: Option<Url>,
        raw: &Value,
        stored: LinkdingBookmark,
    ) {
        self.saw_tags(&stored);
        self.known.push(Known::new(id, url, raw, stored));
    }

    fn saw_tags(&mut self, stored: &LinkdingBookmark) {
        for tag in &stored.tag_names {
            self.tags.insert(folded(tag), tag.clone());
        }
    }

    /// The bookmark stored at `url`, if this run read exactly one there.
    fn only_at(&self, url: &Url) -> Option<&Known> {
        let mut at = self.known.iter().filter(|k| k.url.as_ref() == Some(url));
        at.next().filter(|_| at.next().is_none())
    }

    /// [`Self::only_at`], else why there isn't one to work on.
    fn at(&self, url: &Url) -> Result<&Known, String> {
        self.only_at(url).ok_or_else(|| {
            format!("linkding holds several bookmarks at {url}, or none this run read")
        })
    }

    fn by_id(&mut self, id: i64) -> Option<&mut Known> {
        self.known.iter_mut().find(|known| known.id == id)
    }

    /// `tags` as linkding would store them, each once: cut to its limit ([`Self::cut`]) and
    /// spelled as it already spells them, whatever their case.
    pub(super) fn as_stored(&self, tags: &Tags) -> Tags {
        let mut stored = HashSet::new();
        tag_names(tags)
            .map(|name| self.cut(&name).unwrap_or_else(|| self.spelled(&name)))
            .filter(|name| stored.insert(folded(name)))
            .collect()
    }

    fn spelled(&self, name: &str) -> String {
        let known = self.tags.get(&folded(name));
        known.map_or(name, String::as_str).to_owned()
    }

    /// What is stored of the tag `name` when it is over linkding's limit. One a
    /// bookmark there already has stays whole: on `SQLite` linkding doesn't enforce the limit,
    /// so a user can have longer ones.
    fn cut(&self, name: &str) -> Option<String> {
        if name.chars().count() <= MAX_TAG_CHARS || self.tags.contains_key(&folded(name)) {
            return None;
        }
        let kept: String = name.chars().take(MAX_TAG_CHARS).collect();
        Some(self.spelled(kept.trim_end()))
    }
}

/// The names linkding makes of `tags`.
fn tag_names(tags: &Tags) -> impl Iterator<Item = String> + '_ {
    let names = tags.iter().flat_map(|tag| tag.split(','));
    names
        .map(|name| name.trim().replace(' ', "-"))
        .filter(|name| !name.is_empty())
}

#[derive(Deserialize)]
struct AssetPage {
    results: Vec<Asset>,
}

/// A page copy of a bookmark, or a file uploaded to it.
#[derive(Deserialize)]
struct Asset {
    status: String,
}

enum Write<'k> {
    Patch {
        changes: Map<String, Value>,
        /// Where the bookmark is then.
        target: &'k Url,
        /// The bookmarks that may be at `target`: this one and those merged into it.
        moving: &'k [i64],
    },
    /// With the bookmark that holds the deleted one's fields.
    Delete { kept: &'k Known },
}

impl Write<'_> {
    /// Whether `now` is `before` with this write made, whatever tags linkding added.
    fn made(&self, before: &LinkdingBookmark, now: &LinkdingBookmark) -> bool {
        let Self::Patch { changes, .. } = self else {
            return false;
        };
        let text = |field: &str, before: &str| {
            let changed = changes.get(field).and_then(Value::as_str);
            changed.unwrap_or(before).to_owned()
        };
        let flag = |field: &str, before: bool| {
            let value = changes.get(field).and_then(Value::as_bool);
            value.unwrap_or(before)
        };
        let holds = |tag: &str| {
            let mut held = now.tag_names.iter();
            held.any(|held| folded(held) == folded(tag))
        };
        let has_the_tags = changes
            .get("tag_names")
            .and_then(Value::as_array)
            .map_or_else(
                || before.tag_names.iter().all(|tag| holds(tag)),
                |tags| tags.iter().filter_map(Value::as_str).all(holds),
            );
        now.url == text("url", &before.url)
            && now.title == text("title", &before.title)
            && now.notes == text("notes", &before.notes)
            && now.description == text("description", &before.description)
            && parse_rfc3339(&now.date_added)
                == parse_rfc3339(&text("date_added", &before.date_added))
            && now.unread == flag("unread", before.unread)
            && now.shared == flag("shared", before.shared)
            && now.is_archived == flag("is_archived", before.is_archived)
            && has_the_tags
    }
}

/// How one try at a write ended without its being made.
enum Attempt {
    Settled(Stopped),
    /// It may have been made all the same.
    Unknown(anyhow::Error),
}

/// Whether `status` says that linkding, or a proxy before it, isn't working.
fn is_outage(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// Why a write stopped before changing anything.
enum Stopped {
    /// Making it would lose something, or linkding refused it.
    Declined(String),
    Failed(anyhow::Error),
}

impl Stopped {
    /// This, found when looking again after a try at the write that ended in `error`, if any.
    fn after(self, error: Option<anyhow::Error>) -> Self {
        match (self, error) {
            (stopped, None) => stopped,
            (Self::Declined(why), Some(error)) => Self::Failed(error.context(why)),
            (Self::Failed(unread), Some(error)) => {
                Self::Failed(error.context(format!("{unread:#}")))
            }
        }
    }
}

impl From<anyhow::Error> for Stopped {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(error)
    }
}

/// The URL of the bookmark that lives on at `target`: the one stored there, else the first
/// of those that move there.
fn lives_on<'u>(records: &Records, target: &'u Url, old_urls: &[&'u Url]) -> &'u Url {
    let is_stored_there = records
        .known
        .iter()
        .any(|known| known.url.as_ref() == Some(target));
    match old_urls.first() {
        Some(first) if !is_stored_there => first,
        _ => target,
    }
}

/// Whether `is_match` holds for two notes, whatever style the quotes of each are in. Both
/// styles are tried, since a quoted text may itself have what looks like one of them.
fn in_any_style(one: &str, other: &str, is_match: impl Fn(&str, &str) -> bool) -> bool {
    let styles = |note: &str| {
        let note = note.replace("\r\n", "\n");
        let note = note.trim();
        [quotes_to_markdown(note), markdown_quote_to_html(note)]
            .map(|styled| styled.trim().to_owned())
    };
    let others = styles(other);
    styles(one)
        .iter()
        .any(|one| others.iter().any(|other| is_match(one, other)))
}

/// Whether two notes say the same.
fn is_same_note(one: &str, other: &str) -> bool {
    in_any_style(one, other, |one, other| one == other)
}

/// Whether `note` has all of `text`, as whole paragraphs in a row, so that `text` is not lost
/// with another copy of it.
fn holds(note: &str, text: &str) -> bool {
    in_any_style(note, text, |note, text| {
        format!("\n\n{note}\n\n").contains(&format!("\n\n{text}\n\n"))
    })
}

/// Whether `note` has each paragraph of `text`, wherever: a merge adds only those that the
/// note it adds to lacks.
fn holds_each_paragraph(note: &str, text: &str) -> bool {
    in_any_style(note, text, |note, text| {
        let mut wanted = text.split("\n\n").map(str::trim);
        wanted
            .all(|wanted| wanted.is_empty() || note.split("\n\n").any(|held| held.trim() == wanted))
    })
}

/// See [`BookmarkStore::note_to_merge`](crate::bookmark::BookmarkStore::note_to_merge).
pub fn note_to_merge(note: &str, lead: &str) -> String {
    let note = note.replace("\r\n", "\n");
    let lead = format!("\n\n{}\n\n", lead.replace("\r\n", "\n").trim());
    let leads_with = |quote: &str| lead.contains(&format!("\n\n{quote}\n\n"));
    let markdown = quotes_to_markdown(&note);
    let mut paragraphs = markdown.split("\n\n").map(str::trim);
    match paragraphs.find(|paragraph| paragraph.starts_with('>')) {
        Some(quote) if leads_with(quote) => markdown,
        Some(quote) if leads_with(&markdown_quote_to_html(quote)) => markdown_quote_to_html(&note),
        _ => note,
    }
}

/// Whether `text` has a quote or a line the tool starts a note with, or starts with a bare
/// link as some of its notes do, so that it may be the tool's, with more added to it perhaps.
/// A description linkding fetched has none of these.
fn may_be_a_note(text: &str) -> bool {
    let starts = [">", HN_LINK, THREAD, FILES];
    let is_link = |line: &str| {
        let is_web = line.starts_with("https://") || line.starts_with("http://");
        is_web && !line.contains(char::is_whitespace)
    };
    text.contains("<blockquote>")
        || text.trim().lines().next().is_some_and(is_link)
        || text.lines().any(|line| {
            let line = line.trim_start();
            starts.iter().any(|start| line.starts_with(start))
        })
}

/// Whether `added`, what a pass put after a note, is a paragraph with the [`HN_LINK`] line:
/// the one thing a source adds to a note that isn't its own.
fn is_added_link(added: &str) -> bool {
    added
        .strip_prefix("\n\n")
        .is_some_and(|line| line.starts_with(HN_LINK) && !line.contains('\n'))
}

/// Why nothing is written when linkding holds `now` in place of `known`.
fn differs(known: &Known, now: Option<&Known>) -> Stopped {
    let what = now.map_or("deleted", |_| "changed");
    Stopped::Declined(format!(
        "{} was {what} on linkding since this run read it",
        known.stored.url
    ))
}

impl LinkdingClient {
    /// `b` as a rewrite stores it. Its quotes stay as they are
    /// ([`Self::planned_note`] decides them).
    pub fn fit(&self, b: Bookmark) -> Bookmark {
        Bookmark {
            title: fitted_title(b.title.trim().to_owned()),
            note: b.note.trim().to_owned(),
            tags: self.records.borrow().as_stored(&b.tags),
            ..b
        }
    }

    /// See [`BookmarkStore::warn_cut_tags`](crate::bookmark::BookmarkStore::warn_cut_tags).
    pub fn warn_cut_tags(&self, b: &Bookmark) {
        let records = self.records.borrow();
        for name in tag_names(&b.tags) {
            if let Some(kept) = records.cut(&name) {
                warn!(
                    "tag `{name}` of {} cut to linkding's {MAX_TAG_CHARS} characters: `{kept}`",
                    b.url
                );
            }
        }
    }

    /// The note of `stored` as the sources write theirs, so they can tell their own: the one
    /// in the field no longer in use, if it is there.
    pub fn note_for_sources(&self, stored: &Bookmark) -> String {
        let misplaced = self.misplaced(stored).filter(|text| self.is_a_note(text));
        markdown_quote_to_html(misplaced.as_ref().unwrap_or(&stored.note))
    }

    /// The text in the note field not in use, when the one in use is empty: where the note is
    /// after the entry's `note_field` changed.
    fn misplaced(&self, stored: &Bookmark) -> Option<String> {
        if !stored.note.trim().is_empty() {
            return None;
        }
        let records = self.records.borrow();
        let (_, text) = self.unused_field(&records.only_at(&stored.url)?.stored);
        (!text.trim().is_empty()).then(|| text.to_owned())
    }

    /// Whether `text`, from the note field not in use, is a note. linkding fills only the
    /// description itself, so whatever is in `notes` is one.
    fn is_a_note(&self, text: &str) -> bool {
        self.style.note_field == NoteField::Description || may_be_a_note(text)
    }

    /// The note field in use, and what `stored` has in it.
    fn used_field<'s>(&self, stored: &'s LinkdingBookmark) -> (&'static str, &'s str) {
        match self.style.note_field {
            NoteField::Notes => ("notes", &stored.notes),
            NoteField::Description => ("description", &stored.description),
        }
    }

    /// The note field not in use, and what `stored` has in it.
    fn unused_field<'s>(&self, stored: &'s LinkdingBookmark) -> (&'static str, &'s str) {
        match self.style.note_field {
            NoteField::Notes => ("description", &stored.description),
            NoteField::Description => ("notes", &stored.notes),
        }
    }

    /// Every bookmark as this run last read it, to look up by URL.
    pub fn held_by_url(&self) -> HeldByUrl {
        let mut held = HeldByUrl::default();
        for known in &self.records.borrow().known {
            let at = held.0.entry(known.clash_key.clone()).or_default();
            at.push((known.id, known.stored.clone()));
        }
        held
    }

    /// See [`BookmarkStore::may_convert`](crate::bookmark::BookmarkStore::may_convert).
    pub fn may_convert(&self, stored: &Bookmark) -> bool {
        let restyled = match self.style.quote_style {
            QuoteStyle::Markdown => quotes_to_markdown(&stored.note),
            QuoteStyle::Html => markdown_quote_to_html(&stored.note),
        };
        restyled != stored.note || self.misplaced(stored).is_some()
    }

    /// See [`BookmarkStore::moves_note`](crate::bookmark::BookmarkStore::moves_note).
    pub fn moves_note(&self, stored: &Bookmark, note: &str) -> Option<[&'static str; 2]> {
        let records = self.records.borrow();
        let stored = &records.only_at(&stored.url)?.stored;
        Some([self.cleared_by(stored, note)?, self.used_field(stored).0])
    }

    /// The note field not in use, if storing `note` in the empty one in use leaves it a second
    /// copy of text that `note` [`holds`]: clearing it loses nothing.
    fn cleared_by(&self, stored: &LinkdingBookmark, note: &str) -> Option<&'static str> {
        let (_, in_use) = self.used_field(stored);
        let (field, text) = self.unused_field(stored);
        let is_moved = in_use.trim().is_empty() && !text.trim().is_empty() && holds(note, text);
        is_moved.then_some(field)
    }

    /// The note to store for `planned`, made from [`Self::note_for_sources`] of `stored`. One
    /// that says just what the tool would write today, `own`, is stored as the entry's
    /// settings have it, and so is one a source writes anew. Any other stays as it is and where
    /// it is, and a link added to it goes to the field in use.
    pub fn planned_note(&self, stored: &Bookmark, planned: &str, own: Option<&str>) -> String {
        let misplaced = self.misplaced(stored);
        let is_own = |own: &&str| is_same_note(misplaced.as_ref().unwrap_or(&stored.note), own);
        if let Some(own) = own.filter(is_own) {
            return self.styled(own);
        }
        let shown = self.note_for_sources(stored);
        let stored = &stored.note;
        if planned == shown {
            return stored.to_owned();
        }
        let added = planned.strip_prefix(&shown);
        if let Some(link) = added.filter(|added| is_added_link(added)) {
            return format!("{stored}{link}");
        }
        let is_elsewhere = misplaced.is_some_and(|text| self.is_a_note(&text));
        if is_elsewhere || quotes_to_markdown(planned) == quotes_to_markdown(stored) {
            return stored.to_owned();
        }
        self.styled(planned)
    }

    /// `note` with a `<blockquote>` in the entry's style. A user's that a Markdown quote
    /// would garble keeps its HTML, which linkding renders too.
    pub(super) fn styled(&self, note: &str) -> String {
        match self.style.quote_style {
            QuoteStyle::Markdown
                if self.import_notes_to.is_some() && !has_one_quote_apart(note) =>
            {
                note.to_owned()
            }
            QuoteStyle::Markdown => quotes_to_markdown(note),
            QuoteStyle::Html => note.to_owned(),
        }
    }

    pub fn stored_as(&self, url: &Url) -> Vec<String> {
        let records = self.records.borrow();
        let known = records.known.iter();
        let at = known.filter(|known| known.url.as_ref() == Some(url));
        at.map(|known| known.stored.url.clone()).collect()
    }

    pub fn is_archived(&self, url: &Url) -> bool {
        let records = self.records.borrow();
        records
            .only_at(url)
            .is_some_and(|known| known.stored.is_archived)
    }

    /// See [`BookmarkStore::conflict_at`](crate::bookmark::BookmarkStore::conflict_at). It
    /// goes by [`ClashKey`], so linkding might take the two for different URLs.
    pub fn conflict_at(&self, target: &Url, moving: &[&Url]) -> Option<String> {
        let key = clash_key(target.as_str());
        let records = self.records.borrow();
        let held = records.known.iter().find(|known| {
            known.clash_key == key && !known.url.as_ref().is_some_and(|url| moving.contains(&url))
        })?;
        Some(format!("linkding holds {} there", held.stored.url))
    }

    /// Whether linkding failed so often that it is sent nothing more, or refused the token.
    pub fn has_given_up(&self) -> bool {
        self.failures.have_ended_it()
    }

    /// See [`BookmarkStore::absorb_objection`](crate::bookmark::BookmarkStore::absorb_objection).
    pub async fn absorb_objection(&self, absorbed: Absorption<'_>) -> Result<Option<String>> {
        let Absorption {
            url,
            note,
            into,
            target,
        } = absorbed;
        let known = {
            let records = self.records.borrow();
            records
                .at(url)
                .and_then(|absorbed| Ok((absorbed.clone(), records.at(into)?.clone())))
        };
        let (absorbed, kept) = match known {
            Ok(known) => known,
            Err(why) => return Ok(Some(why)),
        };
        // Our own URL type reads some spellings as one that linkding keeps apart.
        if into == target && merge_key(&kept.stored.url) != merge_key(target.as_str()) {
            return Ok(Some(format!(
                "linkding holds {} there, which it may take for a different address",
                kept.stored.url
            )));
        }
        match self.check_deletable(&absorbed, &kept, note).await {
            Ok(()) => Ok(None),
            Err(Stopped::Declined(why)) => Ok(Some(why)),
            Err(Stopped::Failed(error)) => Err(error),
        }
    }

    /// The tags to store for `planned`. linkding puts a tag its auto-tagging rules give a URL
    /// back on every write, so a plan that does nothing but remove such a tag would be made
    /// again on every run. Only then are the rules' tags asked for, as linkding fetches the
    /// page to answer.
    pub async fn planned_tags(&self, stored: &Bookmark, planned: &Bookmark) -> Tags {
        let (had, wanted) = (self.fit(stored.clone()), self.fit(planned.clone()));
        let only_tags_differ = Bookmark {
            tags: wanted.tags.clone(),
            ..had.clone()
        } == wanted;
        let removed: Vec<&String> = had.tags.iter().filter(|t| !wanted.tags.has(t)).collect();
        let is_all_removal = wanted.tags.iter().all(|tag| had.tags.has(tag));
        if removed.is_empty() || !only_tags_differ || !is_all_removal {
            return planned.tags.clone();
        }
        let failed = &self.failures.tag_questions;
        if self.has_given_up() || failed.get() >= MAX_TAG_QUESTIONS_FAILED {
            return stored.tags.clone();
        }
        let automatic = match self.auto_tags(&stored.url).await {
            Ok(automatic) => automatic,
            Err(error) => {
                failed.set(failed.get() + 1);
                let asks_no_more = failed.get() >= MAX_TAG_QUESTIONS_FAILED;
                let scope = if asks_no_more {
                    ", and of every bookmark after it whose plan only removes some"
                } else {
                    ""
                };
                warn!(
                    "leaving the tags of {}{scope}: asking linkding for its automatic ones \
                     failed: {error:#}",
                    stored.url
                );
                return stored.tags.clone();
            }
        };
        let mut tags = planned.tags.clone();
        for tag in removed {
            if automatic.contains(&folded(tag)) {
                debug!(
                    "keeping {tag} on {}, which linkding adds itself",
                    stored.url
                );
                tags.push(tag);
            }
        }
        tags
    }

    /// The tags linkding's auto-tagging rules give `url`, [`folded`].
    async fn auto_tags(&self, url: &Url) -> Result<HashSet<String>> {
        #[derive(Deserialize)]
        struct Checked {
            auto_tags: Vec<String>,
        }
        let endpoint = self
            .server
            .join("api/bookmarks/check/")
            .context("building the linkding URL")?;
        let authorization = self.authorization()?;
        let resp = self
            .http
            .send_once(endpoint.as_str(), || {
                self.http
                    .get(endpoint.clone())
                    .header(AUTHORIZATION, authorization)
                    .query(&[("url", url.as_str())])
            })
            .await?;
        self.failures.saw(resp.status());
        let checked: Checked = self.answer(&endpoint, resp, Access::Read).await?;
        let tags = checked.auto_tags.iter();
        Ok(tags.map(|tag| folded(tag)).collect())
    }

    /// Store `update` in the bookmark that lives on, moving it there if it is elsewhere, and
    /// then delete the rest of `old_urls`, whose fields `update` holds.
    pub async fn merge(&self, update: &Bookmark, old_urls: &[&Url]) -> WriteOutcome {
        self.write(&update.url, Some(update), old_urls).await
    }

    /// [`Self::merge`] when the bookmark stored there already holds everything.
    pub async fn absorb(&self, target: &Bookmark, old_urls: &[&Url]) -> WriteOutcome {
        self.write(&target.url, None, old_urls).await
    }

    /// Merge the bookmarks at `old_urls` into the one that lives on at `target`, which gets
    /// the fields of `update`, if any.
    async fn write(
        &self,
        target: &Url,
        update: Option<&Bookmark>,
        old_urls: &[&Url],
    ) -> WriteOutcome {
        match self.try_write(target, update, old_urls).await {
            Ok(written) => WriteOutcome::Written(written),
            Err(Stopped::Declined(why)) => WriteOutcome::Declined(why),
            Err(Stopped::Failed(error)) => {
                WriteOutcome::Failed(error.context(format!("updating bookmark {target}")))
            }
        }
    }

    async fn try_write(
        &self,
        target: &Url,
        update: Option<&Bookmark>,
        old_urls: &[&Url],
    ) -> Result<Written, Stopped> {
        let (kept_url, mut kept, absorbed) = {
            let records = self.records.borrow();
            let known = |url: &Url| records.at(url).cloned().map_err(Stopped::Declined);
            let kept_url = lives_on(&records, target, old_urls);
            let absorbed = old_urls
                .iter()
                .filter(|url| **url != kept_url && **url != target)
                .map(|url| Ok((*url, known(url)?)))
                .collect::<Result<Vec<_>, Stopped>>()?;
            (kept_url, known(kept_url)?, absorbed)
        };

        let mut changes = update
            .map(|update| self.changes(&kept, update))
            .transpose()?
            .unwrap_or_default();
        let any_active = absorbed.iter().any(|(_, gone)| !gone.stored.is_archived);
        if kept.stored.is_archived && any_active {
            changes.insert("is_archived".into(), json!(false));
        }

        // All of them before the first write, since `update` was made from what they held.
        let note = update.map_or(self.used_field(&kept.stored).1, |update| &update.note);
        for (_, gone) in &absorbed {
            self.check_deletable(gone, &kept, note).await?;
            self.check_unchanged(gone).await?;
        }
        let moves = kept_url != target;
        if changes.is_empty() {
            self.check_unchanged(&kept).await?;
        } else {
            let ids = absorbed.iter().map(|(_, gone)| gone.id);
            let moving: Vec<i64> = ids.chain([kept.id]).collect();
            kept = self.patch(&kept, target, &moving, changes).await?;
        }

        let mut written = Written::default();
        if moves {
            written.deleted.push(kept_url.clone());
        }
        for (url, gone) in &absorbed {
            let deleted = self.delete(gone, &kept).await.map_err(|stopped| {
                match stopped {
                    Stopped::Declined(why) => anyhow!(why),
                    Stopped::Failed(error) => error,
                }
                .context(format!("deleting absorbed bookmark {url}"))
            });
            written.record_delete(url, deleted);
        }
        Ok(written)
    }

    /// The fields of `update` that differ from what is stored, as linkding takes them. The
    /// note field not in use is only ever cleared, when the note moves out of it.
    fn changes(&self, kept: &Known, update: &Bookmark) -> Result<Map<String, Value>> {
        let stored = &kept.stored;
        let mut changes = Map::new();
        let mut set = |field: &str, value: Value| {
            changes.insert(field.to_owned(), value);
        };
        if kept.url.as_ref() != Some(&update.url) {
            set("url", json!(update.url.as_str()));
        }
        if update.title != stored.title {
            set("title", json!(update.title));
        }
        let (field, note) = self.used_field(stored);
        if update.note != note {
            set(field, json!(update.note));
            if let Some(cleared) = self.cleared_by(stored, &update.note) {
                set(cleared, json!(""));
            }
        }
        let tags: Tags = stored.tag_names.iter().cloned().collect();
        if update.tags.differs_from(&tags) {
            set("tag_names", json!(update.tags.to_vec()));
        }
        if update.read_later != stored.unread {
            set("unread", json!(update.read_later));
        }
        if update.public != stored.shared {
            set("shared", json!(update.public));
        }
        if let Some(date) = update
            .timestamp
            .filter(|date| parse_rfc3339(&stored.date_added) != Some(*date))
        {
            let date = utc_whole_seconds(date).and_then(to_rfc3339);
            set(
                "date_added",
                json!(date.context("its date can't be written")?),
            );
        }
        Ok(changes)
    }

    /// That linkding still holds `known` as this run last saw it.
    async fn check_unchanged(&self, known: &Known) -> Result<(), Stopped> {
        match self.read_one(known.id).await? {
            Some(now) if now.is_as(known) => Ok(()),
            now => Err(differs(known, now.as_ref())),
        }
    }

    /// That deleting `absorbed`, merged into `kept`, which has `note` by then, loses nothing:
    /// neither what a merge doesn't carry, nor what linkding is about to undo.
    async fn check_deletable(
        &self,
        absorbed: &Known,
        kept: &Known,
        note: &str,
    ) -> Result<(), Stopped> {
        let (field, text) = self.unused_field(&absorbed.stored);
        let text = text.trim();
        let is_kept =
            text == self.unused_field(&kept.stored).1.trim() || holds_each_paragraph(note, text);
        if !text.is_empty() && !is_kept {
            return Err(Stopped::Declined(format!(
                "its {field} on linkding would be lost, as cleanup doesn't merge that field"
            )));
        }
        if !self.assets(absorbed.id).await?.is_empty() {
            return Err(Stopped::Declined(
                "its saved page copies on linkding would be lost".into(),
            ));
        }
        // linkding ends a page copy by saving the whole bookmark as it was when it began.
        let copies = self.assets(kept.id).await?;
        if copies.iter().any(|copy| copy.status == "pending") {
            return Err(Stopped::Declined(format!(
                "linkding has yet to finish a page copy of {}, and would then undo the merge; if \
                 it never does, delete that copy on linkding",
                kept.stored.url
            )));
        }
        Ok(())
    }

    /// That no bookmark but those `moving` has `url` as linkding sees it, one saved or moved there
    /// since the run's read included. linkding itself refuses only the very same URL.
    async fn check_free(&self, url: &Url, moving: &[i64]) -> Result<(), Stopped> {
        // Asked for with a second to spare, as the filter leaves out its own moment.
        let since = self.records.borrow().latest_change;
        let since = since.and_then(|latest| to_rfc3339(latest - Duration::SECOND));
        let mut query = page_query(0, WHOLE_LISTING);
        query.extend(since.map(|since| ("modified_since", since)));
        let mut latest_change = None;
        for listing in Listing::ALL {
            let endpoint = self.endpoint(listing)?;
            let changed = self.read(&endpoint, &query, |page| {
                let page: Page = self.listed(page)?;
                let changed = page.results.into_iter().map(|raw| {
                    let id = id_of(&raw)?;
                    let stored = self.parse(id, &raw)?;
                    Ok((id, raw, stored))
                });
                changed.collect::<Result<Vec<_>>>()
            });
            let changed = changed.await?.context("linkding has no such listing")?;
            // The second listing may show a change later than one the first came too soon for.
            if listing == Listing::ALL[0] {
                latest_change = latest_change_among(changed.iter().map(|(_, raw, _)| raw));
            }
            let mut records = self.records.borrow_mut();
            for (id, raw, stored) in changed {
                if let Some(known) = records.by_id(id) {
                    known.clash_key = clash_key(&stored.url);
                } else {
                    records.read(id, None, &raw, stored);
                }
            }
        }
        {
            let mut records = self.records.borrow_mut();
            records.latest_change = records.latest_change.max(latest_change);
        }
        let key = clash_key(url.as_str());
        let records = self.records.borrow();
        let holder = records
            .known
            .iter()
            .find(|known| !moving.contains(&known.id) && known.clash_key == key);
        holder.map_or(Ok(()), |held| {
            Err(Stopped::Declined(format!(
                "linkding already holds another bookmark there, {}",
                held.stored.url
            )))
        })
    }

    fn bookmark_endpoint(&self, id: i64, under: &str) -> Result<Url> {
        let path = format!("{}{id}/{under}", Listing::Active.path());
        self.server.join(&path).context("building the linkding URL")
    }

    fn check_not_given_up(&self) -> Result<()> {
        if self.has_given_up() {
            bail!("linkding kept failing, so it is sent nothing more");
        }
        Ok(())
    }

    /// What `parse` makes of the answer to a GET, or `None` for a 404. An answer it can't use
    /// is a failure like any other: something other than linkding sent it.
    async fn read<T>(
        &self,
        endpoint: &Url,
        query: &[(&'static str, String)],
        parse: impl FnOnce(Value) -> Result<T>,
    ) -> Result<Option<T>> {
        self.check_not_given_up()?;
        let started = Instant::now();
        let mut was_retried = false;
        let read = async {
            let resp = self.get(endpoint, query).await?;
            was_retried = answered_a_retry(&resp);
            self.failures.saw(resp.status());
            if resp.status() == StatusCode::NOT_FOUND {
                return Ok(None);
            }
            let raw = self.answer(endpoint, resp, Access::Read).await?;
            parse(raw)
                .map(Some)
                .with_context(|| format!("reading {endpoint}"))
        }
        .await;
        if was_retried {
            let retried_reads = &self.failures.retried_reads;
            retried_reads.set(retried_reads.get() + 1);
        }
        if was_retried || read.is_err() {
            self.failures.waste(started.elapsed());
        }
        Failures::count(&self.failures.reads, read.is_err());
        read
    }

    /// Send a write once.
    async fn send_write(
        &self,
        method: Method,
        endpoint: &Url,
        body: Option<&Map<String, Value>>,
    ) -> Result<reqwest::Response> {
        let authorization = self.authorization()?;
        self.http
            .send_once(endpoint.as_str(), || {
                let request = self.http.request(method, endpoint.clone());
                let request = request.header(AUTHORIZATION, authorization);
                match body {
                    Some(body) => request.json(body),
                    None => request,
                }
            })
            .await
    }

    /// The bookmark `id` as linkding holds it now, or `None` when it is gone.
    async fn read_one(&self, id: i64) -> Result<Option<Known>> {
        let endpoint = self.bookmark_endpoint(id, "")?;
        self.read(&endpoint, &[], |raw| {
            let stored = self.parse(id, &raw)?;
            Ok(Known::new(id, None, &raw, stored))
        })
        .await
    }

    /// The page of a listing in `answer`.
    fn listed<T: DeserializeOwned>(&self, answer: Value) -> Result<T> {
        serde_json::from_value(answer).map_err(|e| {
            let problem = redact(&e.to_string(), &[&self.token]);
            anyhow!("malformed listing: {problem}")
        })
    }

    /// The page copies and uploaded files of the bookmark `id`, unfinished ones too.
    async fn assets(&self, id: i64) -> Result<Vec<Asset>> {
        let endpoint = self.bookmark_endpoint(id, "assets/")?;
        let query = page_query(0, WHOLE_LISTING);
        let assets = self.read(&endpoint, &query, |raw| {
            let page: AssetPage = self.listed(raw)?;
            Ok(page.results)
        });
        // A bookmark that is gone has none to lose.
        Ok(assets.await?.unwrap_or_default())
    }

    /// Set `changes` on `kept`, which is then at `target`, and return it as stored. Only the
    /// bookmarks in `moving` may be there already.
    async fn patch(
        &self,
        kept: &Known,
        target: &Url,
        moving: &[i64],
        changes: Map<String, Value>,
    ) -> Result<Known, Stopped> {
        let write = Write::Patch {
            changes,
            target,
            moving,
        };
        let written = self.write_checked(kept, &write).await?;
        let written = Known {
            url: Some(target.clone()),
            ..written.context("linkding answered a rewrite as if it were a delete")?
        };
        let mut records = self.records.borrow_mut();
        records.saw_tags(&written.stored);
        if let Some(known) = records.by_id(kept.id) {
            known.clone_from(&written);
        }
        Ok(written)
    }

    /// Delete `absorbed`, whose fields `kept` now holds.
    async fn delete(&self, absorbed: &Known, kept: &Known) -> Result<(), Stopped> {
        let write = Write::Delete { kept };
        self.write_checked(absorbed, &write).await?;
        let mut records = self.records.borrow_mut();
        records.known.retain(|known| known.id != absorbed.id);
        Ok(())
    }

    /// The bookmark `known` as stored now, after everything else to check before `write`, if
    /// one is about to be made. Read last, so that no more than a moment passes between: for
    /// a delete, `kept` is read just before it.
    async fn look(
        &self,
        known: &Known,
        write: Option<&Write<'_>>,
    ) -> Result<Option<Known>, Stopped> {
        loop {
            match write {
                Some(Write::Delete { kept }) => {
                    let (_, note) = self.used_field(&kept.stored);
                    self.check_deletable(known, kept, note).await?;
                    self.check_unchanged(kept).await?;
                }
                Some(Write::Patch {
                    changes,
                    target,
                    moving,
                }) if changes.contains_key("url") => self.check_free(target, moving).await?,
                Some(Write::Patch { .. }) | None => return Ok(self.read_one(known.id).await?),
            }
            let retried_before = self.failures.retried_reads.get();
            let now = self.read_one(known.id).await?;
            // Retries take a while, in which what was checked before may have changed.
            if self.failures.retried_reads.get() == retried_before {
                return Ok(now);
            }
        }
    }

    /// Make `write` on `known`, and return what is then stored. Every try begins with a
    /// [`Self::look`]: when no answer tells whether the last one was made, it may have been,
    /// and someone may have edited either bookmark since.
    async fn write_checked(
        &self,
        known: &Known,
        write: &Write<'_>,
    ) -> Result<Option<Known>, Stopped> {
        let mut attempts = 0;
        let mut unanswered: Option<anyhow::Error> = None;
        let result = loop {
            let may_try = attempts == 0 || self.failures.allow_a_retry(attempts);
            let now = match self.look(known, may_try.then_some(write)).await {
                Ok(now) => now,
                Err(stopped) => break Err(stopped.after(unanswered)),
            };
            match now {
                None if matches!(write, Write::Delete { .. }) => break Ok(None),
                Some(now) if now.is_as(known) => {}
                Some(now) if unanswered.is_some() && write.made(&known.stored, &now.stored) => {
                    break Ok(Some(now));
                }
                now => break Err(differs(known, now.as_ref()).after(unanswered)),
            }
            if let Some(error) = unanswered.take_if(|_| !may_try) {
                break Err(error.into());
            }

            attempts += 1;
            let started = Instant::now();
            match self.try_once(known.id, write).await {
                Ok(done) => break Ok(done),
                Err(Attempt::Settled(stopped)) => break Err(stopped),
                Err(Attempt::Unknown(error)) => unanswered = Some(error),
            }
            if self.failures.allow_a_retry(attempts) {
                crate::http::sleep(RETRY_DELAY * attempts).await;
            }
            self.failures.waste(started.elapsed());
        };
        if attempts > 0 {
            let failed = matches!(result, Err(Stopped::Failed(_)));
            Failures::count(&self.failures.writes, failed);
            if result.is_ok() {
                self.failures.has_written.set(true);
            }
        }
        result
    }

    async fn try_once(&self, id: i64, write: &Write<'_>) -> Result<Option<Known>, Attempt> {
        let settled = |error: anyhow::Error| Attempt::Settled(error.into());
        self.check_not_given_up().map_err(settled)?;
        let endpoint = self.bookmark_endpoint(id, "").map_err(settled)?;
        let (method, body) = match write {
            Write::Patch { changes, .. } => (Method::PATCH, Some(changes)),
            Write::Delete { .. } => (Method::DELETE, None),
        };
        let sent = self.send_write(method, &endpoint, body).await;
        let resp = sent.map_err(Attempt::Unknown)?;
        let status = resp.status();
        self.failures.saw(status);
        match (status, write) {
            // Someone else deleted it just now, which is all a delete was for.
            (StatusCode::NOT_FOUND, Write::Delete { .. }) => return Ok(None),
            (StatusCode::NOT_FOUND, Write::Patch { .. }) => {
                return Err(Attempt::Settled(Stopped::Declined(
                    "it was deleted on linkding since this run read it".into(),
                )));
            }
            _ if status.is_success() && matches!(write, Write::Delete { .. }) => return Ok(None),
            _ => {}
        }
        let answer = self.answer::<Value>(&endpoint, resp, Access::Write).await;
        match answer {
            Ok(raw) => {
                let stored = self.parse(id, &raw).map_err(Attempt::Unknown)?;
                Ok(Some(Known::new(id, None, &raw, stored)))
            }
            Err(error) if status == StatusCode::BAD_REQUEST => {
                Err(Attempt::Settled(Stopped::Declined(format!("{error:#}"))))
            }
            Err(error) if status.is_success() || is_outage(status) => Err(Attempt::Unknown(error)),
            Err(error) => Err(Attempt::Settled(error.into())),
        }
    }

    /// Follow a dry run's [`Self::merge`] or [`Self::absorb`], which sends nothing.
    pub fn preview_merge(&self, update: &Bookmark, old_urls: &[&Url]) {
        let mut records = self.records.borrow_mut();
        let kept_url = lives_on(&records, &update.url, old_urls);
        let Some(kept) = records.only_at(kept_url).map(|kept| kept.id) else {
            return;
        };
        let is_absorbed = |known: &Known| {
            known.id != kept
                && known
                    .url
                    .as_ref()
                    .is_some_and(|url| old_urls.contains(&url))
        };
        let any_active = records
            .known
            .iter()
            .any(|known| is_absorbed(known) && !known.stored.is_archived);
        records.known.retain(|known| !is_absorbed(known));
        if let Some(known) = records.by_id(kept) {
            known.url = Some(update.url.clone());
            known.clash_key = clash_key(update.url.as_str());
            known.stored.url = update.url.to_string();
            known.stored.is_archived &= !any_active;
        }
    }
}

#[cfg(test)]
mod net_tests;
