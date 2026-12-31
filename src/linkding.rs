//! The linkding client: every bookmark of one user, archived ones included, adding a new
//! one, never over one already there, and rewriting those there ([`cleanup`]).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{anyhow, bail, Context, Result};
use log::{debug, warn};
use reqwest::header::{HeaderValue, AUTHORIZATION};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use time::OffsetDateTime;
use url::Url;

use crate::backup::{BackupDump, BackupSource, ExportBookmark, RawKind, RawSink, PRIMARY_STREAM};
use crate::bookmark::{AddError, AddOutcome, Bookmark, MergeKey};
use crate::config::{LinkdingAccount, LinkdingDefaults, NoteField, NoteTarget, QuoteStyle};
use crate::http::{
    backoff_if_transient, client_builder, error_with_body, redact, LinearBackoff, RetryingClient,
    Verdict, ELLIPSIS, USER_AGENT,
};
use crate::secrets::SecretSpec;
use crate::source::{DedupKey, SourceError};
use crate::tags::{folded, Tags};
use crate::timefmt::{parse_rfc3339, to_rfc3339, utc_whole_seconds};

mod cleanup;
pub use cleanup::{note_to_merge, HeldByUrl};
#[cfg(test)]
pub mod fake;

const ATTEMPTS: u32 = 5;
const RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(3);
const BACKOFF: LinearBackoff = LinearBackoff::new(ATTEMPTS, RETRY_DELAY);
/// Bookmarks per request. linkding sets no maximum, but a page is one response to wait for.
const PAGE_SIZE: usize = 250;
/// More than any listing holds, to ask for a whole one at once.
const WHOLE_LISTING: usize = 1_000_000;
/// The bookmarks to ask for per request, in each read until two in a row agree. linkding
/// sorts by date alone, so bookmarks sharing one can change places between pages however
/// often they are read; a whole listing has no pages to disagree.
const PAGE_SIZES: [usize; 5] = [
    PAGE_SIZE,
    PAGE_SIZE,
    WHOLE_LISTING,
    WHOLE_LISTING,
    WHOLE_LISTING,
];

/// The most characters linkding takes in a URL, a title and a tag.
const MAX_URL_CHARS: usize = 2048;
const MAX_TITLE_CHARS: usize = 512;
pub const MAX_TAG_CHARS: usize = 64;

/// The stream archived bookmarks are backed up under, ending their file's name.
pub const ARCHIVED_STREAM: &str = "archived";

/// The two listings a user's bookmarks are split between; neither includes the other's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Listing {
    Active,
    Archived,
}

impl Listing {
    const ALL: [Self; 2] = [Self::Active, Self::Archived];

    const fn path(self) -> &'static str {
        match self {
            Self::Active => "api/bookmarks/",
            Self::Archived => "api/bookmarks/archived/",
        }
    }

    const fn stream(self) -> &'static str {
        match self {
            Self::Active => PRIMARY_STREAM,
            Self::Archived => ARCHIVED_STREAM,
        }
    }
}

/// One page of a listing. Its `next` link is left unread: it names the host linkding
/// believes it has, which may not be the one `url` reaches, and the token would go there.
#[derive(Deserialize)]
struct Page {
    /// How many bookmarks the whole listing holds.
    count: usize,
    results: Vec<Value>,
}

type Listings = Vec<(Listing, BTreeMap<i64, Value>)>;

/// Every bookmark, as [`LinkdingClient::read_all`] read it.
struct ReadAll {
    listings: Listings,
    /// The latest change made before the read began: any it missed is later.
    latest_change: Option<OffsetDateTime>,
}

fn page_query(offset: usize, limit: usize) -> Vec<(&'static str, String)> {
    vec![
        ("limit", limit.to_string()),
        ("offset", offset.to_string()),
        ("sort", "added_asc".to_owned()),
    ]
}

fn id_of(bookmark: &Value) -> Result<i64> {
    bookmark
        .get("id")
        .and_then(Value::as_i64)
        .context("a bookmark has no `id`")
}

/// When the last of `bookmarks` changed, by linkding's clock. One dated ahead of time says
/// nothing of when it was, and would hide every change until then.
fn latest_change_among<'v>(bookmarks: impl Iterator<Item = &'v Value>) -> Option<OffsetDateTime> {
    let now = OffsetDateTime::now_utc();
    bookmarks
        .filter_map(|bookmark| bookmark.get("date_modified")?.as_str())
        .filter_map(parse_rfc3339)
        .filter(|changed| *changed <= now)
        .max()
}

/// A bookmark as linkding returns it, less the fields nothing here uses.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LinkdingBookmark {
    pub url: String,
    pub title: String,
    pub description: String,
    pub notes: String,
    pub is_archived: bool,
    pub unread: bool,
    pub shared: bool,
    pub tag_names: Vec<String>,
    pub date_added: String,
}

/// What linkding stored for a write: the bookmark it made, or the one it overwrote, which
/// keeps its own URL and date.
#[derive(Deserialize)]
struct Written {
    url: String,
    date_added: String,
}

