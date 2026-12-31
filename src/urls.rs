//! URL helpers the sources share: whether a host is a domain or one of its subdomains, and
//! whether a text is a URL or nothing but a link.

use url::Url;

/// Whether `host` is `domain` or a subdomain of it. Both must be lowercase, as
/// [`Url::host_str`] returns an http(s) host.
pub fn host_matches(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|rest| rest.ends_with('.'))
}

/// The URL that `text` is, or `None` when it is something else: for text that needn't be one.
#[expect(
    clippy::disallowed_methods,
    reason = "whether it is a URL is the question, and the failure its answer"
)]
pub fn as_url(text: &str) -> Option<Url> {
    Url::parse(text).ok()
}

/// The link `text` is nothing but, around which whitespace doesn't count. `None` for one with
/// a user name, password, query or fragment, which the links the tool writes never have, and
/// for a link followed or broken by whitespace: [`Url::parse`] reads the words after it as
/// part of the URL.
pub fn lone_url(text: &str) -> Option<Url> {
    let text = text.trim();
    if text.contains(char::is_whitespace) {
        return None;
    }
    as_url(text).filter(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    })
}

pub trait UrlExt {
    /// Whether the host is `domain` or a subdomain of it.
    fn host_is(&self, domain: &str) -> bool;
}

impl UrlExt for Url {
    fn host_is(&self, domain: &str) -> bool {
        self.host_str()
            .is_some_and(|host| host_matches(host, domain))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_matches_domain_and_subdomains_only() {
        assert!(host_matches("github.com", "github.com"));
        assert!(host_matches("api.github.com", "github.com"));
        assert!(host_matches("old.reddit.com", "reddit.com"));
        // Lookalikes must not match.
        assert!(!host_matches("evilgithub.com", "github.com"));
        assert!(!host_matches("github.com.evil.com", "github.com"));
        assert!(!host_matches("notreddit.com", "reddit.com"));
    }

    #[test]
    fn lone_url_is_a_link_with_nothing_beside_it() {
        for text in [
            "https://github.com/o/r",
            "http://github.com/o/r/",
            "\n  https://github.com/o/r \r\n",
        ] {
            assert!(lone_url(text).is_some(), "{text:?}");
        }
        for text in [
            "",
            "my own words",
            "note: https://github.com/o/r",
            "Mirror\n\nhttps://github.com/o/r",
            "https://github.com/o/r my own words",
            "https://github.com/o/r\n\nmy own words",
            "https://github.com/o/r#usage\n\nmy own words",
            "https://github.com/o/r?tab=readme my own words",
            "https://github.com/o\n/r",
            "https://github.com/o/r#usage",
            "https://github.com/o/r?tab=readme",
            "ftp://github.com/o/r",
            "https://my-words@github.com/o/r",
            "https://:my-words@github.com/o/r",
        ] {
            assert_eq!(lone_url(text), None, "{text:?}");
        }
    }
}
