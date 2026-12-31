//! Reddit listing shapes, and how a saved item becomes a bookmark: its URL, subreddit
//! casing and tags.

use serde::{Deserialize, Deserializer};
use time::OffsetDateTime;
use url::Url;

use crate::bookmark::Bookmark;
use crate::htmltext::{blockquote, collapse_whitespace};
use crate::keys::RedditKeys;
use crate::source::{BookmarkDraft, UrlKey};
use crate::tags::{Tags, prefixed};
use crate::urls::{as_url, host_matches};

/// A Reddit "Listing" envelope (`{ "kind": "Listing", "data": { ... } }`).
#[derive(Debug, Deserialize)]
pub struct RedditListing {
    pub data: RedditListingPage,
}

/// One page of a listing: the children plus the cursor for the next page.
#[derive(Debug, Deserialize)]
pub struct RedditListingPage {
    /// Fullname to pass as `after` for the next page; `null` at the end.
    #[serde(default)]
    pub after: Option<String>,
    #[serde(deserialize_with = "deserialize_lenient_children")]
    pub children: Vec<RedditListingEntry>,
}

/// A listing's children, skipping (with a warning) an entry that doesn't parse, so one
/// can't discard a page. A body that isn't a JSON array still fails (an anti-bot HTML
/// page), as does a non-empty page whose every child fails (a schema break).
fn deserialize_lenient_children<'de, D>(
    deserializer: D,
) -> Result<Vec<RedditListingEntry>, D::Error>
where
    D: Deserializer<'de>,
{
    use serde::de::Error as _;

    let raw = Vec::<serde_json::Value>::deserialize(deserializer)?;
    crate::source::deserialize_lenient(raw, "listing entry", |count| {
        D::Error::custom(format!(
            "all {count} listing child(ren) failed to deserialize — \
             Reddit's response shape may have changed"
        ))
    })
}

/// One listing entry: its kind and payload.
#[derive(Debug, Clone, Deserialize)]
pub struct RedditListingEntry {
    /// `None` for any other thing (a subreddit, an award, ...), which never becomes a
    /// bookmark.
    #[serde(deserialize_with = "post_or_comment")]
    pub kind: Option<RedditKind>,
    #[serde(rename = "data")]
    pub fields: RedditEntryFields,
}

/// The two things that can be saved, told by the type prefix in a listing entry's `kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedditKind {
    /// `t3`.
    Post,
    /// `t1`.
    Comment,
}

/// From a string only: a derived impl would also take `{"t3": null}`, letting a malformed
/// entry through the lenient listing parse.
fn post_or_comment<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<RedditKind>, D::Error> {
    Ok(match String::deserialize(deserializer)?.as_str() {
        "t3" => Some(RedditKind::Post),
        "t1" => Some(RedditKind::Comment),
        _ => None,
    })
}

/// The post and comment fields read; the rest are ignored.
#[derive(Debug, Default, Clone, Deserialize)]
pub struct RedditEntryFields {
    /// Fullname, e.g. `t3_abc123`.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub subreddit: Option<String>,
    #[serde(default)]
    pub permalink: Option<String>,
    #[serde(default)]
    pub over_18: bool,
    /// Creation time, epoch seconds as a float.
    #[serde(default)]
    pub created_utc: Option<f64>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub link_flair_text: Option<String>,
    // Post (t3)
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub selftext: Option<String>,
    /// True for text/self posts (whose `url` is the post's own permalink).
    #[serde(default)]
    pub is_self: bool,
    #[serde(default)]
    pub post_hint: Option<String>,
    #[serde(default)]
    pub is_video: bool,
    // Comment (t1)
    #[serde(default)]
    pub link_title: Option<String>,
    /// In the saved listing's entries; not to be relied on in those of `/api/info`.
    #[serde(default)]
    pub link_permalink: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
}

impl RedditEntryFields {
    /// A post's notes, for sync and cleanup alike: its `selftext` in a literal
    /// `<blockquote>`; nothing for an empty self-post, whose `url` is the bookmark's own;
    /// else a link post's `url`, bare.
    pub fn post_note(&self) -> String {
        match self.selftext.as_deref().unwrap_or_default() {
            "" if self.is_self => String::new(),
            "" => self.url.clone().unwrap_or_default(),
            selftext => blockquote(selftext),
        }
    }
}