impl From<LinkdingBookmark> for ExportBookmark {
    fn from(b: LinkdingBookmark) -> Self {
        let timestamp = parse_rfc3339(&b.date_added);
        if timestamp.is_none() {
            warn!(
                "bookmark {}: unparseable date {:?}, dropping it",
                b.url, b.date_added
            );
        }
        Self {
            url: b.url,
            title: b.title,
            note: if b.notes.is_empty() {
                b.description
            } else {
                b.notes
            },
            tags: b.tag_names.into_iter().collect::<Tags>().to_vec(),
            timestamp: timestamp.and_then(to_rfc3339),
            public: b.shared,
            read_later: b.unread,
            archived: Some(b.is_archived),
            dedup_key: None,
        }
    }
}

/// How many bookmarks a user holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub active: usize,
    pub archived: usize,
}

/// The server's address from the config's `url`, ending in `/` so API paths go under it.
/// The error never quotes `text`, which may hold a password.
pub fn parse_server_url(text: &str) -> Result<Url> {
    let mut url = Url::parse(text).map_err(|e| anyhow!("isn't a URL: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("must start with `http://` or `https://`");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("must not hold a user name or password");
    }
    if url.query().is_some() || url.fragment().is_some() {
        bail!("must be the server's address, with no `?` or `#`");
    }
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    Ok(url)
}

/// How a `[[linkding]]` entry wants its bookmarks written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct WriteStyle {
    note_field: NoteField,
    quote_style: QuoteStyle,
    page_copies: bool,
}

impl WriteStyle {
    fn new(account: &LinkdingAccount, defaults: &LinkdingDefaults) -> Self {
        Self {
            note_field: account
                .note_field
                .or(defaults.note_field)
                .unwrap_or_default(),
            quote_style: account
                .quote_style
                .or(defaults.quote_style)
                .unwrap_or_default(),
            page_copies: account
                .page_copies
                .or(defaults.page_copies)
                .unwrap_or_default(),
        }
    }
}

/// What says that linkding may take two URLs for one: a new bookmark whose URL has the key
/// of a stored one's overwrites that one. It may only match too many, which leaves a bookmark
/// out. For a merge, which deletes one, see [`merge_key`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClashKey(String);

impl From<ClashKey> for DedupKey {
    fn from(key: ClashKey) -> Self {
        key.0.into()
    }
}

/// The [`ClashKey`] of the URL `text`. It drops at least what linkding's `normalize_url` does:
/// the host's case, trailing slashes and the query's order, and the odd cases below. [`Url`]
/// folds a few spellings more, so a URL may match one linkding would keep apart.
pub fn clash_key(text: &str) -> ClashKey {
    ClashKey(folded_url(text))
}

fn folded_url(text: &str) -> String {
    let text = text.trim().replace(['\t', '\n', '\r'], "");
    let (before_query, query_onward) = text.split_at(text.find(['?', '#']).unwrap_or(text.len()));
    let Some((scheme, host_onward)) = before_query.split_once("://") else {
        return text;
    };
    let (host, path) =
        host_onward.split_at(host_onward.find(['/', '\\']).unwrap_or(host_onward.len()));
    // Python splits a last segment's `;parameters` off the path before linkding drops the
    // path's trailing slashes, and drops a `;` with nothing after it. So one slash goes
    // before each `;`, and this comes before `Url` resolves a `..`, which `..;` isn't.
    let mut path = path.to_owned();
    while path.contains("/;") {
        path = path.replace("/;", ";");
    }
    let path = path.replace(';', "/;");
    let path = path.trim_end_matches(['/', ';']);
    // `Url` drops a space only from the very end, so the fragment is always there to end it.
    let end = if query_onward.contains('#') { "" } else { "#" };
    let Ok(url) = Url::parse(&format!("{scheme}://{host}{path}{query_onward}{end}")) else {
        return text;
    };
    let mut query: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    query.sort();
    format!(
        "{:?}",
        (
            url.scheme(),
            url.username(),
            // Python reads a password with no user, and port 0, as neither.
            url.password().filter(|_| !url.username().is_empty()),
            url.host_str(),
            url.port().filter(|port| *port != 0),
            url.path(),
            query,
            url.fragment().unwrap_or_default(),
        )
    )
}

/// The [`MergeKey`] of the URL `text`, which two URLs share only when linkding surely reads
/// them as one: the host's case, trailing slashes and the order of the query are all it
/// leaves out, and only from a URL with nothing odd in it. [`clash_key`] errs the other way.
pub fn merge_key(text: &str) -> MergeKey {
    MergeKey::new(surely_same(text))
}

fn surely_same(text: &str) -> String {
    let is_odd = |c: char| c.is_whitespace() || c.is_control() || matches!(c, '\\' | ';');
    if text.contains(is_odd) {
        return text.to_owned();
    }
    let (before_fragment, fragment) = text.split_at(text.find('#').unwrap_or(text.len()));
    let (address, query) = before_fragment
        .split_once('?')
        .unwrap_or((before_fragment, ""));
    let Some((scheme, host_onward)) = address.split_once("://") else {
        return text.to_owned();
    };
    let (host, path) = host_onward.split_at(host_onward.find('/').unwrap_or(host_onward.len()));
    let (name, port) = host.split_once(':').unwrap_or((host, "1"));
    let is_plain_name = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_');
    let is_plain_port = !port.starts_with(['0', '+']) && port.parse::<u16>().is_ok();
    if name.is_empty() || !name.chars().all(is_plain_name) || !is_plain_port {
        return text.to_owned();
    }
    let mut parameters: Vec<&str> = query.split('&').collect();
    parameters.sort_unstable();
    format!(
        "{scheme}://{}{}?{}{fragment}",
        host.to_ascii_lowercase(),
        path.trim_end_matches('/'),
        parameters.join("&")
    )
}

