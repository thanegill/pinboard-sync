//! The service-agnostic [`Bookmark`], the [`BookmarkStore`] port and the run's live view of
//! the account. Pinboard's wire shape stays with its client
//! ([`crate::pinboard::PinboardBookmark`]), converted on read and in `pinboard::post_add`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use log::warn;
use reqwest::StatusCode;
use time::OffsetDateTime;
use url::Url;

use crate::pinboard::REQUEST_URL;
use crate::tags::{TagCase, Tags};

/// A bookmark, with domain field names (`title`, `note`, `public`, `read_later`) for
/// Pinboard's `description`, `extended`, `shared` and `toread`, and a parsed [`Url`], so
/// nothing re-parses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bookmark {
    pub url: Url,
    pub title: String,
    pub note: String,
    pub tags: Tags,
    /// Creation time, or `None` when unset or unparseable: the bookmark is kept, so sync's
    /// dedup still sees it.
    pub timestamp: Option<OffsetDateTime>,
    /// Pinboard's `shared=yes`.
    pub public: bool,
    /// Pinboard's `toread=yes`.
    pub read_later: bool,
}

impl Bookmark {
    /// The written fields where `new` differs from the stored `self`, for the dry run as
    /// `(label, new value)`; empty means `cleanup` skips it. `timestamp` compares by
    /// instant. `public` and `read_later` aren't compared: the driver makes them match
    /// first, in `hold_back::HoldBacks::hold_back_visibility_mismatches` and
    /// `merge_members`, both in `cleanup_pass`, before any diff is taken.
    pub fn diff(&self, new: &Self) -> Vec<(&'static str, String)> {
        let mut changes = Vec::new();
        if new.url != self.url {
            changes.push(("url", new.url.to_string()));
        }
        if new.title != self.title {
            changes.push(("title", new.title.clone()));
        }
        if new.note != self.note {
            changes.push(("notes", crate::preview::note(&new.note)));
        }
        if self.tags.differs_from(&new.tags) {
            changes.push(("tags", crate::preview::tags(&new.tags)));
        }
        if new.timestamp != self.timestamp {
            let value = new
                .timestamp
                .and_then(crate::timefmt::to_pinboard_dt)
                .unwrap_or_default();
            changes.push(("date", value));
        }
        changes
    }
}

/// Whether `title` says nothing of the bookmark at `url`: it is blank, or the address, which
/// an untitled one gets when it is written to Pinboard.
pub fn is_no_title(title: &str, url: &Url) -> bool {
    let title = title.trim();
    title.is_empty() || Url::parse(title).is_ok_and(|address| address == *url)
}

/// What a store surely tells bookmarks apart by: two URLs with one key name one bookmark. It
/// may only miss URLs a store reads as one, since a merge deletes the bookmark at one of them.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MergeKey(String);

impl MergeKey {
    pub const fn new(key: String) -> Self {
        Self(key)
    }
}

/// The writes the sync and cleanup loops make. Reading is not part of it: a run reads the
/// whole account once, through `DestinationClient::all`, before any loop starts.
pub trait BookmarkStore {
    /// Add a new bookmark, leaving one already at its URL as it is; a `None` `timestamp`
    /// lets Pinboard date it now.
    async fn add(&self, b: &Bookmark) -> Result<AddOutcome, AddError>;
    /// Re-add an existing bookmark with normalized fields, as [`Self::fit`] keeps it, or
    /// write nothing when the store refuses it as too long.
    async fn update(&self, b: &Bookmark) -> Result<UpdateOutcome>;
    /// Store a bookmark that moves to its URL, as [`Self::update`] would, but leave one
    /// already there as it is.
    async fn move_to(&self, b: &Bookmark) -> Result<MoveOutcome>;
    async fn delete(&self, url: &Url) -> Result<()>;

    /// What the store tells bookmarks apart by. Each spelling is its own unless a store says
    /// otherwise.
    fn merge_key(&self, url: &Url) -> MergeKey {
        MergeKey::new(url.as_str().to_owned())
    }

