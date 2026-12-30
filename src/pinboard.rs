//! The Pinboard client: `posts/add`, `posts/all` and `posts/delete`, paced and retried.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use log::{debug, info, warn};
use reqwest::StatusCode;
use serde::Deserialize;
use time::OffsetDateTime;
use url::Url;

use crate::backup::{BackupDump, BackupSource, ExportBookmark, RawKind, RawPage, PRIMARY_STREAM};
use crate::bookmark::{
    warn_note_cut, AddError, AddOutcome, Bookmark, BookmarkStore, MoveOutcome, TooLongToSend,
    UpdateOutcome,
};
use crate::http::{
    answered_a_retry, backoff_if_transient, client_builder, error_with_body, read_body, redact,
    retry_after, LinearBackoff, RetryingClient, Verdict, REDACTED, USER_AGENT,
};
use crate::source::SourceError;
use crate::tags::Tags;

const PINBOARD_BASE: &str = "https://api.pinboard.in/v1";

/// The wait between writes, a 414's retry included (Pinboard asks for ~3s between calls).
pub const RATE_LIMIT: Duration = Duration::from_secs(3);
/// Pinboard answers `posts/all` once in this time, and refuses it with a 429 until then.
const POSTS_ALL_INTERVAL: Duration = Duration::from_mins(5);
/// The least wait before asking for a refused `posts/all` again, however soon Pinboard's
/// `Retry-After` allows it.
const POSTS_ALL_MIN_WAIT: Duration = Duration::from_secs(30);
/// 5 tries, each retry waiting at least the ~3s Pinboard asks for.
const BACKOFF: LinearBackoff = LinearBackoff::new(5, RATE_LIMIT);

/// The budget `extended` (the notes) is trimmed to: `posts/add` is a GET, so this is the
/// whole encoded URL, scheme and host included. Other fields are never trimmed; when they
/// alone are over it, see [`PinboardClient::fit_extended`]. The margin under
/// [`PINBOARD_URL_LIMIT`] absorbs a small change on Pinboard's side, and [`Purpose`]
/// decides a 414 anyway.
const MAX_URL_BYTES: usize = 8100;
/// The longest `posts/add` URL Pinboard takes, encoded, scheme and host included: its nginx
/// caps the request line (8201 bytes passed and 8202 got a 414, measured 2026-11-04).
pub const PINBOARD_URL_LIMIT: usize = 8201;
/// What a bookmark can be too long for, as messages name it: `posts/add` takes one as its URL.
pub const REQUEST_URL: &str = "Pinboard's request URL";
/// The 414 retry's floor: below it, the 414 is returned.
const MIN_URL_BYTES: usize = 500;
/// Ends a trimmed `extended`, so the cut shows in the bookmark.
pub const TRUNCATION_MARKER: &str = "… [truncated]";

/// What a `posts/add` is for, which decides its `replace` and what it does on a 414 anyway.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// A new bookmark: one saved at its URL since the run read the account is kept
    /// (`replace=no`). On a 414, halve the budget and retry ([`halved`]), since nothing
    /// stored can be lost.
    Add,
    /// A rewrite of a stored one (`replace=yes`). On a 414, write nothing: a note shorter
    /// than `fit` keeps would cut text the store accepted, and a merge judged against the
    /// longer note would then delete what it absorbed.
    Update,
    /// The rewrite of one that moves to this URL: as [`Self::Update`], but one saved there
    /// since the run read the account is kept (`replace=no`).
    Move,
}

/// What came of a `posts/add`.
enum PostOutcome {
    Written,
    TooLong,
    /// Refused by `replace=no`.
    AlreadyExists,
    /// Refused by `replace=no` on a retry, so an earlier attempt may have written it.
    Unconfirmed,
}

/// The `result_code` of a `replace=no` for a URL the account holds.
const ALREADY_EXISTS: &str = "item already exists";
/// The `result_code` of a failure Pinboard doesn't explain, which may be its own; any other
/// says what is wrong with the bookmark.
const UNEXPLAINED: &str = "something went wrong";

fn is_untitled(b: &Bookmark) -> bool {
    b.title.trim().is_empty()
}

/// Half of `budget`, or `None` below [`MIN_URL_BYTES`].
fn halved(budget: usize) -> Option<usize> {
    let half = budget / 2;
    (half >= MIN_URL_BYTES).then_some(half)
}

/// `post_add` giving up the write to `url`, unsent, for `why`.
fn unfittable(url: &Url, why: &str, purpose: Purpose) -> Result<PostOutcome, AddError> {
    match purpose {
        Purpose::Update | Purpose::Move => {
            debug!("{url}: {why}; nothing written");
            Ok(PostOutcome::TooLong)
        }
        Purpose::Add => Err(AddError::Refused(anyhow!("{why}"))),
    }
}

/// A `dt` of the length every `dt` has, for measuring a write that sends none.
const DT_PLACEHOLDER: &str = "1970-01-01T00:00:00Z";

#[derive(Deserialize)]
struct AddResponse {
    result_code: String,
}

impl AddResponse {
    /// `Ok` when Pinboard reports `done`, else [`redacted_error`] of `what` and the code.
    fn into_result(self, what: &str, auth_token: &str) -> Result<()> {
        if self.result_code == "done" {
            return Ok(());
        }
        Err(redacted_error(what, &self.result_code, auth_token))
    }
}

/// A bookmark as `posts/all` returns it, converted to [`Bookmark`] on read; nothing outside
/// this module handles the wire form.
#[derive(Debug, Clone, Deserialize)]
pub struct PinboardBookmark {
    #[serde(rename = "href")]
    pub url: String,
    #[serde(default, deserialize_with = "text_or_empty")]
    pub description: String,
    #[serde(default, deserialize_with = "text_or_empty")]
    pub extended: String,
    /// Space-separated.
    #[serde(default, deserialize_with = "text_or_empty")]
    pub tags: String,
    /// ISO 8601.
    #[serde(default, deserialize_with = "text_or_empty")]
    pub time: String,
    #[serde(default, deserialize_with = "text_or_empty")]
    pub shared: String,
    #[serde(default, deserialize_with = "text_or_empty")]
    pub toread: String,
}