/// `title` within linkding's limit, its end cut.
fn fitted_title(title: String) -> String {
    if title.chars().count() <= MAX_TITLE_CHARS {
        return title;
    }
    let kept = title.chars().take(MAX_TITLE_CHARS - 1);
    kept.chain(ELLIPSIS.chars()).collect()
}

/// Which of linkding's limits `b` is over, for a write of it. A title and tags are cut to
/// theirs instead.
pub fn over_limit(b: &Bookmark) -> Option<String> {
    (b.url.as_str().chars().count() > MAX_URL_CHARS)
        .then(|| format!("its URL is over linkding's {MAX_URL_CHARS} characters"))
}

#[derive(Clone, Copy)]
enum Access {
    Read,
    /// linkding answers a bad token 401, so a 403 is about the bookmark sent.
    Write,
}

/// linkding saves a bookmark's tags last.
const MAYBE_UNTAGGED: &str = "linkding may have saved it without its tags";

/// Whether the request that failed with `error`, and got no answer, may have been received.
fn may_have_arrived(error: &anyhow::Error) -> bool {
    let sent = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<reqwest::Error>());
    sent.is_some_and(|error| !error.is_connect())
}

/// That `held`, if the unanswered POST of `sent` stored it, has its tags. A POST that added
/// them would replace what has been changed there since.
fn check_tagged(sent: &Saved, held: &Saved) -> Result<(), AddError> {
    let is_held = |tag: &str| held.tags.iter().any(|held| folded(held) == folded(tag));
    let mut missing = sent.tags.clone();
    missing.retain(|tag| !is_held(tag));
    if missing.is_empty() || held.added != sent.added {
        return Ok(());
    }
    Err(AddError::Refused(anyhow!(
        "linkding saved it, but failed before its tags; add them there: {}",
        missing.join(" ")
    )))
}

/// What came of a POST.
enum PostOutcome {
    Written,
    /// linkding held the URL after all, and replaced what it could of that bookmark.
    Replaced,
}

/// What tells whether a POST made the bookmark found at its URL, and made it whole.
struct Saved {
    tags: Vec<String>,
    added: Option<OffsetDateTime>,
}

/// What [`LinkdingClient::add`] goes by, each bookmark by its [`ClashKey`].
#[derive(Default)]
struct Adds {
    /// Every bookmark, read before the first write and again after one that failed.
    held: Option<HashMap<ClashKey, Saved>>,
    /// Those sent in a POST that failed and may have been stored.
    unanswered: HashMap<ClashKey, Saved>,
}

pub struct LinkdingClient {
    http: RetryingClient,
    token: String,
    server: Url,
    style: WriteStyle,
    /// Where an import writes notes. They may be a user's, which [`Self::styled`] then takes
    /// care with.
    import_notes_to: Option<NoteTarget>,
    adds: Box<RefCell<Adds>>,
    /// What [`Self::all`] read, as the writes since left it.
    records: RefCell<cleanup::Records>,
    failures: cleanup::Failures,
}

impl LinkdingClient {
    pub fn new(account: &LinkdingAccount, defaults: &LinkdingDefaults) -> Result<Self> {
        // linkding's own web server closes each connection after one answer unannounced, so
        // a second request on it fails and waits out a retry.
        Self::keeping_connections(0, account, defaults)
    }

    /// [`Self::new`] for a fake linkding, which does answer again on a connection. A test
    /// that opened one per request would use up the machine's ports.
    #[cfg(test)]
    pub fn reusing_connections(account: &LinkdingAccount) -> Self {
        Self::keeping_connections(usize::MAX, account, &LinkdingDefaults::default()).unwrap()
    }

    /// Keeps up to `idle` connections open for further requests.
    fn keeping_connections(
        idle: usize,
        account: &LinkdingAccount,
        defaults: &LinkdingDefaults,
    ) -> Result<Self> {
        let token = SecretSpec::LINKDING_TOKEN.require(None, account.token_setting())?;
        let server = parse_server_url(&account.url)
            .map_err(|problem| anyhow!("a `[[linkding]]` entry's `url` {problem}"))?;
        // A redirect is refused, since following one drops the token or takes it elsewhere.
        let http = client_builder()
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(idle)
            .build()
            .context("building HTTP client")?;
        Ok(Self {
            http: RetryingClient::new(http, BACKOFF),
            token: token.value,
            server,
            style: WriteStyle::new(account, defaults),
            import_notes_to: None,
            adds: Box::default(),
            records: RefCell::default(),
            failures: cleanup::Failures::default(),
        })
    }

    /// This client writing the notes of an import to `target`, whatever its `note_field`.
    pub const fn for_import(mut self, target: NoteTarget) -> Self {
        self.import_notes_to = Some(target);
        self
    }