    /// How the store spells the URL of each bookmark it held at `url` when it was read.
    fn stored_as(&self, _url: &Url) -> Vec<String> {
        Vec::new()
    }

    /// How the store tells tags apart, by which a pass is to look for the tool's own.
    fn tag_case(&self) -> TagCase {
        TagCase::Exact
    }

    /// Whether a write to a URL replaces the bookmark stored there. A store where it doesn't
    /// has to have the old bookmark moved away or deleted first.
    fn overwrites(&self) -> bool {
        true
    }

    /// The bookmark besides `moving` that keeps one from moving to `target`, as in "linkding
    /// holds {url} there", for a store that doesn't write over it.
    fn conflict_at(&self, _target: &Url, _moving: &[&Url]) -> Option<String> {
        None
    }

    /// Whether the store failed so often that it is sent nothing more this run.
    fn has_given_up(&self) -> bool {
        false
    }

    /// Whether the bookmark at `url` is archived. An active one leads a merge with it.
    fn is_archived(&self, _url: &Url) -> bool {
        false
    }

    /// Why a merge may not delete the bookmark it absorbs, as in "not merging it: {why}".
    /// Asked before any write, in a dry run too.
    async fn absorb_objection(&self, _absorbed: Absorption<'_>) -> Result<Option<String>> {
        Ok(None)
    }

    /// The tags to store for `planned`, a new state of `stored`: with those the store would
    /// put back if they were removed.
    async fn planned_tags(&self, _stored: &Bookmark, planned: &Bookmark) -> Tags {
        planned.tags.clone()
    }

    /// Why the store refuses `b` whatever else happens, besides [`Self::can_write`].
    fn write_objection(&self, _b: &Bookmark) -> Option<String> {
        None
    }

    /// The note of `stored` in the form the sources write theirs in, for a pass to know its own
    /// by.
    fn note_for_sources(&self, stored: &Bookmark) -> String {
        stored.note.clone()
    }

    /// Whether the note of `stored` isn't kept as the store's settings now have it, so that it
    /// is to be converted if it is the tool's.
    fn may_convert(&self, _stored: &Bookmark) -> bool {
        false
    }

    /// The note to store for `planned`, which a pass made from [`Self::note_for_sources`] of
    /// `stored`. `own` is the note the tool would write there today, where
    /// [`Self::may_convert`] had it asked for.
    fn planned_note(&self, _stored: &Bookmark, planned: String, _own: Option<&str>) -> String {
        planned
    }

    /// The fields that storing `note` in `stored` moves a note between, if it does: the one
    /// it clears, then the one it fills.
    fn moves_note(&self, _stored: &Bookmark, _note: &str) -> Option<[&'static str; 2]> {
        None
    }

    /// `note` as it is to be merged into a bookmark with the note `lead`: a quote that both
    /// have in the style `lead` has it in, so that the merge finds it there.
    fn note_to_merge(&self, note: &str, _lead: &str) -> String {
        note.to_owned()
    }

    /// `b` as [`Self::add`] would store it.
    fn fit_new(&self, b: Bookmark) -> Bookmark {
        self.fit(b)
    }

    /// Whether [`Self::fit`] ever cuts a note.
    fn cuts_notes(&self) -> bool {
        true
    }

    /// `b` as a write would store it, its note cut to fit the request URL. The driver diffs
    /// in this form, so a note stored cut reads as unchanged, not rewritten every run. A blank
    /// title stays blank here, though Pinboard stores the address in its place.
    fn fit(&self, b: Bookmark) -> Bookmark;