/// Pinboard has answered `false` and `null` for an empty text.
fn text_or_empty<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged, expecting = "expected a string, `false` or `null`")]
    enum Answered {
        Text(String),
        Flag(bool),
        Nothing(()),
    }
    match Answered::deserialize(deserializer)? {
        Answered::Text(text) => Ok(text),
        Answered::Flag(false) | Answered::Nothing(()) => Ok(String::new()),
        Answered::Flag(true) => Err(serde::de::Error::custom(
            "expected a string, `false` or `null`",
        )),
    }
}

/// A wire bookmark whose `href` doesn't parse as a URL.
#[derive(Debug, thiserror::Error)]
#[error("unparseable URL {href}: {source}")]
pub struct UnparseableHref {
    href: String,
    source: url::ParseError,
}

impl TryFrom<PinboardBookmark> for Bookmark {
    /// Fails only on an unparseable `href`. An unparseable `time` becomes `None` (logged)
    /// instead: dropping the bookmark would make sync re-add the URL and reset its fields.
    type Error = UnparseableHref;
    fn try_from(b: PinboardBookmark) -> Result<Self, Self::Error> {
        let url = match Url::parse(&b.url) {
            Ok(url) => url,
            Err(source) => {
                return Err(UnparseableHref {
                    href: b.url,
                    source,
                })
            }
        };
        let timestamp = if b.time.is_empty() {
            None
        } else {
            let parsed = crate::timefmt::parse_rfc3339(&b.time);
            if parsed.is_none() {
                warn!(
                    "bookmark {url}: unparseable creation time {:?}, dropping date",
                    b.time
                );
            }
            parsed
        };
        Ok(Self {
            url,
            title: b.description,
            note: b.extended,
            tags: Tags::parse(&b.tags),
            timestamp,
            public: b.shared == "yes",
            read_later: b.toread == "yes",
        })
    }
}

pub struct PinboardClient {
    http: RetryingClient,
    /// `username:TOKEN`.
    auth_token: String,
    /// The pause between successive `posts/add` and `posts/delete` calls.
    rate_limit: Duration,
    /// Set by the first write, so [`Self::pace`] spaces only later ones. The futures aren't
    /// `Send`, so a `Cell` is enough.
    wrote: Cell<bool>,
    /// The `href` of each bookmark read, by its parsed URL, which several can share. Pinboard
    /// knows the bookmark only by that: any other spelling would add a second one.
    hrefs: RefCell<HashMap<Url, Vec<String>>>,
    /// e.g. `https://api.pinboard.in/v1`.
    base: String,
}

impl PinboardClient {
    pub fn new(auth_token: String, rate_limit: Duration) -> Result<Self> {
        Self::build(
            auth_token,
            rate_limit,
            PINBOARD_BASE.to_owned(),
            client_builder(),
        )
    }