    /// Every bookmark, archived ones included, but any whose URL doesn't parse.
    pub async fn all(&self) -> Result<Vec<Bookmark>> {
        let mut bookmarks = Vec::new();
        let read = self.read_all().await?;
        let mut records = cleanup::Records::up_to(read.latest_change);
        for (id, raw) in read.listings.into_iter().flat_map(|(_, held)| held) {
            let stored = self.parse(id, raw.clone())?;
            let url = Url::parse(&stored.url)
                .inspect_err(|e| {
                    warn!("skipping bookmark {id} with an unparseable URL: {e}");
                })
                .ok();
            records.read(id, url.clone(), &raw, stored.clone());
            bookmarks.extend(url.map(|url| self.bookmark(url, stored)));
        }
        self.records.replace(records);
        Ok(bookmarks)
    }

    fn bookmark(&self, url: Url, stored: LinkdingBookmark) -> Bookmark {
        Bookmark {
            url,
            title: stored.title,
            note: match self.style.note_field {
                NoteField::Notes => stored.notes,
                NoteField::Description => stored.description,
            },
            tags: stored.tag_names.into_iter().collect(),
            timestamp: parse_rfc3339(&stored.date_added),
            public: stored.shared,
            read_later: stored.unread,
        }
    }

    fn parse(&self, id: i64, stored: Value) -> Result<LinkdingBookmark> {
        serde_json::from_value(stored).map_err(|e| {
            let problem = redact(&e.to_string(), &[&self.token]);
            anyhow!("parsing bookmark {id}: {problem}")
        })
    }

    /// Add `b`, unless linkding holds its URL. linkding has no way to ask for that: it
    /// overwrites the title, notes and tags of the bookmark already there. So the first add
    /// reads every bookmark again, as the run's own read is as old as its sources' reads.
    pub async fn add(&self, b: &Bookmark) -> Result<AddOutcome, AddError> {
        if self.adds.borrow().held.is_none() {
            let held = self
                .read_held()
                .await
                .context("checking what linkding holds before writing")?;
            self.adds.borrow_mut().held = Some(held);
        }
        let key = clash_key(b.url.as_str());
        {
            let mut adds = self.adds.borrow_mut();
            let Adds { held, unanswered } = &mut *adds;
            if let Some(held) = held.as_ref().and_then(|held| held.get(&key)) {
                if let Some(sent) = unanswered.get(&key) {
                    check_tagged(sent, held)?;
                    unanswered.remove(&key);
                }
                return Ok(AddOutcome::AlreadyExists);
            }
        }
        let added = utc_whole_seconds(b.timestamp.unwrap_or_else(OffsetDateTime::now_utc))
            .context("its date can't be written")
            .map_err(AddError::Refused)?;
        let sent = Saved {
            tags: self.fit_new(b.clone()).tags.to_vec(),
            added: Some(added),
        };
        let posted = self.post(b, added).await;
        let mut adds = self.adds.borrow_mut();
        let outcome = match posted {
            Err(AddError::Service(error)) => {
                // It may have been stored all the same, and trying again would replace it.
                adds.held = None;
                adds.unanswered.insert(key, sent);
                return Err(AddError::Service(error));
            }
            posted => posted?,
        };
        adds.unanswered.remove(&key);
        adds.held.get_or_insert_default().insert(key, sent);
        drop(adds);
        match outcome {
            PostOutcome::Written => Ok(AddOutcome::Written),
            PostOutcome::Replaced => Err(AddError::Refused(anyhow!(
                "linkding already held it, saved since the run checked, and replaced its title, \
                 notes and tags"
            ))),
        }
    }

    /// Every bookmark by its [`ClashKey`]. One whose URL can't be read is an error, since a
    /// write could then replace it unnoticed.
    async fn read_held(&self) -> Result<HashMap<ClashKey, Saved>> {
        let read = self.read_all().await?;
        read.listings
            .iter()
            .flat_map(|(_, bookmarks)| bookmarks)
            .map(|(id, stored)| {
                let url = stored.get("url").and_then(Value::as_str);
                let url = url.with_context(|| format!("bookmark {id} has no readable `url`"))?;
                let tags = stored.get("tag_names").and_then(Value::as_array);
                let tags = tags.into_iter().flatten().filter_map(Value::as_str);
                let added = stored.get("date_added").and_then(Value::as_str);
                let saved = Saved {
                    tags: tags.map(str::to_owned).collect(),
                    added: added.and_then(parse_rfc3339),
                };
                Ok((clash_key(url), saved))
            })
            .collect()
    }

    /// `b` as [`Self::add`] writes it: its title and tags cut to fit, its quotes in the
    /// entry's style.
    pub fn fit_new(&self, mut b: Bookmark) -> Bookmark {
        b.title = fitted_title(b.title);
        b.tags = self.records.borrow().as_stored(&b.tags);
        b.note = self.styled(&b.note);
        b
    }