    /// The part [`Self::fit`] kept of `note`, when `note` ends in the store's cut marker;
    /// `None` from a store that never cuts. A whole note may end in the same text, so a
    /// caller treating `Some` as proof of a cut checks the kept part against what it could
    /// have been cut from. A note `fit` drops whole, with no room for the marker, is empty
    /// and carries none.
    fn kept_of_cut<'n>(&self, note: &'n str) -> Option<&'n str>;

    /// Warn of each tag of `b` that [`Self::fit`] and [`Self::fit_new`] cut, for a write of it.
    fn warn_cut_tags(&self, _b: &Bookmark) {}

    /// Whether a write of `b` can be sent: [`TooLongToSend`] when too long even with no
    /// note, which [`Self::update`] refuses as [`UpdateOutcome::TooLong`] and [`Self::add`]
    /// fails. The driver asks before any write, to refuse such a plan up front.
    fn can_write(&self, b: &Bookmark) -> Result<(), TooLongToSend>;

    /// `update` the bookmark, then `delete` `old_url`, unless the write was refused
    /// ([`WriteOutcome::TooLong`]). Pacing is the store's concern.
    async fn apply_update(&self, update: &Bookmark, old_url: Option<&Url>) -> WriteOutcome {
        match self
            .update(update)
            .await
            .with_context(|| format!("updating bookmark {}", update.url))
        {
            Err(e) => return WriteOutcome::Failed(e),
            Ok(UpdateOutcome::TooLong) => return WriteOutcome::TooLong,
            Ok(UpdateOutcome::Written) => {}
        }
        let mut written = Written::default();
        if let Some(old) = old_url {
            written.record_delete(
                old,
                self.delete(old)
                    .await
                    .with_context(|| format!("deleting old URL {old}")),
            );
        }
        WriteOutcome::Written(written)
    }

    /// Move the bookmark at `old_url` to where `moved` is, a URL that held none when the run
    /// read the account. If one is there now, both stay ([`WriteOutcome::TargetTaken`]).
    async fn apply_move(&self, moved: &Bookmark, old_url: &Url) -> WriteOutcome {
        let to = &moved.url;
        let written = self.move_to(moved).await;
        let taken = match written.with_context(|| format!("moving a bookmark to {to}")) {
            Err(e) => return WriteOutcome::Failed(e),
            Ok(MoveOutcome::TooLong) => return WriteOutcome::TooLong,
            Ok(MoveOutcome::Written) => {
                let mut written = Written::default();
                let deleted = self.delete(old_url).await;
                let deleted = deleted.with_context(|| format!("deleting old URL {old_url}"));
                written.record_delete(old_url, deleted);
                return WriteOutcome::Written(written);
            }
            Ok(MoveOutcome::AlreadyExists) => {
                format!("{to}, where it would move, holds one the run did not find there")
            }
            // Deleting the old one would lose it if the one there is not this write's.
            Ok(MoveOutcome::Unconfirmed) => format!(
                "{to}, where it would move, holds one the run did not find there, perhaps from a \
                 first try to move it that got no answer"
            ),
        };
        WriteOutcome::TargetTaken(taken)
    }

    /// `update` the merged record, then delete each absorbed `old_urls` entry but the
    /// target, so a later run sees one bookmark and converges. A failed delete doesn't stop
    /// the independent rest. A refused write deletes nothing ([`WriteOutcome::TooLong`]).
    async fn apply_merge(&self, update: &Bookmark, old_urls: &[&Url]) -> WriteOutcome {
        match self
            .update(update)
            .await
            .with_context(|| format!("updating merged bookmark {}", update.url))
        {
            Err(e) => WriteOutcome::Failed(e),
            Ok(UpdateOutcome::TooLong) => WriteOutcome::TooLong,
            Ok(UpdateOutcome::Written) => self.apply_absorb(update, old_urls).await,
        }
    }

    /// The deleting half of [`Self::apply_merge`], for a merge that stores nothing new: the
    /// record at `target`'s URL already is the merged one, so it counts as written.
    async fn apply_absorb(&self, target: &Bookmark, old_urls: &[&Url]) -> WriteOutcome {
        let mut written = Written::default();
        for old in old_urls {
            if **old == target.url {
                continue;
            }
            written.record_delete(
                old,
                self.delete(old)
                    .await
                    .with_context(|| format!("deleting absorbed URL {old}")),
            );
        }
        WriteOutcome::Written(written)
    }

    /// Told of a move or merge a dry run previews and doesn't make: the bookmarks at
    /// `old_urls` end up as `update`. A store that knows more of its bookmarks than the
    /// account view does keeps that in step here.
    fn preview_merge(&self, _update: &Bookmark, _old_urls: &[&Url]) {}
}

