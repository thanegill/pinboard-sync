//! How each source keys a URL, so `sync` can tell a draft from a bookmark already on
//! Pinboard: a [`UrlKey`] type per source. A page of a site nothing is known about keys by
//! [`article_key`]; the host+path [`url_key`] is only for a site that ignores its paths'
//! case and its query, or two pages share a key and one is never saved. A key must survive
//! `cleanup`'s canonicalization, or `sync` re-adds what `cleanup` moved.

use url::Url;

use crate::domains::page_suffix;
use crate::github::gists::{gist_root_id, GIST_HOST};
use crate::github::repo_path;
use crate::hackernews::{links_within_page, HackerNewsItemId};
use crate::reddit::model::{is_forum_url, is_short_link, permalink_ids, unwrap_over18};
use crate::source::{DedupKey, UrlKey};
use crate::urls::UrlExt;

/// A host+path key: no scheme, query or fragment, the path lowercased without its trailing
/// slash (`https://GitHub.com/Owner/Repo/?tab=x` -> `github.com/owner/repo`), for a site
/// that reads its paths so. `None` for a URL without a host.
pub fn url_key(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    let path = url.path().trim_end_matches('/').to_ascii_lowercase();
    Some(format!("{host}{path}"))
}

/// The key of an article on a site nothing is known about: its host and port, its path in
/// its own case without trailing slashes, and what of the rest [names the
/// page](page_suffix). When in doubt it tells two URLs apart: that can save an article
/// twice, once, where a key two articles share hides one for ever.
///
/// But it must be one for any two URLs a destination takes for one, as linkding does by
/// `linkding::url_identity`: `sync` would try the bookmark again on every run.
fn article_key(url: &Url) -> Option<String> {
    let port = url
        .port()
        .filter(|port| *port != 0)
        .map_or_else(String::new, |port| format!(":{port}"));
    let path = url.path().trim_end_matches('/');
    Some(format!(
        "{}{port}{path}{}",
        url.host_str()?,
        page_suffix(url)
    ))
}

/// First path segments of github.com that are GitHub's own pages, never an owner, so
/// `topics/rust` is no repo, though `cleanup github` reads it as one until the lookup,
/// and its query names the page. From the names that
/// <https://github.com/Mottie/github-reserved-names> lists, those known for pages two
/// segments deep. A page under a name missing here loses its query as a repo's does, so
/// a second one that differs only there is not saved.
const GITHUB_SITE_PAGES: [&str; 26] = [
    "about",
    "advisories",
    "apps",
    "collections",
    "customer-stories",
    "enterprise",
    "events",
    "explore",
    "features",
    "issues",
    "login",
    "marketplace",
    "notifications",
    "organizations",
    "orgs",
    "pulls",
    "readme",
    "resources",
    "search",
    "security",
    "settings",
    "site",
    "sponsors",
    "stars",
    "topics",
    "trending",
];

/// GitHub's key: [`url_key`] on github.com hosts, `www.` folded onto the bare host, empty
/// segments dropped, and a repo root read as its [`repo_path`], `.git` suffixes and all:
/// the forms `cleanup github` canonicalizes, so a bookmark keys the same before and after.
/// A gist root keys by its id alone (`gist.github.com/<id>`), matching the
/// `gist.github.com/<owner>/<id>` form cleanup moves it to. Anything else, which cleanup
/// never moves, keeps its host and path less empty segments (`o//r/x` keys as `o/r/x`), and
/// what of the rest [names the page](page_suffix), such as an issue search's `?q=`.
#[derive(Debug, Clone, Copy, Default)]
pub struct GitHubKeys;