    fn build(
        auth_token: String,
        rate_limit: Duration,
        base: String,
        http: reqwest::ClientBuilder,
    ) -> Result<Self> {
        let http = http
            .user_agent(USER_AGENT)
            // Followed, a redirect would tell its target the token, in the `Referer`.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("building HTTP client")?;
        Ok(Self {
            http: RetryingClient::new(http, BACKOFF),
            auth_token,
            rate_limit,
            wrote: Cell::new(false),
            hrefs: RefCell::default(),
            base,
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{path}", self.base)
    }

    /// Pause before each `posts/add` and `posts/delete` after the first, a 414's retry
    /// included: a failed attempt still hit the API.
    async fn pace(&self) {
        if self.wrote.get() {
            crate::http::sleep(self.rate_limit).await;
        }
        self.wrote.set(true);
    }

    /// Every bookmark in the account (`posts/all`).
    pub async fn all(&self) -> Result<Vec<Bookmark>> {
        Ok(self.all_and_unreadable().await?.0)
    }

    /// [`Self::all`], and how many more there are whose URL can't be read, each logged.
    pub async fn all_and_unreadable(&self) -> Result<(Vec<Bookmark>, usize)> {
        let resp = self.get_posts_all("no").await?;
        let body = read_body(resp, true, || "reading posts/all".to_owned()).await?;
        let wire: Vec<PinboardBookmark> =
            serde_json::from_str(&body).context("parsing posts/all")?;
        let answered = wire.len();
        let mut hrefs: HashMap<Url, Vec<String>> = HashMap::new();
        for PinboardBookmark { url: href, .. } in &wire {
            if let Ok(url) = Url::parse(href) {
                hrefs.entry(url).or_default().push(href.clone());
            }
        }
        self.hrefs.replace(hrefs);
        let bookmarks = wire_to_bookmarks(wire);
        let unreadable = answered - bookmarks.len();
        Ok((bookmarks, unreadable))
    }

    /// `url` as Pinboard holds it, if it does.
    fn href(&self, url: &Url) -> String {
        let hrefs = self.hrefs.borrow();
        let held = hrefs.get(url).and_then(|same| same.first());
        held.map_or(url.as_str(), String::as_str).into()
    }

    /// `posts/add` with `public`/`read_later` as `shared`/`toread`, `timestamp` as `dt`, and
    /// `extended` trimmed to fit ([`Self::fitted_note`]); `replace` and what a 414 does are
    /// `purpose`'s call. Nothing is sent ([`unfittable`]) when the URL is over the limit
    /// even with no note.
    async fn post_add(&self, b: &Bookmark, purpose: Purpose) -> Result<PostOutcome, AddError> {
        if let Err(too_long_to_send) = self.can_write(b) {
            let why = format!(
                "the posts/add URL without the note is {} bytes, over Pinboard's {}-byte \
                 limit, so cutting the note can't fit it",
                too_long_to_send.without_note, too_long_to_send.limit
            );
            return unfittable(&b.url, &why, purpose);
        }
        let tags = b.tags.joined();
        let dt = b.timestamp.and_then(crate::timefmt::to_pinboard_dt);
        let href = self.href(&b.url);
        let fixed = self.add_params(b, &href, &tags, dt.as_deref());
        let endpoint = self.url("posts/add");
        let measured_without_note = self.measured(b, |fixed| self.add_url_len(fixed, ""));

        let mut budget = MAX_URL_BYTES;
        loop {
            self.pace().await;
            let extended = self.fitted_note(b, budget);
            let mut params = fixed.clone();
            params.push(("extended", extended.as_str()));
            let replace = if purpose == Purpose::Update {
                "yes"
            } else {
                "no"
            };
            params.push(("replace", replace));

            let resp = self
                .http
                .send(&endpoint, || self.http.get(&endpoint).query(&params))
                .await?;

            if resp.status() == StatusCode::URI_TOO_LONG {
                match (purpose, halved(budget)) {
                    (Purpose::Update | Purpose::Move, _) => {
                        debug!(
                            "Pinboard refused the posts/add URL of {} as too long (414); \
                             nothing written",
                            b.url
                        );
                        return Ok(PostOutcome::TooLong);
                    }
                    (Purpose::Add, Some(half)) if measured_without_note > half => {
                        let why = format!(
                            "Pinboard answered 414 at a {budget}-byte budget: \
                             the posts/add fields other than the note measure \
                             {measured_without_note} bytes, over the next {half}-byte budget, \
                             so a smaller budget can't shorten the URL"
                        );
                        return unfittable(&b.url, &why, purpose);
                    }
                    (Purpose::Add, Some(half)) => {
                        budget = half;
                        continue;
                    }
                    (Purpose::Add, None) => {}
                }
            }
            if !resp.status().is_success() {
                let status = resp.status();
                let error = self.status_error(&endpoint, resp).await;
                return Err(AddError::for_status(status, error));
            }
            let retried = answered_a_retry(&resp);
            let parsed: AddResponse = resp
                .json()
                .await
                .map_err(reqwest::Error::without_url)
                .context("parsing posts/add response")?;
            let posted = if parsed.result_code != ALREADY_EXISTS {
                let is_refusal = parsed.result_code != UNEXPLAINED;
                parsed
                    .into_result("posts/add failed", &self.auth_token)
                    .map_err(|error| {
                        if is_refusal {
                            AddError::Refused(error)
                        } else {
                            AddError::Service(error)
                        }
                    })?;
                PostOutcome::Written
            } else if retried {
                PostOutcome::Unconfirmed
            } else {
                return Ok(PostOutcome::AlreadyExists);
            };
            // Once the trim is final: a warning per halved budget would read like several
            // notes were cut. `cleanup` warns itself of notes `fit` already cut.
            warn_note_cut(self, &b.url, &b.note, &extended);
            if is_untitled(b) {
                info!(
                    "{} has no title, which Pinboard requires: written with its address as one",
                    b.url
                );
            }
            return Ok(posted);
        }
    }

    /// Every `posts/add` param except `extended` and `replace`, none of them trimmed. `href`,
    /// `tags` and `dt` are `b`'s, rendered; with no `dt` the param is left out. With no title,
    /// which Pinboard requires, `b` gets its `href` as one. [`Self::fit`] leaves that out, or
    /// `cleanup` would rewrite every untitled bookmark for that alone.
    fn add_params<'a>(
        &'a self,
        b: &'a Bookmark,
        href: &'a str,
        tags: &'a str,
        dt: Option<&'a str>,
    ) -> Vec<(&'a str, &'a str)> {
        let title = if is_untitled(b) { href } else { &b.title };
        let mut fixed = vec![
            ("url", href),
            ("description", title),
            ("tags", tags),
            ("shared", if b.public { "yes" } else { "no" }),
            ("toread", if b.read_later { "yes" } else { "no" }),
            ("auth_token", self.auth_token.as_str()),
            ("format", "json"),
        ];
        if let Some(dt) = dt {
            fixed.push(("dt", dt));
        }
        fixed
    }

    /// `b`'s notes as a `posts/add` within `budget` stores them ([`Self::fit_extended`]).
    fn fitted_note(&self, b: &Bookmark, budget: usize) -> String {
        self.measured(b, |fixed| self.fit_extended(fixed, &b.note, budget))
    }

    /// `measure` applied to `b`'s [`Self::add_params`] with a `dt` even when `b` has none,
    /// so a note `sync` trimmed undated trims the same once `cleanup` writes it back dated,
    /// and isn't rewritten for that alone.
    fn measured<T>(&self, b: &Bookmark, measure: impl FnOnce(&[(&str, &str)]) -> T) -> T {
        let tags = b.tags.joined();
        let dt = b
            .timestamp
            .and_then(crate::timefmt::to_pinboard_dt)
            .unwrap_or_else(|| DT_PLACEHOLDER.to_owned());
        measure(&self.add_params(b, &self.href(&b.url), &tags, Some(&dt)))
    }

    /// Byte length of the `posts/add` URL sending `b` with no note, as sent (no `dt` when
    /// `b` has none).
    fn sent_without_note(&self, b: &Bookmark) -> usize {
        let tags = b.tags.joined();
        let dt = b.timestamp.and_then(crate::timefmt::to_pinboard_dt);
        self.add_url_len(
            &self.add_params(b, &self.href(&b.url), &tags, dt.as_deref()),
            "",
        )
    }

    /// Byte length of the `posts/add` URL reqwest builds from `fixed` and `extended`.
    fn add_url_len(&self, fixed: &[(&str, &str)], extended: &str) -> usize {
        let mut params = fixed.to_vec();
        params.push(("extended", extended));
        // `yes` for every purpose, so `sync` cuts a note where `cleanup` would.
        params.push(("replace", "yes"));
        self.http
            .get(self.url("posts/add"))
            .query(&params)
            .build()
            .map_or(usize::MAX, |r| r.url().as_str().len())
    }

    /// `extended` trimmed so the encoded `posts/add` URL with `fixed` stays within
    /// `budget`: unchanged when it fits, else the longest char-boundary prefix that fits
    /// with [`TRUNCATION_MARKER`]. When `fixed` alone is over `budget`, the note is fitted
    /// to [`PINBOARD_URL_LIMIT`] instead, and dropped when not even the marker fits.
    fn fit_extended(&self, fixed: &[(&str, &str)], extended: &str, budget: usize) -> String {
        let url_len = |ext: &str| self.add_url_len(fixed, ext);
        let room = if url_len("") > budget {
            PINBOARD_URL_LIMIT
        } else {
            budget
        };

        if url_len(extended) <= room {
            return extended.to_owned();
        }

        // Measured, not computed: percent-encoding expands bytes unevenly.
        let boundaries: Vec<usize> = extended
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(extended.len()))
            .collect();
        #[expect(clippy::string_slice, reason = "`cut` is one of `boundaries`")]
        let fitting = boundaries.partition_point(|&cut| {
            url_len(&format!("{}{}", &extended[..cut], TRUNCATION_MARKER)) <= room
        });
        #[expect(
            clippy::indexing_slicing,
            reason = "`partition_point` is at most the length"
        )]
        let best = fitting.checked_sub(1).map_or(0, |last| boundaries[last]);

        // A note barely over budget isn't replaced by a longer marked one, unless it is
        // over Pinboard's limit too.
        if best + TRUNCATION_MARKER.len() >= extended.len()
            && url_len(extended) <= PINBOARD_URL_LIMIT
        {
            return extended.to_owned();
        }
        #[expect(clippy::string_slice, reason = "`best` is 0 or one of `boundaries`")]
        let marked = format!("{}{}", &extended[..best], TRUNCATION_MARKER);
        if url_len(&marked) <= PINBOARD_URL_LIMIT {
            marked
        } else {
            String::new()
        }
    }

    /// GET `posts/all`; `meta = "yes"` adds each entry's `meta`/`hash`. A 429 is waited out
    /// for up to [`POSTS_ALL_INTERVAL`] in all, unless its `Retry-After` is longer.
    async fn get_posts_all(&self, meta: &str) -> Result<reqwest::Response> {
        let params = [
            ("auth_token", self.auth_token.as_str()),
            ("format", "json"),
            ("meta", meta),
        ];
        let endpoint = self.url("posts/all");
        let but_429 = |resp: &reqwest::Response| match resp.status() {
            StatusCode::TOO_MANY_REQUESTS => Verdict::Done,
            _ => backoff_if_transient(resp),
        };
        let mut patience = POSTS_ALL_INTERVAL;
        loop {
            let get = || self.http.get(&endpoint).query(&params);
            let resp = self.http.send_with(&endpoint, but_429, get).await?;
            if resp.status().is_success() {
                return Ok(resp);
            }
            let asked = retry_after(resp.headers(), OffsetDateTime::now_utc());
            let wait = asked.unwrap_or(patience).max(POSTS_ALL_MIN_WAIT);
            if resp.status() != StatusCode::TOO_MANY_REQUESTS || wait > patience {
                return Err(self.status_error(&endpoint, resp).await);
            }
            info!(
                "Pinboard lists the bookmarks once in five minutes and refuses to do it yet (429); \
                 trying again in {} seconds",
                wait.as_secs()
            );
            crate::http::sleep(wait).await;
            patience -= wait;
        }
    }

    /// GET a Pinboard endpoint, failing on a non-success final status.
    async fn get_with_backoff(
        &self,
        url: &str,
        params: &[(&str, &str)],
    ) -> Result<reqwest::Response> {
        let resp = self
            .http
            .send(url, || self.http.get(url).query(params))
            .await?;
        if !resp.status().is_success() {
            return Err(self.status_error(url, resp).await);
        }
        Ok(resp)
    }

    /// The [`redacted_error`] for a non-success response from `endpoint` (no query). One for
    /// a redirect leaves out where it leads and its page, which can both repeat the token.
    async fn status_error(&self, endpoint: &str, resp: reqwest::Response) -> anyhow::Error {
        let status = resp.status();
        if status.is_redirection() {
            return anyhow!(
                "{endpoint} returned {status}, a redirect, which isn't followed, since that \
                 would give the token away"
            );
        }
        let body = resp.text().await.unwrap_or_default();
        redacted_error(
            &format!("{endpoint} returned {status}"),
            &body,
            &self.auth_token,
        )
    }

    /// The `posts/all` body verbatim (with `meta=yes`), for backups: unparsed, so it keeps
    /// any entry [`Self::all`] would skip.
    pub async fn export_all(&self) -> Result<String> {
        let resp = self.get_posts_all("yes").await?;
        read_body(resp, true, || "reading posts/all body".to_owned()).await
    }

    /// A client on another API base, for tests, with no pacing.
    #[cfg(test)]
    pub fn with_base_url(auth_token: String, base: String) -> Result<Self> {
        Self::build(auth_token, Duration::ZERO, base, client_builder())
    }

    #[cfg(test)]
    pub fn with_read_timeout(base: String, read_timeout: Duration) -> Result<Self> {
        Self::build(
            "user:tok".into(),
            Duration::ZERO,
            base,
            crate::http::client_builder_with_read_timeout(read_timeout),
        )
    }

    #[cfg(test)]
    pub const fn rate_limit(&self) -> Duration {
        self.rate_limit
    }
}