/// A bookmark a merge would delete, for [`BookmarkStore::absorb_objection`] to judge.
#[derive(Debug, Clone, Copy)]
pub struct Absorption<'a> {
    pub url: &'a Url,
    /// What it brings to the merged note.
    pub note: &'a str,
    /// Where the bookmark it is merged into is now.
    pub into: &'a Url,
    /// Where that bookmark is after the merge.
    pub target: &'a Url,
}

/// A write too long to send even with no note: its request URL's length without the note
/// and the limit, in bytes. `Display` gives only the lengths, never the URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooLongToSend {
    pub without_note: usize,
    pub limit: usize,
}

impl std::fmt::Display for TooLongToSend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} bytes without the note, over the {}-byte limit",
            self.without_note, self.limit
        )
    }
}

/// Warn that a write to `url` stores `to` in place of the note `from`: trimmed, or dropped
/// when it keeps none of it. Silent when they match.
pub fn warn_note_cut<S: BookmarkStore>(store: &S, url: &Url, from: &str, to: &str) {
    if to == from {
        return;
    }
    if store.kept_of_cut(to).unwrap_or(to).is_empty() {
        warn!(
            "note dropped to fit {REQUEST_URL} for {url}: none of its {} bytes fit",
            from.len()
        );
        return;
    }
    warn!(
        "note trimmed to fit {REQUEST_URL} for {url}: {} bytes -> {}",
        from.len(),
        to.len()
    );
}

/// What a store did with a new bookmark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddOutcome {
    Written,
    /// The store already held its URL, saved since the run read it: nothing was written.
    AlreadyExists,
    /// The store held its URL when the write was retried: saved since the run read it, or by
    /// an earlier attempt whose answer was lost.
    Unconfirmed,
}

/// Why a store could not add a bookmark. An error no one classified is a [`Self::Service`]
/// one, which `sync` tries again.
#[derive(Debug, thiserror::Error)]
pub enum AddError {
    /// The store won't take this bookmark, though it may take the next.
    #[error(transparent)]
    Refused(anyhow::Error),
    /// The same, for a reason that may pass.
    #[error(transparent)]
    RefusedForNow(anyhow::Error),
    /// The store isn't working, so the next bookmark may fail as well.
    #[error(transparent)]
    Service(#[from] anyhow::Error),
}

impl AddError {
    /// `error`, for a write answered `status`: a refusal when that is about what was sent.
    pub fn for_status(status: StatusCode, error: anyhow::Error) -> Self {
        match status {
            StatusCode::BAD_REQUEST
            | StatusCode::PAYLOAD_TOO_LARGE
            | StatusCode::URI_TOO_LONG
            | StatusCode::UNPROCESSABLE_ENTITY => Self::Refused(error),
            _ => Self::Service(error),
        }
    }
}

/// What a store did with a rewrite of a stored bookmark.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateOutcome {
    /// Stored, with the note as [`BookmarkStore::fit`] keeps it.
    Written,
    /// Refused as too long, by a 414 or by the client up front: nothing was written. A
    /// shorter note instead would cut text the bookmark already holds.
    TooLong,
}

/// What a store did with a bookmark moving to a URL.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveOutcome {
    Written,
    /// As [`UpdateOutcome::TooLong`].
    TooLong,
    /// As [`AddOutcome::AlreadyExists`].
    AlreadyExists,
    /// As [`AddOutcome::Unconfirmed`].
    Unconfirmed,
}