impl UrlKey for GitHubKeys {
    fn dedup_key(&self, url: &Url) -> Option<DedupKey> {
        if let Some(id) = gist_root_id(url) {
            return Some(format!("{GIST_HOST}/{id}").into());
        }
        let key = url_key(url).filter(|_| url.host_is("github.com"))?;
        let bare = key.strip_prefix("www.").unwrap_or(&key);
        let (host, path) = bare.split_once('/').unwrap_or((bare, ""));
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let repo_root = if host == "github.com" {
            repo_path(segments.iter().copied())
        } else {
            None
        };
        if let Some((owner, name)) = repo_root {
            let suffix = if GITHUB_SITE_PAGES.contains(&owner) {
                page_suffix(url)
            } else {
                String::new()
            };
            return Some(format!("github.com/{owner}/{name}{suffix}").into());
        }
        let collapsed: Vec<&str> = std::iter::once(host).chain(segments).collect();
        Some(format!("{}{}", collapsed.join("/"), page_suffix(url)).into())
    }
}

/// Reddit's key: a post's or comment's [ids](permalink_ids), whatever title its
/// permalink has and whichever Reddit host it is on, `redd.it` too. Any other page keys
/// by its [path](RedditKeys::path_key) and what of the rest [names the
/// page](page_suffix), such as a search's `?q=`. `None` off Reddit and for the bare
/// root.
///
/// A Reddit URL is one of [the forum](is_forum_url), not of Reddit's other sites, whose
/// pages `cleanup reddit` leaves where they are, or one on `domains`, the accounts'
/// `reddit_domain`s: sync writes to a mirror outside reddit.com too. An `over18`
/// interstitial keys as its `dest`, as `cleanup reddit` unwraps it.
#[derive(Debug, Clone, Default)]
pub struct RedditKeys {
    domains: Vec<String>,
}

impl RedditKeys {
    pub fn new<D: Into<String>>(domains: impl IntoIterator<Item = D>) -> Self {
        Self {
            domains: domains.into_iter().map(Into::into).collect(),
        }
    }

    fn is_reddit_host(&self, url: &Url) -> bool {
        is_forum_url(url)
            || url.host_str().is_some_and(|host| {
                self.domains
                    .iter()
                    .any(|domain| host.eq_ignore_ascii_case(domain))
            })
    }

    /// The path `url` has on any Reddit host, without its trailing slash and lowercased
    /// but for the id of a share link (`/r/<sub>/s/<id>`), which goes by its case: how
    /// `cleanup reddit` compares two URLs. It tells apart two spellings of one post,
    /// which [`Self::dedup_key`] doesn't, as moving a bookmark to another host only
    /// helps where the copies then meet on one URL.
    pub fn path_key(&self, url: &Url) -> Option<String> {
        let url = &unwrap_over18(url);
        if !self.is_reddit_host(url) {
            return None;
        }
        let path = url.path().trim_end_matches('/');
        let lowercase = path.to_ascii_lowercase();
        let names: Vec<&str> = lowercase.split('/').filter(|s| !s.is_empty()).collect();
        if let ["r" | "u" | "user", _, "s", id] = names[..] {
            let (before_id, share_id) = path.split_at(path.len() - id.len());
            return Some(format!("{}{share_id}", before_id.to_ascii_lowercase()));
        }
        (!path.is_empty()).then_some(lowercase)
    }
}

impl UrlKey for RedditKeys {
    fn dedup_key(&self, url: &Url) -> Option<DedupKey> {
        let url = &unwrap_over18(url);
        let permalink =
            permalink_ids(url).filter(|_| self.is_reddit_host(url) || is_short_link(url));
        if let Some((post, comment)) = permalink {
            let comment = comment.map_or_else(String::new, |comment| format!("/{comment}"));
            return Some(format!("/comments/{post}{comment}").into());
        }
        let path = self.path_key(url)?;
        Some(format!("{path}{}", page_suffix(url)).into())
    }
}