impl BackupSource for PinboardClient {
    /// One `posts/all` call feeds both halves, so they describe one instant: the endpoint
    /// allows one call per five minutes, so a second would wait that long.
    async fn dump(&self) -> Result<BackupDump, SourceError> {
        let body = self.export_all().await?;
        // Not `?`: a shape break (a renamed `href`) is when the raw half is most needed.
        let records = serde_json::from_str::<Vec<PinboardBookmark>>(&body)
            .context("parsing posts/all")
            .map(|wire| {
                wire_to_bookmarks(wire)
                    .iter()
                    .map(ExportBookmark::from)
                    .collect()
            });
        Ok(BackupDump {
            raw: vec![RawPage {
                stream: PRIMARY_STREAM,
                kind: RawKind::Json,
                body,
            }],
            records,
            // `posts/all` is unpaginated: one response is the whole account.
            truncated: None,
        })
    }
}

impl BookmarkStore for PinboardClient {
    /// An `item not found` answering a retry is done: the lost attempt may have deleted it.
    /// On a first attempt it is an error.
    async fn delete(&self, url: &Url) -> Result<()> {
        let href = self.href(url);
        let params = [
            ("url", href.as_str()),
            ("auth_token", self.auth_token.as_str()),
            ("format", "json"),
        ];
        self.pace().await;
        let resp = self
            .get_with_backoff(&self.url("posts/delete"), &params)
            .await?;
        let retried = answered_a_retry(&resp);
        let parsed: AddResponse = resp
            .json()
            .await
            .map_err(reqwest::Error::without_url)
            .context("parsing posts/delete response")?;
        if retried && parsed.result_code == "item not found" {
            debug!("posts/delete retry found {url} already gone");
            return Ok(());
        }
        parsed.into_result("posts/delete failed", &self.auth_token)
    }