    /// What [`Self::add`] puts in `notes` and `description` for `note`; `None` is left empty.
    pub fn note_fields<'n>(&self, note: &'n str) -> (Option<&'n str>, Option<&'n str>) {
        let target = self.import_notes_to;
        match target.unwrap_or_else(|| self.style.note_field.into()) {
            NoteTarget::Notes => (Some(note), None),
            NoteTarget::Description => (None, Some(note)),
            NoteTarget::Both => (Some(note), Some(note)),
        }
    }

    /// Send `b`, dated `added`.
    async fn post(&self, b: &Bookmark, added: OffsetDateTime) -> Result<PostOutcome, AddError> {
        if let Some(why) = over_limit(b) {
            return Err(AddError::Refused(anyhow!(why)));
        }
        let Bookmark {
            title, note, tags, ..
        } = self.fit_new(b.clone());
        if title != b.title {
            warn!(
                "title of {} cut to linkding's {MAX_TITLE_CHARS} characters",
                b.url
            );
        }
        self.warn_cut_tags(b);
        let has_tags = tags.iter().next().is_some();
        let (notes, description) = self.note_fields(&note);
        let body = json!({
            "url": b.url.as_str(),
            "title": title,
            "notes": notes.unwrap_or_default(),
            "description": description.unwrap_or_default(),
            "tag_names": tags.to_vec(),
            "unread": b.read_later,
            "shared": b.public,
            "date_added": to_rfc3339(added),
        });

        let endpoint = self.endpoint(Listing::Active)?;
        // linkding looks only at whether these are there, not at their values.
        let mut query = vec![("disable_scraping", "true")];
        if !self.style.page_copies {
            query.push(("disable_html_snapshot", "true"));
        }
        let authorization = self.authorization()?;
        let resp = self
            .http
            .send(endpoint.as_str(), || {
                self.http
                    .post(endpoint.clone())
                    .header(AUTHORIZATION, authorization)
                    .query(&query)
                    .json(&body)
            })
            .await
            .map_err(|error| {
                if has_tags && may_have_arrived(&error) {
                    error.context(MAYBE_UNTAGGED)
                } else {
                    error
                }
            })?;
        let status = resp.status();
        let stored: Written =
            self.answer(&endpoint, resp, Access::Write)
                .await
                .map_err(|error| match status {
                    StatusCode::FORBIDDEN => AddError::RefusedForNow(error),
                    _ if status.is_server_error() && has_tags => {
                        AddError::Service(error.context(MAYBE_UNTAGGED))
                    }
                    _ => AddError::for_status(status, error),
                })?;
        // A retry of a lost answer finds what the first attempt stored, which matches.
        let is_new =
            stored.url == b.url.as_str() && parse_rfc3339(&stored.date_added) == Some(added);
        Ok(if is_new {
            PostOutcome::Written
        } else {
            PostOutcome::Replaced
        })
    }

    fn endpoint(&self, listing: Listing) -> Result<Url> {
        self.server
            .join(listing.path())
            .context("building the linkding URL")
    }

    fn authorization(&self) -> Result<HeaderValue> {
        let mut authorization = HeaderValue::try_from(format!("Token {}", self.token))
            .context("the linkding token holds characters a header can't")?;
        authorization.set_sensitive(true);
        Ok(authorization)
    }

    /// Error if linkding doesn't store the date a new bookmark is given, as before 1.45.0. It
    /// takes the date and answers with the time of the write instead, so each bookmark would
    /// be written with a wrong one before that shows.
    ///
    /// linkding is asked what a POST takes, not for its version, which a fork can number its
    /// own way. When something before it answers instead, that is only warned of, as is a 501,
    /// which like a 405 says that the method isn't known. Any other failure of the server's,
    /// or no answer, may pass and is an error.
    pub async fn check_takes_dates(&self) -> Result<()> {
        let answer = self.ignores_dates().await.context(
            "couldn't learn whether this linkding stores the date it is given, which one older \
             than 1.45.0 doesn't",
        )?;
        match answer {
            Ok(Some(false)) => {}
            Ok(Some(true)) => bail!(
                "this linkding doesn't store the date it is given; update it to 1.45.0 or newer"
            ),
            answer => {
                warn!(
                    "linkding didn't say whether it stores the date it is given; one older than \
                     1.45.0 dates every new bookmark at the time of the run"
                );
                if let Err(e) = answer {
                    debug!("asking linkding what it stores: {e:#}");
                }
            }
        }
        Ok(())
    }

    /// Whether linkding ignores the date of a new bookmark, if it says: the inner error is an
    /// answer that doesn't, the outer one no answer or a server's failure, which a 501 isn't.
    async fn ignores_dates(&self) -> Result<Result<Option<bool>>> {
        let is_unknown_method =
            |resp: &reqwest::Response| resp.status() == StatusCode::NOT_IMPLEMENTED;
        let classify = |resp: &reqwest::Response| {
            if is_unknown_method(resp) {
                Verdict::Done
            } else {
                backoff_if_transient(resp)
            }
        };
        let endpoint = self.endpoint(Listing::Active)?;
        let authorization = self.authorization()?;
        let resp = self
            .http
            .send_with(endpoint.as_str(), classify, || {
                self.http
                    .request(Method::OPTIONS, endpoint.clone())
                    .header(AUTHORIZATION, authorization)
            })
            .await?;
        let is_failing = resp.status().is_server_error() && !is_unknown_method(&resp);
        let taken: Result<Value> = self.answer(&endpoint, resp, Access::Read).await;
        match taken {
            Ok(taken) => {
                let is_read_only = taken.pointer("/actions/POST/date_added/read_only");
                Ok(Ok(is_read_only.and_then(Value::as_bool)))
            }
            Err(e) if is_failing || e.chain().any(|cause| cause.is::<reqwest::Error>()) => Err(e),
            Err(e) => Ok(Err(e)),
        }
    }

    /// How many bookmarks the user holds, without reading them.
    pub async fn counts(&self) -> Result<Counts> {
        Ok(Counts {
            active: self.page(Listing::Active, 0, 1).await?.count,
            archived: self.page(Listing::Archived, 0, 1).await?.count,
        })
    }

    async fn page(&self, listing: Listing, offset: usize, limit: usize) -> Result<Page> {
        let endpoint = self.endpoint(listing)?;
        let resp = self.get(&endpoint, &page_query(offset, limit)).await?;
        self.answer(&endpoint, resp, Access::Read).await
    }

    async fn get(
        &self,
        endpoint: &Url,
        query: &[(&'static str, String)],
    ) -> Result<reqwest::Response> {
        let authorization = self.authorization()?;
        self.http
            .send(endpoint.as_str(), || {
                self.http
                    .get(endpoint.clone())
                    .header(AUTHORIZATION, authorization)
                    .query(query)
            })
            .await
    }

    /// The JSON `endpoint` answered, else an error saying what to check.
    async fn answer<T: DeserializeOwned>(
        &self,
        endpoint: &Url,
        resp: reqwest::Response,
        access: Access,
    ) -> Result<T> {
        let status = resp.status();
        let what = format!("{endpoint} returned {status}");
        if status.is_redirection() {
            bail!("{what}, a redirect; set `url` to the address it leads to");
        }
        let body = resp
            .text()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("reading {endpoint}"))?;
        if !status.is_success() {
            let advice = match (status, access) {
                (StatusCode::UNAUTHORIZED, _) | (StatusCode::FORBIDDEN, Access::Read) => {
                    ", so check the token"
                }
                (StatusCode::NOT_FOUND, _) => ", so check `url`",
                _ => "",
            };
            return Err(error_with_body(
                &format!("{what}{advice}"),
                &body,
                &[&self.token],
            ));
        }
        serde_json::from_str(&body).map_err(|e| {
            error_with_body(
                &format!(
                    "{endpoint} answered something other than bookmarks (line {}, \
                     column {})",
                    e.line(),
                    e.column()
                ),
                &body,
                &[&self.token],
            )
        })
    }

    /// Every bookmark of `listing` by id, or `None` if the ids read don't match its count.
    async fn read_listing(
        &self,
        listing: Listing,
        page_size: usize,
    ) -> Result<Option<BTreeMap<i64, Value>>> {
        let mut bookmarks = BTreeMap::new();
        let mut offset = 0;
        loop {
            let page = self.page(listing, offset, page_size).await?;
            offset += page.results.len();
            let is_last = page.results.is_empty() || offset >= page.count;
            for bookmark in page.results {
                bookmarks.insert(id_of(&bookmark)?, bookmark);
            }
            if is_last {
                return Ok((bookmarks.len() == page.count).then_some(bookmarks));
            }
        }
    }

    /// Every bookmark, each listing on its own. A bookmark added, deleted, moved or archived
    /// during a read can hide another from it, and several such changes can cancel out in
    /// every count, so a read is believed only once the next one finds the same bookmarks.
    async fn read_all(&self) -> Result<ReadAll> {
        let mut previous_ids: Option<Vec<BTreeSet<i64>>> = None;
        let mut latest_change = None;
        for page_size in PAGE_SIZES {
            let read = self.read_all_once(page_size).await?;
            let ids = read.as_ref().map(|listings| {
                listings
                    .iter()
                    .map(|(_, bookmarks)| bookmarks.keys().copied().collect())
                    .collect()
            });
            if let Some(listings) = read {
                if ids == previous_ids {
                    return Ok(ReadAll {
                        listings,
                        latest_change,
                    });
                }
                let all = listings.iter().flat_map(|(_, held)| held.values());
                latest_change = latest_change_among(all);
            }
            debug!("no two reads of the bookmarks agree yet");
            previous_ids = ids;
        }
        bail!("the bookmarks kept changing while they were read; try again later")
    }

    async fn read_all_once(&self, page_size: usize) -> Result<Option<Listings>> {
        let mut listings = Vec::new();
        for listing in Listing::ALL {
            let Some(bookmarks) = self.read_listing(listing, page_size).await? else {
                return Ok(None);
            };
            listings.push((listing, bookmarks));
        }
        Ok(Some(listings))
    }
}