/// A saved post or comment, ready to become a bookmark.
#[derive(Debug, Clone, PartialEq)]
pub struct RedditSavedItem {
    /// The entry's `name`, if it had one.
    pub fullname: Option<String>,
    pub kind: RedditKind,
    pub subreddit: String,
    /// Relative permalink, e.g. `/r/rust/comments/.../`.
    pub permalink: String,
    pub over_18: bool,
    pub title: String,
    pub note: String,
    /// Creation time, epoch seconds.
    pub created_utc: Option<f64>,
    /// Reddit author (`author:<name>` tag).
    pub author: Option<String>,
    /// Post flair text (`flair:<slug>` tag).
    pub flair: Option<String>,
    /// Media type for posts (`type:<x>` tag).
    pub media_type: Option<MediaType>,
}

impl RedditListingEntry {
    /// The saved item, or `None` for neither a post nor a comment, or one missing a needed
    /// field. `domain` hosts a comment's parent-thread link.
    ///
    /// A missing `subreddit`/`permalink` warns: every field is optional, so a renamed one
    /// deserializes as `None` past the listing's all-fail guard.
    pub fn into_saved_item(self, domain: &str) -> Option<RedditSavedItem> {
        let kind = self.kind?;
        let wire_kind = match kind {
            RedditKind::Comment => "t1",
            RedditKind::Post => "t3",
        };
        let is_comment = kind == RedditKind::Comment;
        let fields = self.fields;
        let note = if is_comment {
            comment_note(
                fields.body.as_deref().unwrap_or_default(),
                fields.link_permalink.as_deref(),
                domain,
            )
        } else {
            fields.post_note()
        };
        let (Some(subreddit), Some(permalink)) = (fields.subreddit, fields.permalink) else {
            log::warn!(
                "skipping a {wire_kind} entry: missing subreddit/permalink — \
                 Reddit's response shape may have changed"
            );
            return None;
        };

        let title = if is_comment {
            fields
                .link_title
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("Comment in r/{subreddit}"))
        } else {
            fields
                .title
                .unwrap_or_else(|| format!("Post in r/{subreddit}"))
        };

        let media_type = if is_comment {
            None
        } else {
            post_media_type(fields.is_video, fields.post_hint.as_deref())
        };

        Some(RedditSavedItem {
            fullname: fields.name,
            kind,
            subreddit,
            permalink,
            over_18: fields.over_18,
            title,
            note,
            created_utc: fields.created_utc,
            author: fields.author.filter(|s| !s.is_empty() && s != "[deleted]"),
            flair: fields.link_flair_text.filter(|s| !s.is_empty()),
            media_type,
        })
    }
}

/// What starts the line of a comment's note that links its thread.
pub const THREAD: &str = "Thread: ";

/// A comment's notes: the parent-thread link, if any, then its `body` in a literal
/// `<blockquote>`, which Pinboard renders. Reddit text is already Markdown (`raw_json=1`),
/// so it is never converted.
pub fn comment_note(body: &str, link_permalink: Option<&str>, domain: &str) -> String {
    let quoted = if body.is_empty() {
        String::new()
    } else {
        blockquote(body)
    };
    match parent_thread_url(link_permalink, domain) {
        Some(thread) if quoted.is_empty() => format!("{THREAD}{thread}"),
        Some(thread) => format!("{THREAD}{thread}\n\n{quoted}"),
        None => quoted,
    }
}

/// A comment's parent-thread URL from its `link_permalink`, a relative one on `domain`.
fn parent_thread_url(link_permalink: Option<&str>, domain: &str) -> Option<String> {
    let lp = link_permalink.filter(|s| !s.is_empty())?;
    if lp.starts_with("http") {
        Some(lp.to_owned())
    } else {
        Some(format!("https://{domain}{lp}"))
    }
}

/// The media type of a post that has one, as `tag_media_types` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaType {
    Image,
    Video,
}

impl MediaType {
    /// What the config takes, so a new variant goes here too; nothing checks that.
    pub const ALL: [Self; 2] = [Self::Image, Self::Video];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Video => "video",
        }
    }
}

/// A post's media type, or `None` for a text or link post.
fn post_media_type(is_video: bool, post_hint: Option<&str>) -> Option<MediaType> {
    if is_video {
        return Some(MediaType::Video);
    }
    match post_hint {
        Some("image") => Some(MediaType::Image),
        Some("hosted:video" | "rich:video") => Some(MediaType::Video),
        _ => None,
    }
}