    async fn add(&self, b: &Bookmark) -> Result<AddOutcome, AddError> {
        match self.post_add(b, Purpose::Add).await? {
            PostOutcome::Written => Ok(AddOutcome::Written),
            PostOutcome::AlreadyExists => Ok(AddOutcome::AlreadyExists),
            PostOutcome::Unconfirmed => Ok(AddOutcome::Unconfirmed),
            PostOutcome::TooLong => Err(AddError::Refused(anyhow!("too long for {REQUEST_URL}"))),
        }
    }

    async fn update(&self, b: &Bookmark) -> Result<UpdateOutcome> {
        match self.post_add(b, Purpose::Update).await? {
            PostOutcome::Written => Ok(UpdateOutcome::Written),
            PostOutcome::TooLong => Ok(UpdateOutcome::TooLong),
            PostOutcome::AlreadyExists | PostOutcome::Unconfirmed => {
                bail!("Pinboard would not replace {}", b.url)
            }
        }
    }

    fn stored_as(&self, url: &Url) -> Vec<String> {
        self.hrefs.borrow().get(url).cloned().unwrap_or_default()
    }

    async fn move_to(&self, b: &Bookmark) -> Result<MoveOutcome> {
        Ok(match self.post_add(b, Purpose::Move).await? {
            PostOutcome::Written => MoveOutcome::Written,
            PostOutcome::TooLong => MoveOutcome::TooLong,
            PostOutcome::AlreadyExists => MoveOutcome::AlreadyExists,
            PostOutcome::Unconfirmed => MoveOutcome::Unconfirmed,
        })
    }

    fn fit(&self, mut b: Bookmark) -> Bookmark {
        b.note = self.fitted_note(&b, MAX_URL_BYTES);
        b
    }

    fn kept_of_cut<'n>(&self, note: &'n str) -> Option<&'n str> {
        note.strip_suffix(TRUNCATION_MARKER)
    }

    /// Measured as sent, with no `dt` for an undated write, so nothing Pinboard would take
    /// is refused.
    fn can_write(&self, b: &Bookmark) -> Result<(), TooLongToSend> {
        let without_note = self.sent_without_note(b);
        if without_note <= PINBOARD_URL_LIMIT {
            return Ok(());
        }
        Err(TooLongToSend {
            without_note,
            limit: PINBOARD_URL_LIMIT,
        })
    }
}

/// [`error_with_body`] for Pinboard response text, which can echo the request line and its
/// token. The token is redacted from the whole text first, so neither the error nor its
/// debug log carries it, and the cut can't leave half of it.
fn redacted_error(what: &str, text: &str, auth_token: &str) -> anyhow::Error {
    error_with_body(what, &redact_token(text, auth_token), &[])
}

/// `text` with the `user:SECRET` token and its `SECRET` alone (which also covers
/// `user%3ASECRET`) replaced, and any `auth_token=` value (a request line cut mid-token).
fn redact_token(text: &str, auth_token: &str) -> String {
    let secret = auth_token
        .split_once(':')
        .map_or(auth_token, |(_, secret)| secret);
    redact(&redact_auth_token_values(text), &[auth_token, secret])
}

/// `text` with the value of every `auth_token=` parameter replaced, up to the next `&`,
/// quote, `<` or whitespace.
fn redact_auth_token_values(text: &str) -> String {
    const KEY: &str = "auth_token=";
    let mut redacted = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(key_at) = rest.find(KEY) {
        let (before_value, value_onward) = rest.split_at(key_at + KEY.len());
        redacted.push_str(before_value);
        let value_len = value_onward
            .find(|c: char| matches!(c, '&' | '"' | '\'' | '<') || c.is_whitespace())
            .unwrap_or(value_onward.len());
        if value_len > 0 {
            redacted.push_str(REDACTED);
        }
        #[expect(
            clippy::string_slice,
            reason = "`value_len` is where `find` matched, or the end"
        )]
        let after_value = &value_onward[value_len..];
        rest = after_value;
    }
    redacted.push_str(rest);
    redacted
}