impl BackupSource for LinkdingClient {
    async fn dump(&self) -> Result<BackupDump, SourceError> {
        let ReadAll { listings, .. } = self.read_all().await?;
        let mut sink = RawSink::collecting();
        let mut records = Ok(Vec::new());
        for (listing, bookmarks) in listings {
            let body = serde_json::to_string(&bookmarks.values().collect::<Vec<_>>())
                .context("writing bookmarks")?;
            sink.push(listing.stream(), RawKind::Json, &body);
            let parsed = bookmarks
                .into_iter()
                .map(|(id, bookmark)| self.parse(id, bookmark).map(ExportBookmark::from))
                .collect::<Result<Vec<_>>>();
            records = records.and_then(|mut all: Vec<ExportBookmark>| {
                all.extend(parsed?);
                Ok(all)
            });
        }
        Ok(sink.into_dump(records))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use proptest::prelude::*;

    use super::*;
    use crate::test_support::stored_at;

    #[test]
    fn a_server_url_takes_a_path_and_ends_in_a_slash() {
        for (text, wanted) in [
            ("https://links.example.com", "https://links.example.com/"),
            ("http://10.0.0.2:9090/", "http://10.0.0.2:9090/"),
            (
                "https://example.com/linkding",
                "https://example.com/linkding/",
            ),
        ] {
            assert_eq!(parse_server_url(text).unwrap().as_str(), wanted);
        }
    }

    #[test]
    fn a_write_style_comes_from_the_entry_then_the_defaults() {
        let defaults = LinkdingDefaults {
            note_field: Some(NoteField::Description),
            quote_style: Some(QuoteStyle::Html),
            page_copies: Some(true),
            ..LinkdingDefaults::default()
        };
        let entry = LinkdingAccount {
            note_field: Some(NoteField::Notes),
            quote_style: Some(QuoteStyle::Markdown),
            page_copies: Some(false),
            ..LinkdingAccount::default()
        };
        let built_in = WriteStyle {
            note_field: NoteField::Notes,
            quote_style: QuoteStyle::Markdown,
            page_copies: false,
        };
        let from_defaults = WriteStyle {
            note_field: NoteField::Description,
            quote_style: QuoteStyle::Html,
            page_copies: true,
        };
        let (no_entry, no_defaults) = (LinkdingAccount::default(), LinkdingDefaults::default());
        assert_eq!(WriteStyle::new(&no_entry, &no_defaults), built_in);
        assert_eq!(WriteStyle::new(&no_entry, &defaults), from_defaults);
        assert_eq!(WriteStyle::new(&entry, &defaults), built_in);
    }

    #[test]
    fn a_merge_takes_only_urls_linkding_surely_reads_as_one() {
        for [one, other] in [
            ["https://example.com/a", "https://EXAMPLE.com/a//"],
            ["https://example.com", "https://example.com/"],
            ["https://example.com:81/a", "https://Example.com:81/a/"],
            [
                "https://example.com/?b=2&a=%20",
                "https://example.com?a=%20&b=2",
            ],
        ] {
            assert_eq!(merge_key(one), merge_key(other), "{one} {other}");
        }
        for [one, other] in [
            ["https://example.com/a", "http://example.com/a"],
            ["https://example.com/a", "https://example.com/a#part"],
            ["https://example.com/a", "https://example.com/a/b"],
            ["https://example.com/a", "https://example.com/A"],
            ["https://EXAMPLE.com:99999/", "https://example.com:99999/"],
            ["https://User@example.com/", "https://user@example.com/"],
            // Python drops both of these from the end of the second alone.
            ["https://example.com/a /", "https://example.com/a "],
            [
                "https://example.com/a\u{1f}/",
                "https://example.com/a\u{1f}",
            ],
        ] {
            assert_ne!(merge_key(one), merge_key(other), "{one} {other}");
        }
    }

    /// linkding keeps the first of these apart, and reads the last ones as one only once
    /// decoded.
    #[test]
    fn an_add_takes_more_urls_for_one_than_a_merge() {
        for [one, other] in [
            ["https://example.com/a", "https://example.com:443/a"],
            ["https://example.com/a", "https://example.com/b/../a"],
            ["https://example.com/a%20b", "https://example.com/a b"],
            ["https://example.com/%C3%A9", "https://example.com/\u{e9}"],
            ["https://example.com/a/b", "https://example.com/a\\b"],
            [
                "https://xn--bcher-kva.example/",
                "https://b\u{fc}cher.example/",
            ],
            ["http://127.0.0.1/", "http://127.1/"],
            ["https://example.com/a", "https://example.com/a;"],
            [
                "https://example.com/a?q=a+b",
                "https://example.com/a?q=a%20b",
            ],
        ] {
            assert_eq!(clash_key(one), clash_key(other), "{one} {other}");
            assert_ne!(merge_key(one), merge_key(other), "{one} {other}");
        }
    }

    /// The linkding VM test holds the same pairs against linkding's own `normalize_url`.
    #[test]
    fn urls_linkding_reads_as_one_have_one_clash_key() {
        #[derive(Deserialize)]
        struct Pairs {
            same: Vec<Vec<String>>,
            apart: Vec<Vec<String>>,
        }
        let Pairs { same, apart } =
            serde_json::from_str(include_str!("linkding/url_pairs.json")).unwrap();
        let keys = |urls: &[String]| -> HashSet<ClashKey> {
            urls.iter().map(|url| clash_key(url)).collect()
        };
        for urls in same {
            assert_eq!(keys(&urls).len(), 1, "{urls:?}");
        }
        for urls in apart {
            assert_eq!(keys(&urls).len(), urls.len(), "{urls:?}");
        }
    }

    /// A client of a linkding that holds a bookmark with `tags`.
    fn holding_tags(tags: &[String]) -> LinkdingClient {
        let client = LinkdingClient::reusing_connections(&LinkdingAccount {
            url: "http://127.0.0.1:9".into(),
            token: Some("SECRET".into()),
            ..LinkdingAccount::default()
        });
        let held = LinkdingBookmark {
            url: "https://example.com".into(),
            title: String::new(),
            description: String::new(),
            notes: String::new(),
            is_archived: false,
            unread: false,
            shared: false,
            tag_names: tags.to_vec(),
            date_added: "2020-01-02T03:04:05Z".into(),
        };
        client
            .records
            .borrow_mut()
            .read(1, None, &Value::Null, held);
        client
    }

    fn tagged(tags: Tags) -> Bookmark {
        Bookmark {
            tags,
            ..stored_at("https://example.com/new")
        }
    }

    /// Else the plan would differ from what linkding stores, and be written again every run.
    #[test]
    fn a_tag_is_fitted_to_the_spelling_linkding_keeps_for_it() {
        for (held, tag) in [
            ("\u{b5}-ziq", "\u{3bc}-ziq"),
            (
                "\u{3bb}\u{3cc}\u{3b3}\u{3bf}\u{3c3}",
                "\u{39b}\u{3cc}\u{3b3}\u{3bf}\u{3c2}",
            ),
        ] {
            let client = holding_tags(&[held.to_owned()]);
            let both = tagged(vec![tag.to_owned(), held.to_owned()].into());
            assert_eq!(client.fit(both).tags, [held]);
        }
    }

    #[test]
    fn a_long_tag_is_cut_to_64_characters_and_kept_once_whatever_its_case() {
        let e = |length: usize| "é".repeat(length);
        let upper = "É".repeat(64);
        let users = format!("{}-of-mine", "u".repeat(64));
        for (held, tags, wanted) in [
            (vec![], vec![e(64)], vec![e(64)]),
            (vec![], vec![e(65)], vec![e(64)]),
            // linkding trims a tag, so a space the cut leaves at its end would be gone.
            (vec![], vec![format!("{}\tmore", e(63))], vec![e(63)]),
            (
                vec![],
                vec![format!("{}a", e(64)), "x".into(), format!("{}b", e(64))],
                vec![e(64), "x".into()],
            ),
            (vec![], vec![upper.clone(), e(65)], vec![upper.clone()]),
            (vec![upper.clone()], vec![e(65)], vec![upper]),
            // A user can have one over the limit on a bookmark, as linkding on SQLite takes it.
            (vec![users.clone()], vec![users.clone()], vec![users]),
        ] {
            let client = holding_tags(&held);
            let bookmark = tagged(tags.into());
            assert_eq!(client.fit(bookmark.clone()).tags, wanted);
            assert_eq!(client.fit_new(bookmark).tags, wanted);
        }
    }

    proptest! {
        #![proptest_config(crate::test_support::proptest_config())]

        #[test]
        fn fitted_tags_are_within_the_limit_or_the_users_and_fitting_again_changes_none(
            held in prop::collection::vec("[aAé]{62,67}", 0..3),
            tags in prop::collection::vec(
                prop_oneof![any::<String>(), "[aAéÉ]{62,67}", "[aA ,\t]{60,70}"],
                0..8,
            ),
        ) {
            let client = holding_tags(&held);
            let fitted = client.fit(tagged(tags.into()));
            for tag in &fitted.tags {
                prop_assert!(tag.chars().count() <= 64 || held.contains(tag), "{tag:?}");
            }
            let distinct: HashSet<String> =
                fitted.tags.iter().map(|tag| folded(tag)).collect();
            prop_assert_eq!(distinct.len(), fitted.tags.iter().count());
            prop_assert_eq!(&client.fit(fitted.clone()), &fitted);
            prop_assert_eq!(client.fit_new(fitted.clone()).tags, fitted.tags);
        }
    }

    #[test]
    fn a_note_is_the_notes_or_else_the_description() {
        for (notes, wanted) in [("notes", "notes"), ("", "description")] {
            let record = ExportBookmark::from(LinkdingBookmark {
                url: "https://example.com".into(),
                title: String::new(),
                description: "description".into(),
                notes: notes.into(),
                is_archived: false,
                unread: false,
                shared: false,
                tag_names: vec![],
                date_added: "2020-01-02T03:04:05Z".into(),
            });
            assert_eq!(record.note, wanted);
        }
    }

    #[test]
    fn a_server_url_that_cannot_be_one_is_refused_unquoted() {
        for text in [
            "",
            "SECRET.example.com",
            "ftp://SECRET.example.com",
            "https://me:SECRET@example.com",
            "https://SECRET@example.com",
            "https://example.com/?token=SECRET",
            "https://example.com/#SECRET",
        ] {
            let error = parse_server_url(text).expect_err(text).to_string();
            assert!(!error.contains("SECRET"), "{error}");
        }
    }
}

#[cfg(test)]
mod net_tests;
