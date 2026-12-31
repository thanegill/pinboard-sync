//! Scraping a user's favorited item IDs from `/favorites?id=<user>` and `&comments=t`.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use html5ever::tendril::TendrilSink;
use html5ever::{Attribute, LocalName, ParseOpts, ns};
use log::{debug, warn};
use markup5ever_rcdom::{NodeData, RcDom};
use url::Url;

use super::{HackerNewsClient, HackerNewsItem, HackerNewsItemId, NotHnItemId};
use crate::backup::{RawKind, RawSink};
use crate::http::{header_text, read_body, retry_after_up_to};
use crate::log_context::ok_or_warn;
use crate::source::{BookmarkDraft, DedupKey, Halt, SourceError, page_is_caught_up};

/// The longest `Retry-After` a favorites-page 429 is waited out for, once. A longer one, or
/// none, fails the fetch at once rather than holding the run open.
const FAVORITES_MAX_RETRY_AFTER: Duration = Duration::from_secs(120);
/// The pause before each favorites page after a fetch's first, the comments' first too.
pub(super) const FAVORITES_PAGE_PAUSE: Duration = Duration::from_millis(500);
/// The most "More" links followed (30 items a page), so a malformed or looping link can't
/// spin the scrape forever.
pub(super) const MAX_FAVORITES_PAGES: usize = 100;
/// The most item ids one warning names, a page's worth.
const MISSING_NAMED: usize = 30;

/// One of a user's two favorites listings.
#[derive(Debug, Clone, Copy)]
pub(super) enum FavoritesStream {
    Stories,
    Comments,
}

/// The `backup` streams of the favorites pages: the stories', then the comments'.
pub const FAVORITES_STREAMS: [&str; 2] = ["favorites", "favorites-comments"];

impl FavoritesStream {
    /// The `backup` stream its pages go under, which also names it in messages.
    const fn name(self) -> &'static str {
        let [stories, comments] = FAVORITES_STREAMS;
        match self {
            Self::Stories => stories,
            Self::Comments => comments,
        }
    }

    /// What the `/favorites` URL appends to read this stream.
    const fn query_suffix(self) -> &'static str {
        match self {
            Self::Stories => "",
            Self::Comments => "&comments=t",
        }
    }
}

/// The "More" link of a favorites page.
struct MoreLink<'a> {
    href: &'a str,
    stream: &'a str,
    page: usize,
}

/// What [`HackerNewsClient::collect_ids`] read from one stream.
pub(super) struct FavoriteIds {
    /// The favorited item IDs, newest first.
    pub ids: Vec<HackerNewsItemId>,
    /// The drafts the pages' items made, when they were looked up page by page.
    pub drafts: HashMap<HackerNewsItemId, BookmarkDraft>,
}

impl HackerNewsClient {
    /// The item IDs of the `favorites` stream, following "More" links. With `synced_keys`,
    /// each page's items are shaped into drafts as it is read, and the walk stops at the
    /// first page with nothing new ([`is_caught_up`]).
    pub(super) async fn collect_ids(
        &self,
        favorites: FavoritesStream,
        synced_keys: Option<&HashSet<DedupKey>>,
        sink: &mut RawSink,
    ) -> Result<FavoriteIds, SourceError> {
        let stream = favorites.name();
        let mut out = Vec::new();
        let mut drafts = HashMap::new();
        let first = format!(
            "{}/favorites?id={}{}",
            self.base,
            self.username,
            favorites.query_suffix()
        );
        let mut visited = HashSet::from([first.clone()]);
        let mut next = Some(first);
        let mut page = 0usize;
        while let Some(url) = next.take() {
            page += 1;
            if page > MAX_FAVORITES_PAGES {
                warn!(
                    "{stream} for '{}': hit the {MAX_FAVORITES_PAGES}-page cap; \
                     stopping (some favorites may be missing)",
                    self.username
                );
                sink.mark_truncated(format!(
                    "{stream} stopped at the {MAX_FAVORITES_PAGES}-page cap"
                ));
                break;
            }
            if page > 1 {
                crate::http::sleep(FAVORITES_PAGE_PAUSE).await;
            }
            let body = self.favorites_page(&url, stream, page).await?;
            // The scraped page is the only record of a favorite (HN's API has none), so
            // `backup` keeps it verbatim.
            sink.push(stream, RawKind::Html, &body);
            let (scraped, more) = match parse_favorite_ids(&body) {
                FavoritesPage::Recognized { ids, more } => (ids, more),
                FavoritesPage::Unrecognized => {
                    return Err(anyhow::anyhow!(
                        "{stream} for '{}' had no recognizable favorites structure \
                         (page {page}); Hacker News's markup may have changed",
                        self.username
                    )
                    .into());
                }
            };
            let ids: Vec<HackerNewsItemId> = scraped
                .iter()
                .filter_map(|id| {
                    ok_or_warn(id.parse(), |NotHnItemId| {
                        warn!(
                            "{stream} for '{}': skipping a row with the non-numeric id {id:?}",
                            self.username
                        );
                    })
                })
                .collect();
            if ids.is_empty() && !scraped.is_empty() {
                return Err(anyhow::anyhow!(
                    "{stream} for '{}' had no numeric item ids (page {page}); Hacker News's markup \
                     may have changed",
                    self.username
                )
                .into());
            }
            let caught_up = match synced_keys {
                Some(synced_keys) => {
                    let (page_drafts, caught_up) =
                        self.page_drafts(stream, &ids, synced_keys, sink).await?;
                    drafts.extend(page_drafts);
                    caught_up
                }
                None => false,
            };
            out.extend(ids);
            if caught_up {
                debug!(
                    "{stream} for '{}': page {page} has nothing new; stopping",
                    self.username
                );
                break;
            }
            let Some(href) = more else {
                break;
            };
            let link = MoreLink {
                href: &href,
                stream,
                page,
            };
            next = self.next_page(&link, &mut visited, sink)?;
        }
        Ok(FavoriteIds { ids: out, drafts })
    }