/// The domain bookmarks, skipping (with a warning) any whose `href` doesn't parse, rather
/// than failing the run.
fn wire_to_bookmarks(wire: Vec<PinboardBookmark>) -> Vec<Bookmark> {
    wire.into_iter()
        .filter_map(|b| {
            Bookmark::try_from(b)
                .map_err(|e| warn!("skipping bookmark with {e}"))
                .ok()
        })
        .collect()
}

/// Hermetic tests (no socket): `fit_extended` only builds URLs, never sends them.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{ELLIPSIS, ERROR_BODY_MAX_BYTES};

    fn test_client() -> PinboardClient {
        PinboardClient::with_base_url("user:tok".into(), PINBOARD_BASE.to_owned()).unwrap()
    }

    /// A bookmark whose note is too long for a `posts/add` URL, dated `timestamp`.
    fn long_note_bookmark(timestamp: Option<time::OffsetDateTime>) -> Bookmark {
        Bookmark {
            note: "a long note ".repeat(800),
            timestamp,
            ..crate::test_support::stored_at("https://example.com/long")
        }
    }

    #[test]
    fn a_fitted_note_is_cut_once_and_then_left_alone() {
        let c = test_client();
        let once = c.fit(long_note_bookmark(None));
        assert!(once.note.ends_with(TRUNCATION_MARKER), "{}", once.note);
        assert_eq!(c.fit(once.clone()), once);
    }

    #[test]
    fn a_note_is_cut_the_same_whether_or_not_the_write_is_dated() {
        let c = test_client();
        let dated = long_note_bookmark(crate::timefmt::from_unix(1_700_000_000));
        assert_eq!(
            c.fit(long_note_bookmark(None)).note,
            c.fit(dated).note,
            "a dated cleanup write must not cut a note an undated sync wrote any further"
        );
    }

    #[test]
    fn a_note_is_cut_the_same_whatever_tags_repeat() {
        let c = test_client();
        let tagged = |tags: &[&str]| Bookmark {
            tags: crate::test_support::tag_list(tags),
            ..long_note_bookmark(None)
        };
        assert_eq!(
            c.fit(tagged(&["reddit", "rust", "reddit", "rust"])).note,
            c.fit(tagged(&["reddit", "rust"])).note,
            "the same tag set must cut the same, as `diff` compares tags as a set"
        );
    }

    #[test]
    fn a_note_past_half_the_request_line_is_kept_whole() {
        let c = test_client();
        let b = Bookmark {
            note: "a long note ".repeat(500),
            ..crate::test_support::stored_at("https://example.com/long")
        };
        assert_ne!(
            c.fitted_note(&b, MAX_URL_BYTES / 2),
            b.note,
            "the note must not fit half the budget"
        );
        assert_eq!(c.fit(b.clone()), b);
    }

    /// The length of the `posts/add` URL that sends `b`, measured with a `dt` as `fit` is.
    fn sent_url_len(c: &PinboardClient, b: &Bookmark) -> usize {
        let tags = b.tags.joined();
        let mut params = c.add_params(b, b.url.as_str(), &tags, Some(DT_PLACEHOLDER));
        params.push(("extended", &b.note));
        c.http
            .get(c.url("posts/add"))
            .query(&params)
            .build()
            .unwrap()
            .url()
            .as_str()
            .len()
    }

    #[test]
    fn tags_are_kept_whole_and_the_note_cut_to_make_room() {
        let c = test_client();
        let few_tags = long_note_bookmark(None);
        let many_tags = Bookmark {
            tags: (0..100).map(|n| format!("tag-number-{n:03}")).collect(),
            ..few_tags.clone()
        };

        let fitted = c.fit(many_tags.clone());
        assert_eq!(
            Bookmark {
                note: many_tags.note.clone(),
                ..fitted.clone()
            },
            many_tags,
            "only the note is cut"
        );
        assert!(fitted.note.len() < c.fit(few_tags).note.len());
        assert!(sent_url_len(&c, &fitted) <= MAX_URL_BYTES);
    }

    /// A realistic set of fixed params (URL, title, tags, auth, ...).
    const FIXED: &[(&str, &str)] = &[
        (
            "url",
            "https://old.reddit.com/r/AutisticWithADHD/comments/1pmdzte/x/",
        ),
        ("description", "A representative post title"),
        ("tags", "reddit subreddit:autisticwithadhd"),
        ("shared", "no"),
        ("toread", "no"),
        ("auth_token", "user:tok"),
        ("format", "json"),
    ];

    /// Length of the URL reqwest builds for `extended` alongside `FIXED`.
    fn url_len(c: &PinboardClient, extended: &str) -> usize {
        let mut params = FIXED.to_vec();
        params.push(("extended", extended));
        params.push(("replace", "yes"));
        c.http
            .get(c.url("posts/add"))
            .query(&params)
            .build()
            .unwrap()
            .url()
            .as_str()
            .len()
    }

    #[test]
    fn redacts_the_token_plain_percent_encoded_and_bare() {
        let body = "encoded user%3ASECRET123\ntoken user:SECRET123, secret SECRET123";
        assert_eq!(
            redact_token(body, "user:SECRET123"),
            "encoded user%3A[redacted]\ntoken [redacted], secret [redacted]"
        );
    }

    #[test]
    fn redacts_an_auth_token_value_cut_short() {
        assert_eq!(
            redact_token(
                "<p>GET /v1/posts/add?auth_token=user%3ASECR</p> auth_token=&x",
                "user:SECRET123"
            ),
            "<p>GET /v1/posts/add?auth_token=[redacted]</p> auth_token=&x"
        );
    }

    #[test]
    fn without_a_secret_part_redacts_nothing_extra() {
        assert_eq!(redact_token("bad  request", "user:"), "bad  request");
        assert_eq!(redact_token("bad request", ""), "bad request");
    }

    /// `redact_token`'s output is the body `error_with_body` logs at debug level, so it
    /// must be the whole text, uncut, less only the token.
    #[test]
    fn debug_logged_body_is_whole_but_has_no_token() {
        let body = format!(
            "<html>\n<p>GET /posts/all?auth_token=user%3ASECRET123&format=json</p>\n\
             <pre>{}</pre>\n<p>token: user:SECRET123</p>\n</html>",
            "x".repeat(2 * ERROR_BODY_MAX_BYTES)
        );
        let logged = redact_token(&body, "user:SECRET123");
        assert!(!logged.contains("SECRET123"), "token logged: {logged}");
        assert_eq!(
            logged,
            body.replace("user%3ASECRET123", "[redacted]")
                .replace("user:SECRET123", "[redacted]")
        );
    }

    #[test]
    fn redacted_error_redacts_before_cutting() {
        // Cutting the raw body first would keep `user:SECRET` and drop the `123`, so
        // neither the token nor its secret would match any more.
        let padding = "x".repeat(ERROR_BODY_MAX_BYTES - ELLIPSIS.len() - "user:SECRET".len());
        let body = format!("{padding}user:SECRET123{}", "y".repeat(20));
        let message = redacted_error("posts/add failed", &body, "user:SECRET123");
        assert!(
            !message.to_string().contains("SEC"),
            "token prefix kept: {message}"
        );
    }

    #[test]
    fn short_notes_pass_through_unchanged() {
        let c = test_client();
        let notes = "Thread: https://old.reddit.com/r/x/\n\nA few sentences of body text.";
        assert_eq!(c.fit_extended(FIXED, notes, MAX_URL_BYTES), notes);
    }

    #[test]
    fn oversized_notes_are_trimmed_within_budget() {
        let c = test_client();
        let huge = "word ".repeat(20_000); // ~100 KB of notes
        let fitted = c.fit_extended(FIXED, &huge, MAX_URL_BYTES);
        assert!(fitted.len() < huge.len());
        assert!(fitted.ends_with(TRUNCATION_MARKER), "{fitted:?}");
        assert!(url_len(&c, &fitted) <= MAX_URL_BYTES);
    }

    #[test]
    fn trims_on_a_char_boundary_for_multibyte_notes() {
        let c = test_client();
        let huge = "é".repeat(20_000); // 2 bytes each -- a naive byte cut would panic
        let fitted = c.fit_extended(FIXED, &huge, MAX_URL_BYTES);
        assert!(fitted.ends_with(TRUNCATION_MARKER), "{fitted:?}");
        assert!(url_len(&c, &fitted) <= MAX_URL_BYTES);
    }

    #[test]
    fn a_smaller_budget_trims_more() {
        let c = test_client();
        let huge = "word ".repeat(20_000);
        let big = c.fit_extended(FIXED, &huge, MAX_URL_BYTES);
        let small = c.fit_extended(FIXED, &huge, MIN_URL_BYTES);
        assert!(small.len() < big.len());
        assert!(url_len(&c, &small) <= MIN_URL_BYTES);
    }

    #[test]
    fn the_414_retry_halves_down_to_its_floor_and_no_further() {
        let budgets: Vec<usize> =
            std::iter::successors(Some(MAX_URL_BYTES), |&budget| halved(budget)).collect();
        assert_eq!(budgets, [8100, 4050, 2025, 1012, 506]);
        assert_eq!(halved(2 * MIN_URL_BYTES), Some(MIN_URL_BYTES));
        assert_eq!(halved(2 * MIN_URL_BYTES - 1), None);
    }

    #[test]
    fn a_write_can_be_sent_while_its_url_with_no_note_is_within_the_limit() {
        let c = test_client();
        let titled = |len: usize, timestamp| {
            let mut b = Bookmark {
                title: "t".into(),
                note: "a long note ".repeat(800),
                timestamp,
                ..crate::test_support::stored_at("https://example.com/long")
            };
            b.title = "t".repeat(1 + len - c.sent_without_note(&b));
            assert_eq!(c.sent_without_note(&b), len);
            b
        };
        for timestamp in [None, crate::timefmt::from_unix(1_700_000_000)] {
            assert_eq!(c.can_write(&titled(PINBOARD_URL_LIMIT, timestamp)), Ok(()));
            assert_eq!(
                c.can_write(&titled(PINBOARD_URL_LIMIT + 1, timestamp)),
                Err(TooLongToSend {
                    without_note: PINBOARD_URL_LIMIT + 1,
                    limit: PINBOARD_URL_LIMIT
                })
            );
        }
    }

    #[test]
    fn kept_of_cut_is_the_note_before_the_marker() {
        let c = test_client();
        let cut = format!("the kept part{TRUNCATION_MARKER}");
        assert_eq!(c.kept_of_cut(&cut), Some("the kept part"));
        assert_eq!(c.kept_of_cut(TRUNCATION_MARKER), Some(""));
        assert_eq!(c.kept_of_cut("a whole note"), None);
    }

    /// A note whose cut, marker included, would be exactly as long as the note is kept
    /// whole; one byte less budget and it is cut.
    #[test]
    fn a_cut_no_shorter_than_the_note_keeps_it_whole() {
        let c = test_client();
        // A euro sign is 3 bytes, 9 encoded: the 15-byte marker costs as much as 5.
        let note = "€".repeat(40);
        let marker_cost = url_len(&c, TRUNCATION_MARKER) - url_len(&c, "");
        let kept_chars = 35;
        let budget = url_len(&c, "") + 9 * kept_chars + marker_cost;
        assert_eq!(
            3 * kept_chars + TRUNCATION_MARKER.len(),
            note.len(),
            "the 35-char cut plus the marker is exactly the note's length"
        );

        assert_eq!(c.fit_extended(FIXED, &note, budget), note);
        let one_char_less = c.fit_extended(FIXED, &note, budget - 1);
        assert_eq!(
            one_char_less,
            format!("{}{TRUNCATION_MARKER}", "€".repeat(kept_chars - 1))
        );
    }

    #[test]
    fn a_budget_the_fixed_params_fill_exactly_cuts_the_whole_note() {
        let c = test_client();
        let budget = url_len(&c, "");
        let long = "A full paragraph of notes that is well past the marker length.";

        assert_eq!(c.fit_extended(FIXED, long, budget), TRUNCATION_MARKER);
    }

    /// `FIXED` with a title of `t`s long enough that its URL without a note is `len` bytes.
    fn fixed_of(c: &PinboardClient, len: usize) -> Vec<(&'static str, String)> {
        let title = "t".repeat(len - url_len(c, "") + FIXED[1].1.len());
        FIXED
            .iter()
            .map(|&(key, value)| match key {
                "description" => (key, title.clone()),
                _ => (key, value.to_owned()),
            })
            .collect()
    }

    /// `fit_extended` over [`fixed_of`]'s params, with the URL it would send.
    fn fit_with_fields_of(c: &PinboardClient, len: usize, note: &str) -> (String, usize) {
        let owned = fixed_of(c, len);
        let fixed: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert_eq!(c.add_url_len(&fixed, ""), len);
        let fitted = c.fit_extended(&fixed, note, MAX_URL_BYTES);
        let sent = c.add_url_len(&fixed, &fitted);
        (fitted, sent)
    }

    #[test]
    fn fields_over_the_budget_fit_the_note_to_pinboards_limit() {
        let c = test_client();
        let long = "word ".repeat(2000);

        let (fitted, sent) = fit_with_fields_of(&c, MAX_URL_BYTES + 1, &long);
        assert!(fitted.ends_with(TRUNCATION_MARKER), "{fitted:?}");
        assert!(fitted.len() > TRUNCATION_MARKER.len(), "{fitted:?}");
        assert!(sent <= PINBOARD_URL_LIMIT && sent > MAX_URL_BYTES, "{sent}");

        assert_eq!(fit_with_fields_of(&c, MAX_URL_BYTES + 1, "hi").0, "hi");
    }

    #[test]
    fn a_note_not_even_the_marker_fits_under_the_limit_is_dropped() {
        let c = test_client();
        let long = "word ".repeat(2000);
        let marker_cost = url_len(&c, TRUNCATION_MARKER) - url_len(&c, "");

        assert_eq!(
            fit_with_fields_of(&c, PINBOARD_URL_LIMIT - marker_cost, &long),
            (TRUNCATION_MARKER.to_owned(), PINBOARD_URL_LIMIT)
        );
        let room_for_less = PINBOARD_URL_LIMIT - marker_cost + 1;
        assert_eq!(fit_with_fields_of(&c, room_for_less, &long).0, "");
        assert_eq!(
            fit_with_fields_of(&c, room_for_less, "€€€€").0,
            "",
            "a note shorter than the marker but over the limit is dropped too"
        );
        assert_eq!(fit_with_fields_of(&c, room_for_less, "hi").0, "hi");
        assert_eq!(
            fit_with_fields_of(&c, PINBOARD_URL_LIMIT, "").1,
            PINBOARD_URL_LIMIT
        );
        assert_eq!(fit_with_fields_of(&c, PINBOARD_URL_LIMIT + 1, &long).0, "");
    }

    fn wire(time: &str) -> PinboardBookmark {
        PinboardBookmark {
            url: "https://example.com/".into(),
            description: "T".into(),
            extended: String::new(),
            tags: String::new(),
            time: time.into(),
            shared: "no".into(),
            toread: "no".into(),
        }
    }

    #[test]
    fn unparseable_time_keeps_the_bookmark_with_no_timestamp() {
        // A non-empty `time` that won't parse must NOT drop the record: it stays visible
        // (as `timestamp: None`) so sync's dedup set still contains its URL.
        let bookmark = Bookmark::try_from(wire("not a date")).unwrap();
        assert_eq!(bookmark.url.as_str(), "https://example.com/");
        assert_eq!(bookmark.timestamp, None);
    }

    #[test]
    fn parseable_time_becomes_a_timestamp() {
        let bookmark = Bookmark::try_from(wire("2020-01-01T00:00:00Z")).unwrap();
        assert_eq!(bookmark.timestamp, crate::timefmt::from_unix(1_577_836_800));
    }

    #[test]
    fn unparseable_url_is_the_only_fatal_conversion() {
        let mut bad = wire("");
        bad.url = "not a url".into();
        Bookmark::try_from(bad).unwrap_err();
    }

    #[tokio::test]
    async fn a_bookmark_with_an_unparseable_url_is_skipped_with_a_warning() {
        let mut bad = wire("");
        bad.url = "not a url".into();
        let (kept, logs) =
            crate::test_support::capturing_logs(async { wire_to_bookmarks(vec![bad, wire("")]) })
                .await;

        assert_eq!(kept.len(), 1);
        assert_eq!(
            crate::test_support::warnings(&logs),
            ["WARN skipping bookmark with unparseable URL not a url: relative URL without a base"]
        );
    }

    #[test]
    fn only_a_yes_flag_reads_as_true() {
        // A `shared=yes` read as private would make cleanup write every shared bookmark
        // back as private.
        let flagged = Bookmark::try_from(PinboardBookmark {
            shared: "yes".into(),
            toread: "yes".into(),
            ..wire("")
        })
        .unwrap();
        assert!(flagged.public && flagged.read_later);
        for other in ["no", ""] {
            let unflagged = Bookmark::try_from(PinboardBookmark {
                shared: other.into(),
                toread: other.into(),
                ..wire("")
            })
            .unwrap();
            assert!(!unflagged.public && !unflagged.read_later, "{other:?}");
        }
    }
}

/// Integration tests against a `wiremock` server. These bind a TCP socket, so
/// they can't run in the Nix build sandbox -- the flake skips `net_tests` there.
#[cfg(test)]
mod net_tests;
