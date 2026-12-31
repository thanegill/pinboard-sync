//! The Reddit session cookie: how a configured value is read (a bare session value, a
//! named `reddit_session`, a quoted value or a whole copied `Cookie` header), the header
//! actually sent, and what to tell the operator when Reddit refuses it.

use anyhow::Context;
use log::warn;
use reqwest::header::HeaderValue;

use crate::secrets::{ConfiguredSecret, SecretSpec};

/// The `Cookie` header sent for a configured cookie, as [`session_cookie`] shapes it.
pub(super) struct SessionCookie {
    pub(super) header: String,
    pub(super) source: &'static str,
}

impl SessionCookie {
    /// The header as it is sent, marked sensitive so that no dependency logs it.
    pub(super) fn header_value(&self) -> anyhow::Result<HeaderValue> {
        let mut value = HeaderValue::from_str(&self.header).with_context(|| {
            format!(
                "the Reddit cookie from {} holds characters a header can't",
                self.source
            )
        })?;
        value.set_sensitive(true);
        Ok(value)
    }

    /// What to [redact](crate::http::redact) from a logged or quoted body: the header and
    /// its `reddit_session` value, without the whitespace and quotes a server would drop.
    pub(super) fn secrets(&self) -> Vec<&str> {
        let session = self
            .header
            .split(';')
            .find_map(session_value)
            .map(|session| session.trim().trim_matches('"'))
            .filter(|session| !session.is_empty());
        [Some(self.header.as_str()), session]
            .into_iter()
            .flatten()
            .collect()
    }
}

impl TryFrom<ConfiguredSecret> for SessionCookie {
    type Error = NoSession;
    fn try_from(cookie: ConfiguredSecret) -> Result<Self, Self::Error> {
        Ok(Self {
            header: session_cookie(&cookie.value, cookie.source)?,
            source: cookie.source,
        })
    }
}

/// The `Cookie` header for a configured cookie:
/// - one naming `reddit_session`, alone or in a copied `Cookie` header, keeps only its
///   first non-empty `reddit_session` ([`with_one_session`]);
/// - a bare session value, base64 `=` padding included, becomes `reddit_session=<value>`,
///   the only name Reddit recognises;
/// - other cookies are sent as they are (naming them would garble the header), with a
///   warning naming the `source` setting.
///
/// Every form goes out [without wrapping quotes or blank pairs](without_blank_pairs), so a
/// stray `;` can't turn a bare value into other cookies, and the header shapes to itself.
/// [`NoSession`] says what counts as no cookie.
fn session_cookie(raw: &str, source: &str) -> Result<String, NoSession> {
    let (header, form) = shaped(raw)?;
    if form == CookieForm::OtherCookies {
        warn!("{}", unnamed_cookie_warning(source));
    }
    Ok(header)
}

/// [`session_cookie`]'s header for `raw`, and its form. Dropping a session pair can leave
/// the rest quoted (`"a=1;reddit_session=x";reddit_session=y`), so a quoted header is
/// shaped once more.
fn shaped(raw: &str) -> Result<(String, CookieForm), NoSession> {
    let value = without_blank_pairs(raw);
    let form = CookieForm::try_from(value.as_str())?;
    let header = match form {
        CookieForm::Named => with_one_session(&value),
        CookieForm::Bare => format!("reddit_session={value}"),
        CookieForm::OtherCookies => value,
    };
    if quoted_inner(&header).is_some() {
        return shaped(&header);
    }
    Ok((header, form))
}

pub(super) fn unnamed_cookie_warning(source: &str) -> String {
    format!(
        "the Reddit cookie from {source} doesn't name a reddit_session cookie (expected the \
         bare value or reddit_session=<value>, with no `Cookie:` prefix); sending it as is, \
         and Reddit will likely refuse it"
    )
}