/// One of [`RedditSavedItem::detail_tags`], with the prefix that starts its family.
pub struct DetailTag<'c> {
    pub family: &'c str,
    pub tag: String,
}

/// Per-account Reddit config: the host of bookmark and thread URLs, and the tags. An empty
/// tag or prefix disables it; `media_types` lists the media types tagged `media_prefix`.
#[derive(Debug, Clone)]
pub struct RedditConfig {
    pub domain: String,
    pub tags: Vec<String>,
    pub subreddit_prefix: String,
    pub comment: String,
    pub nsfw: String,
    pub author_prefix: String,
    pub flair_prefix: String,
    pub media_prefix: String,
    pub media_types: Vec<String>,
}

impl Default for RedditConfig {
    fn default() -> Self {
        Self {
            domain: "old.reddit.com".into(),
            tags: vec!["reddit".into()],
            subreddit_prefix: "subreddit:".into(),
            comment: "reddit-comment".into(),
            nsfw: "nsfw".into(),
            author_prefix: "author:reddit:".into(),
            flair_prefix: "reddit-flair:".into(),
            media_prefix: "type:".into(),
            media_types: MediaType::ALL
                .map(|known| known.as_str().to_owned())
                .to_vec(),
        }
    }
}

impl RedditSavedItem {
    /// The permalink on the configured `domain`.
    pub fn bookmark_url(&self, domain: &str) -> String {
        format!("https://{domain}{}", self.permalink)
    }

    pub fn tags(&self, cfg: &RedditConfig) -> Tags {
        let mut tags = Tags::default();
        tags.push_all(&cfg.tags);
        tags.push_prefixed(&cfg.subreddit_prefix, &cased_subreddit(&self.subreddit));
        if self.kind == RedditKind::Comment {
            tags.push(&cfg.comment);
        }
        if self.over_18 {
            tags.push(&cfg.nsfw);
        }
        for detail in self.detail_tags(cfg) {
            tags.push(&detail.tag);
        }
        tags
    }

    /// The author, flair and media-type tags, each with its family's prefix: `cleanup`
    /// backfills a family only when the stored bookmark has none of it.
    pub fn detail_tags<'c>(&self, cfg: &'c RedditConfig) -> Vec<DetailTag<'c>> {
        let mut families: Vec<DetailTag<'c>> = Vec::new();
        let mut push = |family: &'c str, value: &str| {
            families.extend(prefixed(family, value).map(|tag| DetailTag { family, tag }));
        };
        if let Some(author) = &self.author {
            push(&cfg.author_prefix, author);
        }
        if let Some(flair) = &self.flair {
            push(&cfg.flair_prefix, &flair.to_lowercase());
        }
        if let Some(media_type) = self.media_type.map(MediaType::as_str) {
            if cfg.media_types.iter().any(|t| t == media_type) {
                push(&cfg.media_prefix, media_type);
            }
        }
        families
    }

    /// The draft, or `None` (with a warning) when the bookmark URL doesn't parse.
    pub fn into_draft(self, cfg: &RedditConfig) -> Option<BookmarkDraft> {
        let url = match Url::parse(&self.bookmark_url(&cfg.domain)) {
            Ok(url) => url,
            Err(e) => {
                let fullname = self.fullname.as_deref().unwrap_or("with no fullname");
                log::warn!("skipping item {fullname}: bad URL: {e}");
                return None;
            }
        };
        let dedup_key = RedditKeys::new([cfg.domain.as_str()])
            .dedup_key(&url)
            .unwrap_or_else(|| url.as_str().into());
        let timestamp = created_at(self.created_utc);
        let tags = self.tags(cfg);
        Some(BookmarkDraft {
            bookmark: Bookmark {
                url,
                title: collapse_whitespace(&self.title, " "),
                note: self.note,
                tags,
                timestamp,
                public: false,
                read_later: false,
            },
            dedup_key,
        })
    }
}

/// A `created_utc` (epoch seconds as a float) at whole seconds, as sync and cleanup both
/// date a post.
#[expect(
    clippy::cast_possible_truncation,
    clippy::as_conversions,
    reason = "whole seconds are the point, and `as` saturates a value out of range"
)]
pub fn created_at(created_utc: Option<f64>) -> Option<OffsetDateTime> {
    created_utc.and_then(|secs| crate::timefmt::from_unix(secs as i64))
}