/// What a write accomplished. Not a `Result<()>`: a merge whose write landed and whose
/// delete failed changed the account, which a caller must tell from "nothing happened".
#[must_use]
#[derive(Debug)]
pub enum WriteOutcome {
    /// The record is at its URL: written there, or already there for an absorb.
    Written(Written),
    /// The store refused the write as too long ([`UpdateOutcome::TooLong`]), so nothing was
    /// written or deleted.
    TooLong,
    /// Why the store left everything as it was, though it is working: nothing was written or
    /// deleted.
    Declined(String),
    /// Why a move left everything as it was: its target holds a bookmark now.
    TargetTaken(String),
    /// The write failed, so nothing was deleted.
    Failed(anyhow::Error),
}

/// What became of the old URLs once a write landed.
#[derive(Debug, Default)]
pub struct Written {
    /// URLs the store confirmed hold no bookmark any more: deleted, or moved.
    pub deleted: Vec<Url>,
    /// The first delete that failed, if any. Later ones are still attempted.
    pub delete_error: Option<anyhow::Error>,
}

impl Written {
    /// What a dry run takes a merge into `target` to do.
    fn previewed(target: &Url, old_urls: &[&Url]) -> Self {
        let deleted = old_urls.iter().filter(|old| **old != target);
        Self {
            deleted: deleted.map(|old| (*old).clone()).collect(),
            delete_error: None,
        }
    }

    pub fn record_delete(&mut self, url: &Url, result: Result<()>) {
        match result {
            Ok(()) => self.deleted.push(url.clone()),
            Err(e) => {
                // The caller reports one error, so log each later one here.
                if self.delete_error.is_none() {
                    self.delete_error = Some(e);
                } else {
                    warn!("{e:#}");
                }
            }
        }
    }
}

/// The account as the run believes it to be: seeded from `posts/all` and updated as passes
/// write, so no pass plans against or merges with a record an earlier one changed.
/// `cleanup --all` runs three writing passes over one read. Ordered, since a merge takes
/// its lead's note verbatim, so which bookmark leads must be stable.
pub struct AccountView {
    /// Insertion order: a rewritten URL keeps its place.
    order: Vec<Url>,
    by_url: HashMap<Url, Bookmark>,
    /// The URLs the account holds several bookmarks at, spelled differently: a write or a
    /// delete there could reach the wrong one.
    held_twice: HashSet<Url>,
}

impl AccountView {
    pub fn new(bookmarks: Vec<Bookmark>) -> Self {
        let mut view = Self {
            order: Vec::with_capacity(bookmarks.len()),
            by_url: HashMap::with_capacity(bookmarks.len()),
            held_twice: HashSet::new(),
        };
        for bookmark in bookmarks {
            if view.by_url.contains_key(&bookmark.url) {
                view.held_twice.insert(bookmark.url);
                continue;
            }
            view.order.push(bookmark.url.clone());
            view.by_url.insert(bookmark.url.clone(), bookmark);
        }
        view
    }

    /// The bookmark stored at `url`, if any.
    pub fn get(&self, url: &Url) -> Option<&Bookmark> {
        self.by_url.get(url)
    }

    /// Whether the account holds several bookmarks at `url`, of which this has the first.
    pub fn is_held_twice(&self, url: &Url) -> bool {
        self.held_twice.contains(url)
    }

    /// Every bookmark, in `posts/all` order.
    pub fn iter(&self) -> impl Iterator<Item = &Bookmark> {
        self.order.iter().filter_map(|url| self.by_url.get(url))
    }

    /// Record that `bookmark` occupies its URL, keeping an existing URL's place.
    pub fn insert(&mut self, bookmark: &Bookmark) {
        if !self.by_url.contains_key(&bookmark.url) {
            self.order.push(bookmark.url.clone());
        }
        self.by_url.insert(bookmark.url.clone(), bookmark.clone());
    }

    /// Record that nothing occupies `url`, dropping it from the order too: a tombstone
    /// would let a later `insert` of it yield the bookmark twice.
    pub fn remove(&mut self, url: &Url) {
        self.by_url.remove(url);
        self.order.retain(|ordered| ordered != url);
    }
}