/// What to do about a refused session, naming the setting the cookie came from, or the
/// settings to use when none was configured.
pub(super) fn refused_cookie_advice(cookie_source: Option<&str>) -> String {
    cookie_source.map_or_else(
        || {
            format!(
                "No Reddit cookie is configured; set {} to reddit_session from a logged-in \
                 browser.",
                SecretSpec::REDDIT_COOKIE.settings()
            )
        },
        |source| {
            format!(
                "The cookie from {source} has likely expired or isn't a reddit_session \
                 value; re-copy reddit_session from a logged-in browser."
            )
        },
    )
}

/// Whether `raw` configures a session at all ([`NoSession`]), so secret resolution skips
/// one that doesn't, as it does a blank value.
pub fn is_configured_cookie(raw: &str) -> bool {
    shaped(raw).is_ok()
}

/// `raw` without its [blank](is_blank) cookie pairs and without every matched pair of
/// double quotes an env file or shell can leave around it, before or after the blank pairs
/// go (`"abc";=`). So no `;` starts, ends or doubles in it, and it is its own
/// `without_blank_pairs`. A lone quote is kept.
#[expect(
    clippy::assigning_clones,
    reason = "`inner` borrows `value`, so it can't be cloned into it"
)]
fn without_blank_pairs(raw: &str) -> String {
    let is_edge = |c: char| c == ';' || c.is_whitespace();
    let mut value = raw.trim_matches(is_edge).to_owned();
    loop {
        if let Some(inner) = quoted_inner(&value) {
            value = inner.trim_matches(is_edge).to_owned();
            continue;
        }
        let nonblank = nonblank_pairs(&value);
        if nonblank == value {
            return value;
        }
        value = nonblank;
    }
}

/// `raw`'s non-[blank](is_blank) cookie pairs, rejoined and trimmed.
fn nonblank_pairs(raw: &str) -> String {
    raw.split(';')
        .filter(|pair| !is_blank(pair))
        .collect::<Vec<_>>()
        .join(";")
        .trim()
        .to_owned()
}

/// What double quotes around all of `value` wrap, or `None`.
fn quoted_inner(value: &str) -> Option<&str> {
    value.strip_prefix('"')?.strip_suffix('"')
}

/// How a configured cookie value is shaped; see [`session_cookie`].
#[derive(Debug, PartialEq, Eq)]
enum CookieForm {
    /// Names a non-[blank](is_blank) `reddit_session` cookie, as its first pair or after a
    /// `;`.
    Named,
    /// A session value alone: no `;`, and no `=` but trailing base64 padding.
    Bare,
    /// `name=value` pairs, none of them `reddit_session`.
    OtherCookies,
}

/// The cookie value configures no session: [blank](is_blank), or naming `reddit_session`
/// only with blank values.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("the Reddit cookie sets no session")]
pub(super) struct NoSession;

/// The shape of a cookie value, or [`NoSession`]. Expects [`without_blank_pairs`]'s output,
/// or a quoted `name=value`, or a bare value with a stray `;`, reads as other cookies.
impl TryFrom<&str> for CookieForm {
    type Error = NoSession;
    fn try_from(value: &str) -> Result<Self, Self::Error> {
        if is_blank(value) {
            return Err(NoSession);
        }
        let mut sessions = value.split(';').filter_map(session_value).peekable();
        if sessions.peek().is_some() {
            return sessions
                .any(|session| !is_blank(session))
                .then_some(Self::Named)
                .ok_or(NoSession);
        }
        Ok(
            if value.contains(';') || value.trim_end_matches('=').contains('=') {
                Self::OtherCookies
            } else {
                Self::Bare
            },
        )
    }
}

/// Whether a value holds nothing but whitespace, double quotes, `;` and `=`: no pair a
/// session could be.
fn is_blank(value: &str) -> bool {
    value
        .trim_matches(|c: char| matches!(c, '"' | ';' | '=') || c.is_whitespace())
        .is_empty()
}