    /// The page that `link` leads to, which `visited` then holds. A link that can't be
    /// followed, or leads back to a page already read, ends a backup's walk as incomplete. It
    /// is an error for `sync`, which would save the pages so far and then stop at the first
    /// one as caught up.
    fn next_page(
        &self,
        link: &MoreLink<'_>,
        visited: &mut HashSet<String>,
        sink: &mut RawSink,
    ) -> Result<Option<String>, SourceError> {
        let MoreLink { href, stream, page } = *link;
        let problem = match self.resolve(href, stream) {
            Some(url) if visited.insert(url.clone()) => return Ok(Some(url)),
            Some(url) => {
                warn!(
                    "{stream} for '{}': the 'More' link of page {page} leads back to {url}",
                    self.username
                );
                "leads back to a page already read"
            }
            None => "can't be followed",
        };
        if !sink.is_collecting() {
            return Err(anyhow::anyhow!(
                "{stream} for '{}': the 'More' link of page {page} {problem}, so the rest can't \
                 be read",
                self.username
            )
            .into());
        }
        sink.mark_truncated(format!(
            "{stream} stopped at page {page}, whose 'More' link {problem}"
        ));
        Ok(None)
    }

    /// The drafts the items of a page of `ids` make, and whether that page [is caught
    /// up](is_caught_up). One that Algolia returned no item for isn't: nothing says that
    /// its favorites are saved.
    async fn page_drafts(
        &self,
        stream: &str,
        ids: &[HackerNewsItemId],
        synced_keys: &HashSet<DedupKey>,
        sink: &mut RawSink,
    ) -> Result<(HashMap<HackerNewsItemId, BookmarkDraft>, bool), SourceError> {
        let items = self.algolia.fetch_items(ids, sink).await?;
        self.warn_of_missing(stream, ids, &items);
        let is_unanswered = items.is_empty();
        let drafts = self.drafts_by_id(items);
        let caught_up = !is_unanswered && is_caught_up(ids, &drafts, synced_keys);
        Ok((drafts, caught_up))
    }

    /// Warns of the favorites in `ids` that Algolia returned no item for, whether deleted
    /// or missing from its index, since nothing else is ever said of them and a later run
    /// that stops at a caught-up page doesn't come back to them.
    pub(super) fn warn_of_missing(
        &self,
        what: &str,
        ids: &[HackerNewsItemId],
        items: &HashMap<HackerNewsItemId, HackerNewsItem>,
    ) {
        let missing: Vec<String> = ids
            .iter()
            .filter(|id| !items.contains_key(*id))
            .map(ToString::to_string)
            .collect();
        if missing.is_empty() {
            return;
        }
        let named: Vec<&str> = missing
            .iter()
            .take(MISSING_NAMED)
            .map(String::as_str)
            .collect();
        let more = match missing.len() - named.len() {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        warn!(
            "{what} for '{}': left out {} of {} that Algolia has no item for: {}{more}. If \
             they are still on Hacker News, `sync hackernews --limit all` can add them later",
            self.username,
            missing.len(),
            ids.len(),
            named.join(", ")
        );
    }

    /// The body of the favorites page at `url`. A 429 halts the walk as
    /// [`Halt::RateLimited`]: every later page would draw one too.
    async fn favorites_page(
        &self,
        url: &str,
        stream: &str,
        page: usize,
    ) -> Result<String, SourceError> {
        let resp = self
            .http
            .send_with(stream, retry_after_up_to(FAVORITES_MAX_RETRY_AFTER), || {
                self.http.get(url)
            })
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let retry_after = header_text(resp.headers(), reqwest::header::RETRY_AFTER)
                .map(|value| format!(" (Retry-After: {value})"))
                .unwrap_or_default();
            return Err(SourceError::Halted(Halt::RateLimited(format!(
                "Hacker News rate limit hit: {stream} for '{}' returned {status}{retry_after}",
                self.username
            ))));
        }
        if !status.is_success() {
            return Err(
                anyhow::anyhow!("{stream} for '{}' returned {status}", self.username).into(),
            );
        }
        Ok(read_body(resp, true, || format!("reading {stream} page {page}")).await?)
    }

