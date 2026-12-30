//! What of a URL's query and fragment tells its page from another's, for the dedup keys in
//! [`crate::keys`].

use url::form_urlencoded::Serializer;
use url::Url;

use crate::urls::UrlExt;

/// Query parameters that only say how a reader came to a page, besides every `utm_` one.
/// Only what is never part of a page's address belongs here: a parameter missing from the
/// list saves an article a second time, once, but a wrong one hides a page for ever. So
/// `ref` and `source`, which some sites read, are left out.
const TRACKING_PARAMETERS: [&str; 7] = [
    "dclid", "fbclid", "gclid", "igshid", "mc_cid", "mc_eid", "msclkid",
];

/// The part of `url`'s query and fragment that names its page, as a key's end: the query
/// decoded and sorted, less the tracking parameters, then a fragment that is a route
/// (`#!topic/x`, `#/page`). Empty for none. Where a YouTube `watch` URL has a `v`, only that
/// counts, as `t` and `list` say where to start the video and what to play next.
pub fn page_suffix(url: &Url) -> String {
    let is_short_video = url.host_is("youtu.be");
    let is_watch_page = url.host_is("youtube.com") && url.path().trim_matches('/') == "watch";
    let has_video_id = || {
        url.query_pairs()
            .any(|(parameter, id)| parameter == "v" && !id.is_empty())
    };
    let is_video = is_short_video || (is_watch_page && has_video_id());
    let names_page = |parameter: &str| {
        if is_video {
            parameter == "v" && !is_short_video
        } else {
            !parameter.starts_with("utm_") && !TRACKING_PARAMETERS.contains(&parameter)
        }
    };
    let mut query: Vec<_> = url
        .query_pairs()
        .filter(|(parameter, _)| names_page(parameter))
        .collect();
    query.sort_unstable();

    let mut suffix = String::new();
    if !query.is_empty() {
        suffix.push('?');
        suffix.push_str(&Serializer::new(String::new()).extend_pairs(query).finish());
    }
    if let Some(route) = url
        .fragment()
        .filter(|fragment| !is_video && fragment.starts_with(['!', '/']))
    {
        suffix.push('#');
        suffix.push_str(route);
    }
    suffix
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::url;

    #[test]
    fn the_suffix_is_what_names_the_page() {
        for (stored, suffix) in [
            ("https://example.com/a", ""),
            ("https://example.com/a?", ""),
            ("https://example.com/a?id=1", "?id=1"),
            ("https://example.com/a?b=2&&a=1&", "?a=1&b=2"),
            ("https://example.com/a?k=2&k=1", "?k=1&k=2"),
            ("https://example.com/a?q=%41%2fb+c", "?q=A%2Fb+c"),
            ("https://example.com/a?q=x%26y=z", "?q=x%26y%3Dz"),
            ("https://example.com/a?print", "?print="),
            (
                "https://example.com/a?utm_source=hn&id=1&utm_x=&fbclid=A&gclid=B",
                "?id=1",
            ),
            ("https://example.com/a?ref=v2&source=x", "?ref=v2&source=x"),
            ("https://example.com/a#part", ""),
            ("https://example.com/a?id=1#!topic/x", "?id=1#!topic/x"),
            ("https://example.com/#/page", "#/page"),
        ] {
            assert_eq!(page_suffix(&url(stored)), suffix, "{stored}");
        }
    }

    #[test]
    fn a_youtube_video_is_named_by_its_id_alone() {
        for (stored, suffix) in [
            (
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                "?v=dQw4w9WgXcQ",
            ),
            (
                "https://m.youtube.com/watch/?t=42&v=abc&list=PL9#/x",
                "?v=abc",
            ),
            ("https://youtu.be/AbCdEfGhIjK?si=x&t=1", ""),
            ("https://www.youtube.com/playlist?list=PL9", "?list=PL9"),
            (
                "https://www.youtube.com/results?search_query=x",
                "?search_query=x",
            ),
            ("https://www.youtube.com/watch?list=PL9&v=", "?list=PL9&v="),
            ("https://www.youtube.com/watch#!v=abc", "#!v=abc"),
            ("https://vimeo.com/watch?v=abc&t=1", "?t=1&v=abc"),
        ] {
            assert_eq!(page_suffix(&url(stored)), suffix, "{stored}");
        }
    }
}