/// What `cleanup` does with bookmarks that would end up at one URL. A merge deletes all but
/// one of them, so it is only for whoever asks for it (`merge_duplicates`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum OnDuplicate {
    #[default]
    LeaveAlone,
    Merge,
}

impl From<bool> for OnDuplicate {
    fn from(merge_duplicates: bool) -> Self {
        if merge_duplicates {
            Self::Merge
        } else {
            Self::LeaveAlone
        }
    }
}

/// Whether a run writes, or only previews what it would write (`--dry-run`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    #[default]
    Live,
    DryRun,
}

/// The mode a `--dry-run` flag sets: a dry run when it was given.
impl From<bool> for WriteMode {
    fn from(dry_run: bool) -> Self {
        if dry_run {
            Self::DryRun
        } else {
            Self::Live
        }
    }
}

impl WriteMode {
    /// A dry run when either one is: `--dry-run` may come before or after the subcommand.
    #[must_use]
    pub fn or(self, other: Self) -> Self {
        if self.is_dry_run() {
            self
        } else {
            other
        }
    }

    pub fn is_dry_run(self) -> bool {
        self == Self::DryRun
    }
}

/// The cleanup driver's read side of the account, from the live view, not a fetch. The
/// write mode lives here, so the preview can't disagree with what the store does.
pub trait AccountState {
    /// The bookmark stored at `url` right now, if any.
    fn resident(&self, url: &Url) -> Option<Bookmark>;
    /// Whether the account holds several bookmarks at `url`, told apart only by a spelling
    /// that parsing drops. Nothing may be written or deleted there.
    fn is_held_twice(&self, url: &Url) -> bool;
    /// The URLs, as stored, of the bookmarks whose URL has `url`'s
    /// [`merge_key`](BookmarkStore::merge_key).
    fn spellings(&self, url: &Url) -> Vec<Url>;
    /// Every bookmark `keep` accepts, in `posts/all` order, as earlier passes left it, but
    /// none at a URL that [`Self::is_held_twice`].
    fn snapshot(&self, keep: impl Fn(&Bookmark) -> bool) -> Vec<Bookmark>;
    /// Whether writes are sent, or only previewed.
    fn write_mode(&self) -> WriteMode;
    /// Whether bookmarks landing on one URL are merged.
    fn on_duplicate(&self) -> OnDuplicate;
}

/// A [`BookmarkStore`] that keeps an [`AccountView`] in step with what it writes.
///
/// Every write goes through it, so there is no bookkeeping to forget. The `apply_*` writes
/// are the inner store's own, since how a bookmark moves is a store's to say, and the view
/// follows their [`WriteOutcome`].
///
/// A dry run still updates the view, without the network, so its preview shows what a real
/// run would do, a later pass's changes included. A 414 is the one thing it can't foresee.
pub struct CleanupStore<'a, P> {
    inner: &'a P,
    view: RefCell<AccountView>,
    /// The view's URLs by their key.
    spellings: RefCell<HashMap<MergeKey, Vec<Url>>>,
    mode: WriteMode,
    on_duplicate: OnDuplicate,
}

impl<'a, P: BookmarkStore> CleanupStore<'a, P> {
    pub fn new(
        inner: &'a P,
        view: AccountView,
        mode: WriteMode,
        on_duplicate: OnDuplicate,
    ) -> Self {
        let mut spellings: HashMap<MergeKey, Vec<Url>> = HashMap::new();
        for bookmark in view.iter() {
            let key = inner.merge_key(&bookmark.url);
            let same = spellings.entry(key).or_default();
            same.push(bookmark.url.clone());
            if view.is_held_twice(&bookmark.url) {
                warn!(
                    "the account holds {} more than once, spelled differently, so cleanup \
                     leaves each as it is: {}",
                    bookmark.url,
                    inner.stored_as(&bookmark.url).join(" and ")
                );
            }
        }
        Self {
            inner,
            view: RefCell::new(view),
            spellings: RefCell::new(spellings),
            mode,
            on_duplicate,
        }
    }