    /// A "More" href (usually relative, `favorites?id=u&p=2`) resolved against `base`, or
    /// `None`, with a warning, for one that is no URL or on another host, so a hostile page
    /// can't steer the crawler elsewhere.
    pub(super) fn resolve(&self, href: &str, stream: &str) -> Option<String> {
        let joined = Url::parse(&self.base).and_then(|base| Ok((base.join(href)?, base)));
        let (resolved, base) = ok_or_warn(joined, |e| {
            warn!(
                "{stream} for '{}': can't read the 'More' link {href:?}: {e}",
                self.username
            );
        })?;
        if resolved.host_str() != base.host_str() {
            warn!(
                "{stream} for '{}': ignoring 'More' link to foreign host {resolved}",
                self.username
            );
            return None;
        }
        Some(resolved.to_string())
    }
}

/// Whether a favorites page gives `sync` nothing to write: every item with a draft in
/// `drafts` is among `synced_keys`, as [`page_is_caught_up`] decides. An item that makes no
/// draft (gone from Algolia, or unparseable) adds nothing. The test is on drafts, not item
/// IDs: a favorited story whose article was saved by hand dedups by URL and never gets an
/// `HN Link:` note, so an ID test would page down to every such item on every run.
pub(super) fn is_caught_up(
    page: &[HackerNewsItemId],
    drafts: &HashMap<HackerNewsItemId, BookmarkDraft>,
    synced_keys: &HashSet<DedupKey>,
) -> bool {
    page_is_caught_up(
        page.len(),
        page.iter().filter_map(|id| drafts.get(id)),
        synced_keys,
    )
}

/// A parsed favorites page. `Unrecognized` has neither favorite rows nor the favorites
/// marker: Hacker News's markup likely changed, so the scrape fails rather than import nothing.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum FavoritesPage {
    Recognized {
        ids: Vec<String>,
        more: Option<String>,
    },
    Unrecognized,
}

/// The `id` of each `tr.athing` row and the "More" href. A page with no rows is
/// [`FavoritesPage::Unrecognized`] unless it has HN's `<html op="favorites">` marker.
pub(super) fn parse_favorite_ids(html: &str) -> FavoritesPage {
    let elements = document_elements(html);
    let ids: Vec<String> = elements
        .iter()
        .filter(|e| e.is("tr") && e.has_class("athing"))
        .filter_map(|e| e.attr("id").map(str::to_owned))
        .collect();
    let has_marker = elements
        .iter()
        .any(|e| e.is("html") && e.attr("op") == Some("favorites"));
    if ids.is_empty() && !has_marker {
        return FavoritesPage::Unrecognized;
    }
    let more = elements
        .iter()
        .find(|e| e.is("a") && e.has_class("morelink"))
        .and_then(|e| e.attr("href"))
        .map(str::to_owned);
    FavoritesPage::Recognized { ids, more }
}

/// A parsed favorites-page element: its tag name, in any namespace, and its attributes.
struct Element {
    tag: LocalName,
    attrs: Vec<Attribute>,
}

impl Element {
    fn is(&self, tag: &str) -> bool {
        &*self.tag == tag
    }

    /// The value of the un-namespaced attribute `name`, its character references decoded.
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|attr| attr.name.ns == ns!() && &*attr.name.local == name)
            .map(|attr| &*attr.value)
    }

    /// Whether `class` is one of the `class` attribute's tokens, case-sensitively.
    fn has_class(&self, class: &str) -> bool {
        self.attr("class")
            .is_some_and(|classes| classes.split_whitespace().any(|token| token == class))
    }
}

/// Every element of `html`, in document order, a `<template>`'s contents after it as though
/// they were its children.
fn document_elements(html: &str) -> Vec<Element> {
    let dom = html5ever::parse_document(RcDom::default(), ParseOpts::default()).one(html);
    let mut elements = Vec::new();
    let mut pending = vec![Rc::clone(&dom.document)];
    while let Some(node) = pending.pop() {
        if let NodeData::Element {
            name,
            attrs,
            template_contents,
            ..
        } = &node.data
        {
            pending.extend(template_contents.borrow().clone());
            elements.push(Element {
                tag: name.local.clone(),
                attrs: attrs.borrow().clone(),
            });
        }
        pending.extend(node.children.borrow().iter().rev().cloned());
    }
    elements
}
