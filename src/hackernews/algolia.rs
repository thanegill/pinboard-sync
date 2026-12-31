//! The Algolia HN search API: item details by ID, and the story discussing a URL.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::Context;
use log::warn;
use serde::Deserialize;
use url::Url;

use super::{HackerNewsItem, HackerNewsItemId, HackerNewsItemKind, NotHnItemId};
use crate::backup::{RawKind, RawSink, PRIMARY_STREAM};
use crate::http::RetryingClient;
use crate::keys::HackerNewsKeys;
use crate::source::{SourceError, UrlKey};

const ALGOLIA_BASE: &str = "https://hn.algolia.com";
/// Item IDs per `objectID:... OR ...` query, well under the ~200 clauses Algolia rejects.
pub(super) const ITEM_BATCH: usize = 100;
/// The pause before each Algolia item chunk after the first.
pub(super) const ALGOLIA_CHUNK_PAUSE: Duration = Duration::from_millis(300);
/// Hits a URL search asks for, each checked for the bookmark's URL.
const URL_SEARCH_HITS: &str = "5";

/// An Algolia HN search response.
#[derive(Debug, Deserialize)]
struct AlgoliaSearchResponse {
    hits: Vec<AlgoliaHit>,
}

/// One hit from the Algolia HN search API.
#[derive(Debug, Deserialize)]
struct AlgoliaHit {
    #[serde(rename = "objectID")]
    object_id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    story_text: Option<String>,
    #[serde(default)]
    comment_text: Option<String>,
    #[serde(rename = "_tags", default)]
    tags: Vec<String>,
    /// Epoch seconds.
    #[serde(default)]
    created_at_i: Option<i64>,
}

/// The item a hit describes; fails when its `objectID` is not an item number.
impl TryFrom<AlgoliaHit> for HackerNewsItem {
    type Error = std::num::ParseIntError;
    fn try_from(h: AlgoliaHit) -> Result<Self, Self::Error> {
        // The item type rides in `_tags` ("story", "comment", "poll", "job").
        let kind = [
            HackerNewsItemKind::Comment,
            HackerNewsItemKind::Poll,
            HackerNewsItemKind::Job,
            HackerNewsItemKind::Story,
        ]
        .into_iter()
        .find(|kind| h.tags.iter().any(|tag| tag == kind.as_str()))
        .unwrap_or_default();
        Ok(Self {
            id: h.object_id.parse()?,
            kind,
            by: h.author.unwrap_or_default(),
            url: h.url,
            title: h.title,
            text: h.comment_text.or(h.story_text),
            created_at: h.created_at_i,
        })
    }
}

/// Reads HN items from Algolia: all `cleanup hackernews` needs, and the details `sync`
/// looks favorites up in.
pub struct AlgoliaClient {
    http: RetryingClient,
    base: String,
}

impl AlgoliaClient {
    pub fn new() -> anyhow::Result<Self> {
        Self::build(ALGOLIA_BASE.to_owned())
    }

    pub(super) fn build(base: String) -> anyhow::Result<Self> {
        Ok(Self {
            http: super::retrying_client()?,
            base,
        })
    }

    /// A client on another API base, for tests.
    #[cfg(test)]
    pub fn with_base_url(base: String) -> Self {
        Self::build(base).unwrap()
    }

    /// The items for `ids`, keyed by ID, read [`ITEM_BATCH`] at a time; an item that no
    /// longer exists is absent.
    pub(super) async fn fetch_items(
        &self,
        ids: &[HackerNewsItemId],
        sink: &mut RawSink,
    ) -> Result<HashMap<HackerNewsItemId, HackerNewsItem>, SourceError> {
        let endpoint = format!("{}/api/v1/search", self.base);
        let mut out = HashMap::new();
        for (i, chunk) in ids.chunks(ITEM_BATCH).enumerate() {
            if i > 0 {
                crate::http::sleep(ALGOLIA_CHUNK_PAUSE).await;
            }
            let filters = chunk
                .iter()
                .map(|id| format!("objectID:{id}"))
                .collect::<Vec<_>>()
                .join(" OR ");
            let hits_per_page = chunk.len().to_string();
            let resp = self
                .http
                .send("Algolia", || {
                    self.http.get(&endpoint).query(&[
                        ("filters", filters.as_str()),
                        ("hitsPerPage", hits_per_page.as_str()),
                    ])
                })
                .await?;
            let resp = algolia_success(resp, "Algolia").await?;
            let body = resp.text().await.context("reading Algolia's response")?;
            sink.push(PRIMARY_STREAM, RawKind::Json, &body);
            let search: AlgoliaSearchResponse =
                serde_json::from_str(&body).context("parsing Algolia's response")?;
            for hit in search.hits {
                let object_id = hit.object_id.clone();
                match HackerNewsItem::try_from(hit) {
                    Ok(item) => {
                        out.insert(HackerNewsItemId::from(item.id), item);
                    }
                    Err(e) => warn!("ignoring Algolia's item with the objectID {object_id:?}: {e}"),
                }
            }
        }
        Ok(out)
    }

    /// The story discussing `url`: a hit whose URL has the key `sync` gives it, never a loose
    /// match, which Algolia's own ranking allows. The keys here don't know the accounts'
    /// `reddit_domain`s, so a post on one that isn't Reddit's own host can miss its story, but
    /// never gets another's.
    pub(super) async fn search_by_url(
        &self,
        url: &Url,
    ) -> Result<Option<HackerNewsItemId>, SourceError> {
        let endpoint = format!("{}/api/v1/search", self.base);
        let resp = self
            .http
            .send("Algolia's URL search", || {
                self.http.get(&endpoint).query(&[
                    ("restrictSearchableAttributes", "url"),
                    ("query", url.as_str()),
                    ("hitsPerPage", URL_SEARCH_HITS),
                ])
            })
            .await?;
        let resp = algolia_success(resp, "Algolia's URL search").await?;
        let search: AlgoliaSearchResponse =
            resp.json().await.context("parsing Algolia's response")?;
        let keys = HackerNewsKeys::default();
        let want = keys.dedup_key(url);
        Ok(search.hits.into_iter().find_map(|h| {
            let hit_key = h
                .url
                .as_deref()
                .and_then(|s| Url::parse(s).ok())
                .and_then(|u| keys.dedup_key(&u));
            if want.is_none() || hit_key != want {
                return None;
            }
            let id = &h.object_id;
            id.parse()
                .map_err(|NotHnItemId| {
                    warn!(
                        "Algolia's URL search for {url}: ignoring a hit with the non-numeric \
                         objectID {id:?}"
                    );
                })
                .ok()
        }))
    }
}

/// `resp` on success, else an error naming `what`, the status and a body excerpt.
async fn algolia_success(
    resp: reqwest::Response,
    what: &str,
) -> Result<reqwest::Response, SourceError> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    Err(crate::http::error_with_body(&format!("{what} returned {status}"), &body, &[]).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(object_id: &str) -> AlgoliaHit {
        serde_json::from_value(serde_json::json!({ "objectID": object_id, "_tags": ["story"] }))
            .unwrap()
    }

    #[test]
    fn a_hit_is_an_item_only_when_its_object_id_is_a_number() {
        let item = HackerNewsItem::try_from(hit("42")).expect("a numeric objectID");
        assert_eq!(item.id, 42);
        HackerNewsItem::try_from(hit("story-42")).unwrap_err();
    }
}