    fn insert(&self, bookmark: &Bookmark) {
        self.view.borrow_mut().insert(bookmark);
        let key = self.inner.merge_key(&bookmark.url);
        let mut spellings = self.spellings.borrow_mut();
        let same = spellings.entry(key).or_default();
        if !same.contains(&bookmark.url) {
            same.push(bookmark.url.clone());
        }
    }

    fn remove(&self, url: &Url) {
        self.view.borrow_mut().remove(url);
        let key = self.inner.merge_key(url);
        if let Some(same) = self.spellings.borrow_mut().get_mut(&key) {
            same.retain(|spelling| spelling != url);
        }
    }

    /// Bring the view in step with `outcome`, of a write that stored `written`, if any.
    fn follow(&self, written: Option<&Bookmark>, outcome: WriteOutcome) -> WriteOutcome {
        if let WriteOutcome::Written(Written { deleted, .. }) = &outcome {
            if let Some(written) = written {
                self.insert(written);
            }
            for url in deleted {
                self.remove(url);
            }
        }
        outcome
    }
}

impl<P: BookmarkStore> AccountState for CleanupStore<'_, P> {
    fn resident(&self, url: &Url) -> Option<Bookmark> {
        self.view.borrow().get(url).cloned()
    }

    fn is_held_twice(&self, url: &Url) -> bool {
        self.view.borrow().is_held_twice(url)
    }

    fn spellings(&self, url: &Url) -> Vec<Url> {
        let spellings = self.spellings.borrow();
        let same = spellings.get(&self.inner.merge_key(url));
        same.cloned().unwrap_or_default()
    }

    fn snapshot(&self, keep: impl Fn(&Bookmark) -> bool) -> Vec<Bookmark> {
        let view = self.view.borrow();
        view.iter()
            .filter(|bookmark| !view.is_held_twice(&bookmark.url) && keep(bookmark))
            .cloned()
            .collect()
    }

    fn write_mode(&self) -> WriteMode {
        self.mode
    }

    fn on_duplicate(&self) -> OnDuplicate {
        self.on_duplicate
    }
}