/// A subreddit as tagged: lowercased, unless it has an internal lowercase-to-uppercase
/// boundary (`AskReddit`). `rust`/`Rust`/`NEWS` -> `rust`/`rust`/`news`.
pub fn cased_subreddit(subreddit: &str) -> String {
    let multiword_camel = subreddit
        .chars()
        .zip(subreddit.chars().skip(1))
        .any(|(a, b)| a.is_lowercase() && b.is_uppercase());
    if multiword_camel {
        subreddit.to_owned()
    } else {
        subreddit.to_lowercase()
    }
}

/// The post id, then for a comment its own, in a permalink on any Reddit host or
/// mirror, lowercased: `/comments/<post>[/<title>[/<comment>]]`, by itself or in a
/// subreddit or a user's profile (`/r/<sub>`, `/u/<name>` or `/user/<name>`), or
/// `redd.it/<post>`. Empty segments before `comments` are skipped, but not one right
/// after it, and the title may be empty (`/comments/<post>//<comment>/`), so one counts
/// there. Judges no host but `redd.it`.
pub fn permalink_ids(url: &Url) -> Option<(String, Option<String>)> {
    let id = |segment: &str| {
        let id: String = segment
            .chars()
            .take_while(char::is_ascii_alphanumeric)
            .collect();
        (!id.is_empty()).then(|| id.to_ascii_lowercase())
    };
    let mut segments = url.path().split('/');
    let mut next_name = || segments.find(|segment| !segment.is_empty());
    let first = next_name()?;
    if is_short_link(url) {
        let post = id(first)?;
        return next_name().is_none().then_some((post, None));
    }
    let is_subreddit = first.eq_ignore_ascii_case("r");
    let is_within =
        is_subreddit || first.eq_ignore_ascii_case("u") || first.eq_ignore_ascii_case("user");
    let comments = if is_within {
        next_name()?;
        next_name()?
    } else {
        first
    };
    if !comments.eq_ignore_ascii_case("comments") {
        return None;
    }
    let post = id(segments.next()?)?;
    let title = segments.next().unwrap_or_default();
    let comment = segments.find(|segment| !segment.is_empty());
    // A subreddit's gilded comments, a listing.
    if is_subreddit && post == "gilded" && title.is_empty() && comment.is_none() {
        return None;
    }
    Some((post, comment.and_then(id)))
}

/// The subdomains of reddit.com that serve the forum, besides the languages'.
const FORUM_SUBDOMAINS: [&str; 11] = [
    "www", "old", "new", "np", "sh", "m", "i", "amp", "pay", "simple", "ssl",
];

/// Whether `url` is on reddit.com's forum: the domain itself, a [`FORUM_SUBDOMAINS`] one or a
/// language's (`de`, `pt-br`), or a post on any other, as Reddit once redirected
/// `rust.reddit.com`. Its other sites, such as `developers.reddit.com`, have pages the
/// forum's hosts don't.
pub fn is_forum_url(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if host == "reddit.com" {
        return true;
    }
    let Some(subdomain) = host.strip_suffix(".reddit.com") else {
        return false;
    };
    FORUM_SUBDOMAINS.contains(&subdomain)
        || is_language_subdomain(subdomain)
        || permalink_ids(url).is_some()
}

/// Whether `subdomain` is a language code, such as `de` or `pt-br`.
fn is_language_subdomain(subdomain: &str) -> bool {
    let is_code = |part: &str| part.len() == 2 && part.bytes().all(|b| b.is_ascii_alphabetic());
    match subdomain.split_once('-') {
        Some((language, region)) => is_code(language) && is_code(region),
        None => is_code(subdomain),
    }
}

/// Whether `url` is on Reddit's link shortener, whose paths are post ids.
pub fn is_short_link(url: &Url) -> bool {
    url.host_str() == Some("redd.it")
}

/// `url` with every `over18/?dest=` interstitial unwrapped, as `cleanup reddit` moves it
/// and as [`RedditKeys`] and `HackerNewsKeys` key it.
pub fn unwrap_over18(url: &Url) -> Url {
    let mut current = url.clone();
    while let Some(dest) = over18_dest(&current) {
        current = dest;
    }
    current
}

/// The `dest` of a Reddit `over18` interstitial.
fn over18_dest(url: &Url) -> Option<Url> {
    if !host_matches(url.host_str()?, "reddit.com")
        || !url.path().trim_start_matches('/').starts_with("over18")
    {
        return None;
    }
    let dest = url.query_pairs().find(|(key, _)| key == "dest")?.1;
    as_url(&dest)
}

#[cfg(test)]
mod tests;