/// The value of a `reddit_session=<value>` cookie pair, or `None` for any other pair.
fn session_value(pair: &str) -> Option<&str> {
    pair.trim_start().strip_prefix("reddit_session=")
}

/// `value`'s cookie pairs, in order, with only the first non-empty `reddit_session`: sent
/// several, Reddit picks one by its own rule, so an empty one could mask the real session.
/// Expects [`without_blank_pairs`]'s output.
fn with_one_session(value: &str) -> String {
    let mut session_kept = false;
    let pairs: Vec<&str> = value
        .split(';')
        .filter(|pair| match session_value(pair) {
            None => true,
            Some(session) if session_kept || is_blank(session) => false,
            Some(_) => {
                session_kept = true;
                true
            }
        })
        .collect();
    pairs.join(";").trim().to_owned()
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::reddit::TEST_COOKIE_SOURCE;

    /// Asserts that each `(raw, sent)` cookie counts as a session and is sent as `sent`.
    fn assert_sends(cases: &[(&str, &str)]) {
        for (raw, sent) in cases {
            assert!(is_configured_cookie(raw), "{raw:?}");
            assert_eq!(
                session_cookie(raw, TEST_COOKIE_SOURCE).as_deref(),
                Ok(*sent),
                "{raw:?}"
            );
        }
    }

    /// Asserts that each configured value sets no session, so nothing is sent for it.
    fn assert_no_session(values: &[&str]) {
        for unset in values {
            assert_eq!(
                session_cookie(unset, TEST_COOKIE_SOURCE),
                Err(NoSession),
                "{unset:?}"
            );
            assert!(!is_configured_cookie(unset), "{unset:?}");
        }
    }

    #[test]
    fn a_cookie_secret_is_the_session_as_a_server_would_echo_it() {
        let quoted = SessionCookie {
            header: "reddit_session=\"abc\" ; a=1".into(),
            source: TEST_COOKIE_SOURCE,
        };
        assert_eq!(quoted.secrets(), [quoted.header.as_str(), "abc"]);
        let unnamed = SessionCookie {
            header: "a=1".into(),
            source: TEST_COOKIE_SOURCE,
        };
        assert_eq!(unnamed.secrets(), ["a=1"]);
    }

    #[test]
    fn names_a_bare_session_value_and_keeps_named_cookies() {
        let cases = [
            ("  abc.def-ghi\n", "reddit_session=abc.def-ghi"),
            ("YWJjZA=", "reddit_session=YWJjZA="),
            ("YWJj==", "reddit_session=YWJj=="),
            ("reddit_session=abc\n", "reddit_session=abc"),
            ("reddit_session=YWJj==", "reddit_session=YWJj=="),
            (
                " reddit_session=abc; token_v2=x ",
                "reddit_session=abc; token_v2=x",
            ),
            (" a=1;reddit_session=abc ", "a=1;reddit_session=abc"),
            ("a=1;  reddit_session=abc", "a=1;  reddit_session=abc"),
            ("a=1; b=2", "a=1; b=2"),
            ("\"abc\"", "reddit_session=abc"),
            (" \"reddit_session=abc\"\n", "reddit_session=abc"),
        ];
        assert_sends(&cases);
        assert_no_session(&[
            " \n",
            "\"\"",
            "reddit_session=",
            " reddit_session= \n",
            "\"reddit_session=\"",
            "a=1; reddit_session=",
            "reddit_session= ; a=1",
        ]);
        assert!(is_configured_cookie("abc"));
    }

    #[test]
    fn strips_every_matched_quote_pair_and_treats_bare_quotes_as_unset() {
        let cases = [
            ("\"abc", "reddit_session=\"abc"),
            ("abc\"", "reddit_session=abc\""),
            ("\"\"abc\"", "reddit_session=\"abc"),
            ("\"\"abc\"\"", "reddit_session=abc"),
            ("\"\"abc==\"\"", "reddit_session=abc=="),
            ("\" \"abc\" \"", "reddit_session=abc"),
            ("\"\"reddit_session=abc\"\"", "reddit_session=abc"),
            ("\"abc==\";=", "reddit_session=abc=="),
            ("=;\"abc==\"", "reddit_session=abc=="),
            ("\"a=1;;b=2\"", "a=1;b=2"),
            (
                "reddit_session=\"; reddit_session=abc",
                "reddit_session=abc",
            ),
        ];
        assert_sends(&cases);
        assert_no_session(&[
            "\"",
            " \" \n",
            "\"\"\"",
            "\"\"\"\"",
            "\" \"",
            "reddit_session=\"",
            "reddit_session=\"\"",
            "a=1; reddit_session=\" \"",
        ]);
    }

    #[test]
    fn a_sent_cookie_shapes_to_itself() {
        let cases = [
            ("\"\"abc==\"\"", "reddit_session=abc=="),
            ("\"abc==\";=", "reddit_session=abc=="),
            ("=;\"abc==\"", "reddit_session=abc=="),
            (
                "\"a=1;reddit_session=abc\";reddit_session=def",
                "a=1;reddit_session=abc",
            ),
            (
                "reddit_session=;\"a=1;reddit_session=abc\"",
                "a=1;reddit_session=abc",
            ),
            ("a=1;\"reddit_session=abc\"", "a=1;\"reddit_session=abc\""),
        ];
        assert_sends(&cases);
        for (_, sent) in cases {
            assert_eq!(
                session_cookie(sent, TEST_COOKIE_SOURCE).as_deref(),
                Ok(sent),
                "{sent:?}"
            );
        }
    }

    #[test]
    fn a_cookie_of_only_separators_is_no_cookie() {
        assert_no_session(&[
            ";",
            "=",
            "=;",
            " ; = ;\n",
            "\"=\"",
            "reddit_session==",
            "reddit_session=;=",
            "a=1; reddit_session= =",
        ]);
        let cases = [
            ("reddit_session==; reddit_session=abc", "reddit_session=abc"),
            ("reddit_session=abc; =; ;", "reddit_session=abc"),
            ("abc=", "reddit_session=abc="),
            ("abc;", "reddit_session=abc"),
            (" ;abc; \n", "reddit_session=abc"),
            ("YWJj==;", "reddit_session=YWJj=="),
            ("\"abc;\"", "reddit_session=abc"),
            (" \"abc;\"\n", "reddit_session=abc"),
            ("\"abc\";", "reddit_session=abc"),
            (";;reddit_session=x;", "reddit_session=x"),
            ("a=1;;", "a=1"),
            ("a=1; ;b=2;", "a=1;b=2"),
        ];
        assert_sends(&cases);
    }

    #[test]
    fn sends_only_the_first_non_empty_session_whatever_the_order() {
        let cases = [
            ("reddit_session=; reddit_session=abc", "reddit_session=abc"),
            ("reddit_session=abc; reddit_session=", "reddit_session=abc"),
            (
                "reddit_session=abc;reddit_session=def",
                "reddit_session=abc",
            ),
            (
                "a=1; reddit_session= ; reddit_session=abc; b=2; reddit_session=def",
                "a=1; reddit_session=abc; b=2",
            ),
            ("reddit_session=abc;", "reddit_session=abc"),
            ("a=1;; reddit_session=abc", "a=1; reddit_session=abc"),
        ];
        assert_sends(&cases);
        assert!(!is_configured_cookie("reddit_session=; reddit_session= "));
    }

    #[test]
    fn names_a_session_cookie_only_by_its_name() {
        let cases = [
            ("abc.def-ghi", CookieForm::Bare),
            ("YWJjZA=", CookieForm::Bare),
            ("YWJj==", CookieForm::Bare),
            ("reddit_session=abc", CookieForm::Named),
            ("reddit_session=abc; token_v2=x", CookieForm::Named),
            ("a=1; reddit_session=abc", CookieForm::Named),
            ("a=1;reddit_session=abc", CookieForm::Named),
            ("a=reddit_session=1", CookieForm::OtherCookies),
            ("a=1; b=x reddit_session=2", CookieForm::OtherCookies),
            ("a=1; b=2", CookieForm::OtherCookies),
            ("token_v2=x", CookieForm::OtherCookies),
        ];
        for (trimmed, form) in cases {
            assert_eq!(CookieForm::try_from(trimmed), Ok(form), "{trimmed:?}");
        }
        assert_eq!(CookieForm::try_from(""), Err(NoSession));
    }

    /// The pieces of a configured cookie the shaping rules care about: names, separators,
    /// padding and blank space.
    const COOKIE_PIECES: [&str; 11] = [
        "reddit_session=",
        "reddit_session",
        "abc123",
        "eyJhbGci==",
        "token_v2=xyz",
        "a=1",
        ";",
        "; ",
        "=",
        " ",
        "\t",
    ];

    /// A configured cookie value assembled from `pieces`.
    fn configured_cookie(pieces: Vec<&'static str>) -> impl Strategy<Value = String> {
        prop::collection::vec(prop::sample::select(pieces), 0..10)
            .prop_map(|pieces| pieces.concat())
    }

    /// Asserts that `raw` is sent exactly when it configures a session, as a header that
    /// shapes to itself, with no blank pair and at most one, non-blank, `reddit_session`,
    /// and made only of `raw`'s own pairs (a bare value gaining its `reddit_session=`).
    fn assert_well_shaped(raw: &str) -> Result<(), TestCaseError> {
        let sent = session_cookie(raw, TEST_COOKIE_SOURCE);
        prop_assert_eq!(is_configured_cookie(raw), sent.is_ok(), "{:?}", raw);
        let Ok(sent) = sent else {
            return Ok(());
        };
        let resent = session_cookie(&sent, TEST_COOKIE_SOURCE);
        prop_assert_eq!(resent.as_deref(), Ok(sent.as_str()), "{:?}", raw);
        let pairs: Vec<&str> = sent.split(';').collect();
        prop_assert!(
            !pairs.iter().any(|pair| is_blank(pair)),
            "{:?} -> {:?}",
            raw,
            sent
        );
        let sessions: Vec<&str> = pairs
            .iter()
            .filter_map(|pair| session_value(pair))
            .collect();
        prop_assert!(sessions.len() <= 1, "{:?} -> {:?}", raw, sent);
        prop_assert!(
            !sessions.iter().any(|session| is_blank(session)),
            "{:?} -> {:?}",
            raw,
            sent
        );
        let is_bare = |pair: &str| {
            pairs.len() == 1
                && pair.strip_prefix("reddit_session=").is_some_and(|value| {
                    !value.trim_end_matches('=').contains('=') && raw.contains(value)
                })
        };
        prop_assert!(
            pairs.iter().all(|pair| raw.contains(pair) || is_bare(pair)),
            "{:?} -> {:?}",
            raw,
            sent
        );
        Ok(())
    }

    proptest! {
        #![proptest_config(crate::test_support::proptest_config())]

        #[test]
        fn any_text_is_shaped_into_a_well_formed_cookie(raw in any::<String>()) {
            assert_well_shaped(&raw)?;
        }

        #[test]
        fn a_cookie_is_shaped_into_a_well_formed_cookie(
            raw in configured_cookie(COOKIE_PIECES.to_vec()),
        ) {
            assert_well_shaped(&raw)?;
        }

        #[test]
        fn a_quoted_cookie_is_shaped_into_a_well_formed_cookie(
            raw in (configured_cookie([COOKIE_PIECES.as_slice(), &["\""]].concat()), 0..3usize)
                .prop_map(|(value, quote_pairs)| {
                    let quotes = "\"".repeat(quote_pairs);
                    format!("{quotes}{value}{quotes}")
                }),
        ) {
            assert_well_shaped(&raw)?;
        }
    }
}