#[warn(
    clippy::missing_trait_methods,
    reason = "a method not passed on would act as Pinboard's does"
)]
impl<P: BookmarkStore> BookmarkStore for CleanupStore<'_, P> {
    async fn add(&self, b: &Bookmark) -> Result<AddOutcome, AddError> {
        let added = if self.mode.is_dry_run() {
            AddOutcome::Written
        } else {
            self.inner.add(b).await?
        };
        if added == AddOutcome::Written {
            self.insert(b);
        }
        Ok(added)
    }

    async fn update(&self, b: &Bookmark) -> Result<UpdateOutcome> {
        let update = if self.mode.is_dry_run() {
            UpdateOutcome::Written
        } else {
            self.inner.update(b).await?
        };
        if update == UpdateOutcome::Written {
            self.insert(b);
        }
        Ok(update)
    }

    async fn move_to(&self, b: &Bookmark) -> Result<MoveOutcome> {
        let moved = if self.mode.is_dry_run() {
            MoveOutcome::Written
        } else {
            self.inner.move_to(b).await?
        };
        if moved == MoveOutcome::Written {
            self.insert(b);
        }
        Ok(moved)
    }

    async fn delete(&self, url: &Url) -> Result<()> {
        if !self.mode.is_dry_run() {
            self.inner.delete(url).await?;
        }
        self.remove(url);
        Ok(())
    }

    async fn apply_update(&self, update: &Bookmark, old_url: Option<&Url>) -> WriteOutcome {
        let outcome = if self.mode.is_dry_run() {
            self.inner.preview_merge(update, old_url.as_slice());
            WriteOutcome::Written(Written::previewed(&update.url, old_url.as_slice()))
        } else {
            self.inner.apply_update(update, old_url).await
        };
        self.follow(Some(update), outcome)
    }

    async fn apply_move(&self, moved: &Bookmark, old_url: &Url) -> WriteOutcome {
        let outcome = if self.mode.is_dry_run() {
            self.inner.preview_merge(moved, &[old_url]);
            WriteOutcome::Written(Written::previewed(&moved.url, &[old_url]))
        } else {
            self.inner.apply_move(moved, old_url).await
        };
        self.follow(Some(moved), outcome)
    }

    async fn apply_merge(&self, update: &Bookmark, old_urls: &[&Url]) -> WriteOutcome {
        let outcome = if self.mode.is_dry_run() {
            self.inner.preview_merge(update, old_urls);
            WriteOutcome::Written(Written::previewed(&update.url, old_urls))
        } else {
            self.inner.apply_merge(update, old_urls).await
        };
        self.follow(Some(update), outcome)
    }

    async fn apply_absorb(&self, target: &Bookmark, old_urls: &[&Url]) -> WriteOutcome {
        let outcome = if self.mode.is_dry_run() {
            self.inner.preview_merge(target, old_urls);
            WriteOutcome::Written(Written::previewed(&target.url, old_urls))
        } else {
            self.inner.apply_absorb(target, old_urls).await
        };
        self.follow(None, outcome)
    }

    fn preview_merge(&self, update: &Bookmark, old_urls: &[&Url]) {
        self.inner.preview_merge(update, old_urls);
    }

    fn merge_key(&self, url: &Url) -> MergeKey {
        self.inner.merge_key(url)
    }

    fn stored_as(&self, url: &Url) -> Vec<String> {
        self.inner.stored_as(url)
    }

    fn tag_case(&self) -> TagCase {
        self.inner.tag_case()
    }

    fn overwrites(&self) -> bool {
        self.inner.overwrites()
    }

    fn is_archived(&self, url: &Url) -> bool {
        self.inner.is_archived(url)
    }

    fn conflict_at(&self, target: &Url, moving: &[&Url]) -> Option<String> {
        self.inner.conflict_at(target, moving)
    }

    fn has_given_up(&self) -> bool {
        self.inner.has_given_up()
    }

    async fn absorb_objection(&self, absorbed: Absorption<'_>) -> Result<Option<String>> {
        self.inner.absorb_objection(absorbed).await
    }

    async fn planned_tags(&self, stored: &Bookmark, planned: &Bookmark) -> Tags {
        self.inner.planned_tags(stored, planned).await
    }

    fn write_objection(&self, b: &Bookmark) -> Option<String> {
        self.inner.write_objection(b)
    }

    fn note_for_sources(&self, stored: &Bookmark) -> String {
        self.inner.note_for_sources(stored)
    }

    fn may_convert(&self, stored: &Bookmark) -> bool {
        self.inner.may_convert(stored)
    }

    fn planned_note(&self, stored: &Bookmark, planned: String, own: Option<&str>) -> String {
        self.inner.planned_note(stored, planned, own)
    }

    fn moves_note(&self, stored: &Bookmark, note: &str) -> Option<[&'static str; 2]> {
        self.inner.moves_note(stored, note)
    }

    fn note_to_merge(&self, note: &str, lead: &str) -> String {
        self.inner.note_to_merge(note, lead)
    }

    fn fit_new(&self, b: Bookmark) -> Bookmark {
        self.inner.fit_new(b)
    }

    fn cuts_notes(&self) -> bool {
        self.inner.cuts_notes()
    }

    fn fit(&self, b: Bookmark) -> Bookmark {
        self.inner.fit(b)
    }

    fn kept_of_cut<'n>(&self, note: &'n str) -> Option<&'n str> {
        self.inner.kept_of_cut(note)
    }

    fn warn_cut_tags(&self, b: &Bookmark) {
        self.inner.warn_cut_tags(b);
    }

    fn can_write(&self, b: &Bookmark) -> Result<(), TooLongToSend> {
        self.inner.can_write(b)
    }
}

#[cfg(test)]
mod tests;
