//! The linkding client: every bookmark of one user, archived ones included, for `backup`
//! and `doctor`. It only reads.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{anyhow, bail, Context, Result};
use log::{debug, warn};
use reqwest::header::{HeaderValue, AUTHORIZATION};
use reqwest::StatusCode;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use crate::backup::{BackupDump, BackupSource, ExportBookmark, RawKind, RawSink, PRIMARY_STREAM};
use crate::config::LinkdingAccount;
use crate::http::{
    client_builder, error_with_body, redact, LinearBackoff, RetryingClient, USER_AGENT,
};
use crate::secrets::SecretSpec;
use crate::source::SourceError;
use crate::tags::Tags;

const BACKOFF: LinearBackoff = LinearBackoff::new(5, std::time::Duration::from_secs(3));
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

/// A bookmark as linkding returns it, less the fields nothing here uses.
#[derive(Debug, Deserialize)]
struct LinkdingBookmark {
    url: String,
    title: String,
    description: String,
    notes: String,
    is_archived: bool,
    unread: bool,
    shared: bool,
    tag_names: Vec<String>,
    date_added: String,
}

impl From<LinkdingBookmark> for ExportBookmark {
    fn from(b: LinkdingBookmark) -> Self {
        let timestamp = crate::timefmt::parse_rfc3339(&b.date_added);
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
            timestamp: timestamp.and_then(crate::timefmt::to_rfc3339),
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

pub struct LinkdingClient {
    http: RetryingClient,
    token: String,
    server: Url,
}

impl LinkdingClient {
    pub fn new(account: &LinkdingAccount) -> Result<Self> {
        let token = SecretSpec::LINKDING_TOKEN.require(None, account.token_setting())?;
        let server = parse_server_url(&account.url)
            .map_err(|problem| anyhow!("a `[[linkding]]` entry's `url` {problem}"))?;
        // A redirect is refused, since following one drops the token or takes it elsewhere.
        let http = client_builder()
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            // linkding's own web server closes each connection after one answer unannounced,
            // so a second request on it fails and waits out a retry.
            .pool_max_idle_per_host(0)
            .build()
            .context("building HTTP client")?;
        Ok(Self {
            http: RetryingClient::new(http, BACKOFF),
            token: token.value,
            server,
        })
    }

    /// How many bookmarks the user holds, without reading them.
    pub async fn counts(&self) -> Result<Counts> {
        Ok(Counts {
            active: self.page(Listing::Active, 0, 1).await?.count,
            archived: self.page(Listing::Archived, 0, 1).await?.count,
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

    fn parse(&self, id: i64, stored: Value) -> Result<LinkdingBookmark> {
        serde_json::from_value(stored).map_err(|e| {
            let problem = redact(&e.to_string(), &[&self.token]);
            anyhow!("parsing linkding bookmark {id}: {problem}")
        })
    }

    async fn page(&self, listing: Listing, offset: usize, limit: usize) -> Result<Page> {
        let endpoint = self.endpoint(listing)?;
        let authorization = self.authorization()?;
        let query = [
            ("limit", limit.to_string()),
            ("offset", offset.to_string()),
            ("sort", "added_asc".to_owned()),
        ];
        let resp = self
            .http
            .send(endpoint.as_str(), || {
                self.http
                    .get(endpoint.clone())
                    .header(AUTHORIZATION, authorization)
                    .query(&query)
            })
            .await?;
        self.answer(&endpoint, resp).await
    }

    /// The JSON `endpoint` answered, else an error saying what to check.
    async fn answer<T: DeserializeOwned>(
        &self,
        endpoint: &Url,
        resp: reqwest::Response,
    ) -> Result<T> {
        let status = resp.status();
        let what = format!("linkding {endpoint} returned {status}");
        if status.is_redirection() {
            bail!("{what}, a redirect; set `url` to the address it leads to");
        }
        let body = resp
            .text()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("reading linkding {endpoint}"))?;
        if !status.is_success() {
            let advice = match status {
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ", so check the token",
                StatusCode::NOT_FOUND => ", so check `url`",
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
                    "linkding {endpoint} answered something other than bookmarks (line {}, \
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
                let id = bookmark
                    .get("id")
                    .and_then(Value::as_i64)
                    .context("a linkding bookmark has no `id`")?;
                bookmarks.insert(id, bookmark);
            }
            if is_last {
                return Ok((bookmarks.len() == page.count).then_some(bookmarks));
            }
        }
    }

    /// Every bookmark, each listing on its own. A bookmark added, deleted, moved or archived
    /// during a read can hide another from it, and several such changes can cancel out in
    /// every count, so a read is believed only once the next one finds the same bookmarks.
    async fn read_all(&self) -> Result<Vec<(Listing, BTreeMap<i64, Value>)>> {
        let mut previous_ids: Option<Vec<BTreeSet<i64>>> = None;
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
                    return Ok(listings);
                }
            }
            debug!("no two reads of linkding's bookmarks agree yet");
            previous_ids = ids;
        }
        bail!("linkding's bookmarks kept changing while they were read; try again later")
    }

    async fn read_all_once(
        &self,
        page_size: usize,
    ) -> Result<Option<Vec<(Listing, BTreeMap<i64, Value>)>>> {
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
        let listings = self.read_all().await?;
        let mut sink = RawSink::collecting();
        let mut records = Ok(Vec::new());
        for (listing, bookmarks) in listings {
            let body = serde_json::to_string(&bookmarks.values().collect::<Vec<_>>())
                .context("writing linkding bookmarks")?;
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
    use super::*;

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