/// HackerNews' key. An HN item permalink keys on its id (`hn:<id>`), even as a meta
/// post's article URL, however the rest of the URL is spelled, but a link to a place
/// [within its page](links_within_page) is another thing, as it is to `cleanup
/// hackernews`. An article on Reddit or GitHub keys as that source does, so it still
/// matches after `cleanup reddit` or `cleanup github` moves it; any other keys by
/// [`article_key`].
///
/// An `over18` interstitial keys as its `dest`, and the bare Reddit root, which
/// [`RedditKeys`] leaves unkeyed, as `/`, the path cleanup keeps when it moves it.
#[derive(Debug, Clone, Default)]
pub struct HackerNewsKeys {
    reddit: RedditKeys,
    github: GitHubKeys,
}

impl HackerNewsKeys {
    /// Keys a Reddit article by `reddit`, on the accounts' `reddit_domain`s.
    pub const fn new(reddit: RedditKeys) -> Self {
        Self {
            reddit,
            github: GitHubKeys,
        }
    }
}

impl UrlKey for HackerNewsKeys {
    fn dedup_key(&self, url: &Url) -> Option<DedupKey> {
        let url = &unwrap_over18(url);
        if let Ok(id) = HackerNewsItemId::try_from(url) {
            let place = url.fragment().filter(|_| links_within_page(url));
            return Some(place.map_or_else(
                || id.dedup_key(),
                |place| format!("{}#{place}", id.dedup_key().as_str()).into(),
            ));
        }
        if let Some(key) = self.reddit.dedup_key(url) {
            return Some(key);
        }
        if self.reddit.is_reddit_host(url) {
            return Some("/".into());
        }
        self.github
            .dedup_key(url)
            .or_else(|| article_key(url).map(DedupKey::from))
    }
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::string_slice,
        reason = "a test's slice off a char boundary fails the test, as indexing may in tests"
    )]

    use proptest::prelude::*;

    use super::*;
    use crate::test_support::url;

    #[test]
    fn url_key_normalizes_host_and_path() {
        assert_eq!(
            url_key(&url("https://GitHub.com/Owner/Repo/?tab=stars")).as_deref(),
            Some("github.com/owner/repo")
        );
        assert_eq!(
            url_key(&url("http://news.ycombinator.com/item?id=42")).as_deref(),
            Some("news.ycombinator.com/item")
        );
    }

    #[test]
    fn articles_that_differ_in_what_names_a_page_have_keys_of_their_own() {
        let key = |stored: &str| HackerNewsKeys::default().dedup_key(&url(stored));
        for (one, other) in [
            (
                "https://example.com/paper?id=1",
                "https://example.com/paper?id=2",
            ),
            ("https://example.com/?p=1", "https://example.com/"),
            ("https://example.com/AbC", "https://example.com/abc"),
            ("https://example.com/#!a", "https://example.com/#!b"),
            (
                "https://youtu.be/AbCdEfGhIjK",
                "https://youtu.be/abcdefghijk",
            ),
            (
                "https://github.com/o/r/issues?q=a",
                "https://github.com/o/r/issues?q=b",
            ),
            (
                "https://github.com/topics/rust?l=go",
                "https://github.com/Topics/rust?l=zig",
            ),
            ("https://developers.reddit.com/", "https://www.reddit.com/"),
            (
                "https://developers.reddit.com/docs",
                "https://www.reddit.com/docs",
            ),
            ("http://example.com:8080/", "http://example.com:9090/"),
            ("http://example.com:8080/", "http://example.com/"),
            (
                "https://www.youtube.com/watch?list=A",
                "https://www.youtube.com/watch?list=B",
            ),
            (
                "https://news.ycombinator.com/item?id=42#101",
                "https://news.ycombinator.com/item?id=42",
            ),
            (
                "https://news.ycombinator.com/item?id=42#101",
                "https://news.ycombinator.com/item?id=42#102",
            ),
        ] {
            assert_ne!(key(one), key(other), "{one} {other}");
        }
        for (one, other) in [
            (
                "https://example.com/a?id=1",
                "http://EXAMPLE.com/a/?id=1#part",
            ),
            (
                "https://example.com/a",
                "https://example.com/a?utm_source=hn",
            ),
            ("https://github.com/o/r?tab=stars", "https://github.com/O/R"),
            ("http://example.com:80/a", "http://example.com:0/a"),
            (
                "https://news.ycombinator.com/item?id=42&p=2",
                "https://news.ycombinator.com/item?id=42#",
            ),
        ] {
            assert_eq!(key(one), key(other), "{one} {other}");
        }
    }

    /// A key that tells apart two URLs linkding takes for one has `sync` try the bookmark
    /// again on every run. The spellings with a `;`, a space, a password or port 0 are left
    /// out: no article's URL has them.
    #[test]
    fn urls_linkding_takes_for_one_have_one_key() {
        let pairs: serde_json::Value =
            serde_json::from_str(include_str!("linkding/url_pairs.json")).unwrap();
        let groups: Vec<Vec<String>> = serde_json::from_value(pairs["same"].clone()).unwrap();
        let is_odd = |stored: &String| stored.contains([';', ' ', '@']) || stored.contains(":0/");
        let mut compared = 0;
        for group in &groups {
            let mut keys = group
                .iter()
                .filter(|stored| !is_odd(stored))
                .map(|stored| HackerNewsKeys::default().dedup_key(&url(stored)));
            let Some(first) = keys.next() else { continue };
            for key in keys {
                assert_eq!(key, first, "{group:?}");
                compared += 1;
            }
        }
        assert!(compared >= 12, "only {compared} compared");
    }

    #[test]
    fn github_keys_fold_the_forms_cleanup_canonicalizes() {
        let key = |s: &str| {
            GitHubKeys
                .dedup_key(&url(s))
                .map(|key| key.as_str().to_owned())
        };
        for alias in [
            "https://github.com/Owner/Repo",
            "https://www.github.com/Owner/Repo",
            "https://github.com/Owner/Repo.git",
            "https://www.github.com/owner/repo.git/",
            "https://github.com/owner//repo",
            "https://github.com//owner/repo/",
        ] {
            assert_eq!(
                key(alias).as_deref(),
                Some("github.com/owner/repo"),
                "{alias}"
            );
        }
        assert_eq!(
            key("https://github.com/o/r.git/tree/main").as_deref(),
            Some("github.com/o/r.git/tree/main"),
            "only a repo root drops `.git`"
        );
        for nameless in [
            "https://github.com/o/.git",
            "https://github.com/o/..git",
            "https://github.com/o/.git.git",
        ] {
            assert_eq!(
                key(nameless).as_deref(),
                Some(&nameless["https://".len()..]),
                "a name `.git` leaves empty or a dot segment is no repo's, so nothing is dropped"
            );
        }
        assert_eq!(key("https://example.com/o/r"), None);
    }

    #[test]
    fn github_keys_key_a_gist_root_by_its_id() {
        let key = |s: &str| {
            GitHubKeys
                .dedup_key(&url(s))
                .map(|key| key.as_str().to_owned())
        };
        let id = "aa5a315d61ae9438b18d";
        for alias in [
            format!("https://gist.github.com/{id}"),
            format!("https://gist.github.com/Someone/{id}"),
            format!("http://gist.github.com/someone/{id}/"),
            format!("https://gist.github.com/someone/{}.git", id.to_uppercase()),
            format!("https://gist.github.com/someone/{id}.Git.GIT"),
            format!("https://gist.github.com/someone/{id}?file=x#y"),
        ] {
            assert_eq!(
                key(&alias),
                Some(format!("gist.github.com/{id}")),
                "{alias}"
            );
        }
        assert_eq!(
            key("https://gist.github.com/1234567").as_deref(),
            Some("gist.github.com/1234567"),
            "an old numeric id"
        );
        // Not gist roots: an owner's gist list (even an all-hex name), a revision.
        assert_eq!(
            key("https://gist.github.com/cafe").as_deref(),
            Some("gist.github.com/cafe")
        );
        assert_eq!(
            key(&format!("https://gist.github.com/someone/{id}/0123abc")),
            Some(format!("gist.github.com/someone/{id}/0123abc"))
        );
    }

    #[test]
    fn github_keys_collapse_empty_segments_and_change_nothing_else() {
        let key = |s: &str| {
            GitHubKeys
                .dedup_key(&url(s))
                .map(|key| key.as_str().to_owned())
        };
        let id = "aa5a315d61ae9438b18d";
        for (doubled, single) in [
            (
                "https://github.com/o//r/issues/5",
                "github.com/o/r/issues/5",
            ),
            (
                "https://www.github.com//O/R//tree/main//",
                "github.com/o/r/tree/main",
            ),
            ("https://github.com//owner", "github.com/owner"),
            (
                "https://docs.github.com/en//actions",
                "docs.github.com/en/actions",
            ),
            (
                &format!("https://gist.github.com/someone//{id}/raw"),
                &format!("gist.github.com/someone/{id}/raw"),
            ),
        ] {
            assert_eq!(key(doubled).as_deref(), Some(single), "{doubled}");
            assert_eq!(
                key(&format!("https://{single}")).as_deref(),
                Some(single),
                "a key without empty segments is the URL's host and path"
            );
        }
        assert_eq!(
            key("https://github.com/o/r.git//tree/main").as_deref(),
            Some("github.com/o/r.git/tree/main"),
            "a deep link keeps its `.git`"
        );
        assert_eq!(
            HackerNewsKeys::default().dedup_key(&url("https://github.com/o//r/issues/5")),
            HackerNewsKeys::default().dedup_key(&url("https://github.com/o/r/issues/5")),
        );
    }

    /// A GitHub path segment other than `.` or `..`, which a URL parser resolves away, so
    /// the doubled and single forms would parse differently.
    fn github_segment() -> impl Strategy<Value = String> {
        "[A-Za-z0-9._-]{1,8}".prop_filter("not a dot segment", |segment| {
            !matches!(segment.as_str(), "." | "..")
        })
    }

    proptest! {
        #![proptest_config(crate::test_support::proptest_config())]

        #[test]
        fn a_github_url_keys_the_same_with_doubled_slashes(
            host in prop::sample::select(vec![
                "github.com",
                "www.github.com",
                "GitHub.com",
                "gist.github.com",
                "docs.github.com",
            ]),
            segments in prop::collection::vec(
                (prop::sample::select(vec!["/", "//"]), github_segment()),
                1..=5,
            ),
            trailing in prop::sample::select(vec!["", "/", "//"]),
            tail in prop::sample::select(vec!["", "?tab=readme-ov-file", "#L10"]),
        ) {
            let path = |doubled: bool| {
                segments
                    .iter()
                    .map(|(separator, segment)| {
                        format!("{}{segment}", if doubled { separator } else { "/" })
                    })
                    .collect::<String>()
            };
            let doubled = url(&format!("https://{host}{}{trailing}{tail}", path(true)));
            let single = url(&format!("https://{host}{}{tail}", path(false)));
            prop_assert_eq!(
                GitHubKeys.dedup_key(&doubled),
                GitHubKeys.dedup_key(&single),
                "{} vs {}",
                doubled,
                single
            );
            let hackernews = HackerNewsKeys::default();
            prop_assert_eq!(
                hackernews.dedup_key(&doubled),
                hackernews.dedup_key(&single),
                "{} vs {}",
                doubled,
                single
            );
        }
    }

    /// `cleanup hackernews` moves a text post to its item's own URL, without the zeros.
    #[test]
    fn hackernews_keys_an_item_by_its_number_however_it_is_written() {
        let item = |id: &str| {
            let item = format!("https://news.ycombinator.com/item?id={id}");
            HackerNewsKeys::default().dedup_key(&url(&item))
        };
        assert_eq!(item("0042"), item("42"));
        assert_eq!(item("0042#101"), item("42#101"));
        let past_u64 = "99999999999999999999999";
        assert_ne!(item(past_u64), item(&format!("{past_u64}9")));
    }

    #[test]
    fn hackernews_keys_a_gist_article_as_github_does() {
        let id = "aa5a315d61ae9438b18d";
        let hn = |s: &str| HackerNewsKeys::default().dedup_key(&url(s));
        assert_eq!(
            hn(&format!("https://gist.github.com/{id}")),
            hn(&format!("https://gist.github.com/someone/{id}")),
            "a story's owner-less gist link still matches once cleanup adds the owner"
        );
        assert_eq!(
            hn(&format!("https://gist.github.com/{id}")),
            GitHubKeys.dedup_key(&url(&format!("https://gist.github.com/someone/{id}")))
        );
    }

    fn key(raw: &str) -> Option<String> {
        RedditKeys::new(["old.reddit.com"])
            .dedup_key(&url(raw))
            .map(|key| key.as_str().to_owned())
    }

    #[test]
    fn reddit_keys_treat_the_configured_domain_as_reddit() {
        let mirror = |raw: &str| RedditKeys::new(["redlib.example.org"]).dedup_key(&url(raw));
        let want = Some(DedupKey::from("/comments/abc"));
        assert_eq!(
            mirror("https://redlib.example.org/r/rust/comments/abc/title/"),
            want
        );
        assert_eq!(
            mirror("https://www.reddit.com/r/Rust/comments/abc/title/"),
            want
        );
        // The URL's host comes back lowercased, whatever case the config spells it in.
        assert_eq!(
            RedditKeys::new(["Redlib.Example.org"]).dedup_key(&url(
                "https://Redlib.Example.org/r/rust/comments/abc/title/"
            )),
            want
        );
        // Only the configured host itself, not its parent or a sibling.
        assert_eq!(
            mirror("https://example.org/r/rust/comments/abc/title/"),
            None
        );
        assert_eq!(
            key("https://redlib.example.org/r/rust/comments/abc/title/"),
            None
        );
    }

    #[test]
    fn reddit_keys_match_across_subdomains_and_query_and_trailing_slash() {
        let want = "/comments/abc";
        // The same post bookmarked under any host / case / query / no trailing slash.
        for url in [
            "https://old.reddit.com/r/rust/comments/abc/title/",
            "https://www.reddit.com/r/Rust/comments/abc/Title/",
            "http://m.reddit.com/r/rust/comments/abc/title",
            "https://reddit.com/r/rust/comments/abc/title/?utm_source=x",
        ] {
            assert_eq!(key(url).as_deref(), Some(want), "url: {url}");
        }
    }

    #[test]
    fn reddit_keys_a_post_or_comment_by_its_ids_however_it_is_linked() {
        for link in [
            "https://www.reddit.com/comments/abc",
            "https://www.reddit.com/r/rust/comments/ABC/",
            "https://www.reddit.com/r/rust/comments/abc/renamed/?context=3#x",
            "https://www.reddit.com/user/alice/comments/abc/title/",
            "https://www.reddit.com/r/comments/comments/abc/title/",
            "https://www.reddit.com/r/user/comments/abc/title/",
            "https://www.reddit.com/user/user/comments/abc/title/",
            "https://www.reddit.com/u/r/comments/abc/title/",
            "https://www.reddit.com//r/rust/comments/abc/t/",
            "https://www.reddit.com/R/Rust/COMMENTS/Abc/",
            "https://rust.reddit.com/comments/abc/title/",
            "https://old.reddit.com/r/rust/comments/abc/title/.json",
            "https://redd.it/abc",
        ] {
            assert_eq!(key(link).as_deref(), Some("/comments/abc"), "{link}");
        }
        for link in [
            "https://www.reddit.com/r/rust/comments/abc/title/def/",
            "https://www.reddit.com/r/rust/comments/abc/comment/def/?context=3",
            "https://www.reddit.com/comments/abc//def",
            "https://www.reddit.com/r/user/comments/abc/comments/def/",
            "https://old.reddit.com/r/rust/comments/abc/title/def.json",
        ] {
            assert_eq!(key(link).as_deref(), Some("/comments/abc/def"), "{link}");
        }
    }

    #[test]
    fn reddit_keys_a_page_that_is_no_post_by_its_path_and_query() {
        for (page, want) in [
            ("https://www.reddit.com/r/Rust/", "/r/rust"),
            ("https://www.reddit.com/r/comments/", "/r/comments"),
            (
                "https://www.reddit.com/r/rust/wiki/comments/foo",
                "/r/rust/wiki/comments/foo",
            ),
            (
                "https://www.reddit.com/info/2hjz/comments/c2hkb",
                "/info/2hjz/comments/c2hkb",
            ),
            (
                "https://www.reddit.com/r/rust/comments/gilded/",
                "/r/rust/comments/gilded",
            ),
            (
                "https://www.reddit.com/user/alice/comments/?sort=top",
                "/user/alice/comments?sort=top",
            ),
            (
                "https://www.reddit.com/r/rust/search?q=async&utm_source=x",
                "/r/rust/search?q=async",
            ),
        ] {
            assert_eq!(key(page).as_deref(), Some(want), "{page}");
        }
        for elsewhere in [
            "https://redd.it/",
            "https://redd.it/r/rust",
            "https://v.redd.it/abc",
            "https://developers.reddit.com/docs",
            "https://support.reddit.com/",
            "https://example.com/comments/abc",
        ] {
            assert_eq!(key(elsewhere), None, "{elsewhere}");
        }
    }

    /// Reddit reads the id of a share link by its case.
    #[test]
    fn reddit_keys_a_share_link_by_its_id_in_its_own_case() {
        let shared = "https://www.reddit.com/R/Rust/s/AbC";
        assert_ne!(key(shared), key("https://www.reddit.com/r/rust/s/abc"));
        assert_ne!(
            key("https://www.reddit.com/user/alice/s/AbC"),
            key("https://www.reddit.com/user/alice/s/abc")
        );

        let cleaned = crate::reddit::cleanup::normalize_url(&url(shared), "old.reddit.com")
            .expect("cleanup reddit moves a share link");
        assert_eq!(key(cleaned.as_str()), key(shared), "{cleaned}");
        assert_eq!(key("http://reddit.com/r/rust/s/AbC/"), key(shared));
    }

    #[test]
    fn reddit_keys_an_over18_interstitial_as_its_dest() {
        let interstitial = "https://www.reddit.com/over18/?dest=http%3A%2F%2Freddit.com%2Fr%2FA0a%2Fcomments%2F00a0a%2F0";
        for domain in ["old.reddit.com", "www.reddit.com"] {
            let cleaned = crate::reddit::cleanup::normalize_url(&url(interstitial), domain)
                .expect("cleanup reddit moves an interstitial");
            assert_eq!(key(interstitial), key(cleaned.as_str()), "{cleaned}");
        }
        assert_eq!(key(interstitial).as_deref(), Some("/comments/00a0a"));
        let nested = "https://www.reddit.com/over18?dest=https%3A%2F%2Fwww.reddit.com%2Fover18%3Fdest%3Dhttps%253A%252F%252Fwww.reddit.com%252Fr%252Fx%252Fcomments%252Fa%252Ft%252F";
        assert_eq!(key(nested).as_deref(), Some("/comments/a"));
        assert_eq!(
            key("https://www.reddit.com/over18?dest=https%3A%2F%2Fexample.com%2Fpost"),
            None,
            "an interstitial in front of another site is that site's link"
        );
    }

    #[test]
    fn reddit_keys_reject_non_reddit_and_empty() {
        assert_eq!(key("https://example.com/r/rust/comments/abc/"), None);
        // "reddit.com" only in the path of another host must not match.
        assert_eq!(key("https://example.com/reddit.com/x"), None);
        assert_eq!(key("https://www.reddit.com/"), None);
    }
}
