use proptest::prelude::*;
use serde_json::json;

use super::*;
use crate::keys::HackerNewsKeys;
use crate::test_support::{capturing_logs, url};

const ID: &str = "aa5a315d61ae9438b18d";

fn gist(value: serde_json::Value) -> GitHubGist {
    serde_json::from_value(value).unwrap()
}

/// A gist by `someone` with two files, as `/gists/starred` lists it.
fn two_file_gist(description: Option<&str>) -> GitHubGist {
    gist(json!({
        "id": ID,
        "html_url": format!("https://gist.github.com/{ID}"),
        "description": description,
        "files": {
            "b.rs": { "filename": "b.rs", "language": "Rust" },
            "a.py": { "filename": "a.py", "language": "Python" },
            "c.rs": { "filename": "c.rs", "language": "Rust" },
            "notes": { "filename": "notes", "language": null },
        },
        "owner": { "login": "Someone" },
        "created_at": "2020-01-02T03:04:05Z",
        "updated_at": "2024-05-06T07:08:09Z",
    }))
}

fn default_config() -> GistConfig {
    crate::github::GitHubConfig::default().gists
}

#[test]
fn a_gist_draft_is_shaped_like_a_star() {
    let draft = two_file_gist(Some("A  handy\nscript"))
        .into_draft(&default_config())
        .unwrap();
    let bookmark = draft.bookmark;
    assert_eq!(
        bookmark.url.as_str(),
        format!("https://gist.github.com/Someone/{ID}"),
        "the owner form cleanup canonicalizes to, not the API's owner-less html_url"
    );
    assert_eq!(bookmark.title, "A handy script");
    assert_eq!(
        bookmark.note,
        "<blockquote>A  handy\nscript</blockquote>\n\nFiles: a.py, b.rs, c.rs, notes"
    );
    assert_eq!(
        bookmark.tags,
        [
            "github-star",
            "github-gist",
            "lang:python",
            "lang:rust",
            "author:github:Someone"
        ]
    );
    assert_eq!(bookmark.timestamp, None, "`now` is the default post date");
    assert_eq!(draft.dedup_key, format!("gist.github.com/{ID}"));
}

#[test]
fn a_gist_without_a_description_is_titled_by_its_first_file() {
    for description in [None, Some(""), Some("  ")] {
        let gist = two_file_gist(description);
        assert_eq!(gist.title(), "a.py", "{description:?}");
        assert_eq!(gist.note(), "Files: a.py, b.rs, c.rs, notes");
    }
    let empty = gist(json!({ "id": ID, "html_url": format!("https://gist.github.com/{ID}") }));
    assert_eq!(empty.title(), ID);
    assert_eq!(empty.note(), "");
}

#[test]
fn an_anonymous_gist_keeps_the_apis_url_and_gets_no_owner_tag() {
    let draft = gist(json!({
        "id": ID,
        "html_url": format!("https://gist.github.com/{ID}"),
        "files": { "a.sh": null },
    }))
    .into_draft(&default_config())
    .unwrap();
    assert_eq!(
        draft.bookmark.url.as_str(),
        format!("https://gist.github.com/{ID}")
    );
    assert_eq!(draft.bookmark.tags, ["github-star", "github-gist"]);
    assert_eq!(draft.bookmark.title, "a.sh");
}

#[test]
fn a_gist_with_an_unparseable_url_makes_no_draft() {
    let anonymous = gist(json!({ "id": ID, "html_url": "not a url" }));
    assert_eq!(anonymous.into_draft(&default_config()), None);
}

#[test]
fn the_gist_post_date_picks_created_or_updated() {
    let dated = |post_date| {
        let cfg = GistConfig {
            post_date,
            ..default_config()
        };
        two_file_gist(None)
            .into_draft(&cfg)
            .unwrap()
            .bookmark
            .timestamp
    };
    assert_eq!(dated(GistPostDate::Now), None);
    assert_eq!(
        dated(GistPostDate::Created),
        crate::timefmt::parse_rfc3339("2020-01-02T03:04:05Z")
    );
    assert_eq!(
        dated(GistPostDate::Updated),
        crate::timefmt::parse_rfc3339("2024-05-06T07:08:09Z")
    );
}

/// As a star is dated: a fraction would differ from the whole-second date Pinboard stores
/// and be rewritten on every cleanup; an offset would show in backup's export.
#[test]
fn a_gist_is_dated_in_utc_at_whole_seconds() {
    let gist = gist(json!({
        "id": ID,
        "html_url": format!("https://gist.github.com/{ID}"),
        "created_at": "2020-01-02T03:04:05.678+01:00",
    }));
    assert_eq!(
        gist.post_date(GistPostDate::Created)
            .and_then(crate::timefmt::to_rfc3339)
            .as_deref(),
        Some("2020-01-02T02:04:05Z")
    );
}

#[tokio::test]
async fn a_gist_date_that_cannot_be_read_is_warned_about() {
    let gist = gist(json!({
        "id": ID,
        "html_url": format!("https://gist.github.com/{ID}"),
        "created_at": "yesterday",
    }));
    let (date, logs) = capturing_logs(async { gist.post_date(GistPostDate::Created) }).await;
    assert_eq!(date, None);
    let warning = format!("WARN gist {ID}: unparseable date \"yesterday\", dropping it");
    assert_eq!(logs, [warning]);
}

#[test]
fn gist_tags_follow_their_own_config_and_an_empty_prefix_disables_one() {
    let cfg = GistConfig {
        tags: vec!["gist".into(), String::new()],
        lang_prefix: String::new(),
        author_prefix: "by:".into(),
        ..default_config()
    };
    let draft = two_file_gist(None).into_draft(&cfg).unwrap();
    assert_eq!(draft.bookmark.tags, ["gist", "by:Someone"]);
}

#[test]
fn gist_config_inherits_the_stars_tags_with_github_gist_added() {
    let tags = crate::test_support::strings;
    let inherited = GistConfig::inheriting(&tags(&["star", "extra"]), "l:", "a:");
    assert_eq!(inherited.tags, tags(&["star", "extra", "github-gist"]));
    assert_eq!(inherited.lang_prefix, "l:");
    assert_eq!(inherited.author_prefix, "a:");
    assert!(inherited.enabled);
    assert_eq!(inherited.post_date, GistPostDate::Now);
    assert_eq!(
        GistConfig::inheriting(&tags(&["github-gist"]), "l:", "a:").tags,
        tags(&["github-gist"]),
        "not twice"
    );
}

#[test]
fn gist_root_id_finds_the_id_with_or_without_an_owner() {
    let root = |s: &str| gist_root_id(&url(s));
    assert_eq!(
        root(&format!("https://gist.github.com/{ID}")),
        Some(ID.into())
    );
    for suffix in [".git/", ".GIT", ".Git", ".git.git", ".GIT.git/"] {
        assert_eq!(
            root(&format!("https://gist.github.com/Someone/{ID}{suffix}")),
            Some(ID.into()),
            "{suffix}"
        );
    }
    assert_eq!(
        root("https://gist.github.com/someone/0123456789abcdef0123456789ABCDEF"),
        Some("0123456789abcdef0123456789abcdef".into())
    );
    assert_eq!(root("https://gist.github.com/42"), Some("42".into()));
    for www in [
        format!("https://www.gist.github.com/{ID}.git"),
        format!("https://WWW.Gist.GitHub.com/Someone/{ID}"),
    ] {
        assert_eq!(root(&www), Some(ID.into()), "{www}");
    }
    for not_a_root in [
        "https://gist.github.com/someone".to_owned(),
        "https://gist.github.com/deadbeef".to_owned(),
        "https://gist.github.com/starred".to_owned(),
        format!("https://gist.github.com/someone/{ID}/0123abc"),
        format!("https://gist.githubusercontent.com/someone/{ID}/raw"),
        format!("https://github.com/someone/{ID}"),
        "https://gist.github.com/".to_owned(),
        format!("https://www.www.gist.github.com/{ID}"),
        format!("https://api.gist.github.com/{ID}"),
    ] {
        assert_eq!(root(&not_a_root), None, "{not_a_root}");
    }
}

#[test]
fn gist_root_id_reads_an_owner_less_revision_as_a_deep_link() {
    let root = |s: &str| gist_root_id(&url(s));
    let revision = "0123456789abcdef0123456789abcdef01234567";
    for deep_link in [
        format!("https://gist.github.com/{ID}/{revision}"),
        format!("https://gist.github.com/{ID}/{}/", revision.to_uppercase()),
        format!("https://www.gist.github.com/{ID}/{revision}"),
        format!("https://gist.github.com/42/{revision}"),
        format!("https://gist.github.com/{ID}/{revision}.git"),
        format!("https://gist.github.com/{revision}"),
    ] {
        assert_eq!(root(&deep_link), None, "{deep_link}");
    }
    assert_eq!(
        root(&format!("https://gist.github.com/someone/{ID}")),
        Some(ID.into()),
        "a 20-character id is no revision"
    );
    let hex32 = "0123456789abcdef0123456789abcdef";
    assert_eq!(
        root(&format!("https://gist.github.com/{hex32}/{hex32}")),
        Some(hex32.into()),
        "nor a 32-character one, after an all-hex owner"
    );
}

#[test]
fn gist_post_date_parses_its_three_values_and_never_quotes_a_bad_one() {
    let parse = |text: &str| text.parse::<GistPostDate>();
    assert_eq!(parse("now"), Ok(GistPostDate::Now));
    assert_eq!(parse("created"), Ok(GistPostDate::Created));
    assert_eq!(parse(" updated "), Ok(GistPostDate::Updated));
    let error = parse("ghp_SECRET").unwrap_err();
    assert!(error.contains("`gist_post_date`"), "{error}");
    assert!(!error.contains("SECRET"), "{error}");
}

/// A gist id as GitHub hands them out: all digits for the oldest, else 20 or 32 hex
/// characters, in either case.
fn gist_id() -> impl Strategy<Value = String> {
    prop_oneof!["[1-9][0-9]{0,9}", "[0-9a-fA-F]{20}", "[0-9a-fA-F]{32}"]
}

const LOGIN: &str = "[A-Za-z0-9]([A-Za-z0-9-]{0,10}[A-Za-z0-9])?";

proptest! {
    #![proptest_config(crate::test_support::proptest_config())]

    /// The stored owner may differ from the API's, as after a rename, the host may carry
    /// `www.`, and the id `.git` suffixes in any case: the key ignores all three.
    #[test]
    fn a_gist_root_keys_the_same_once_canonicalized(
        id in gist_id(),
        owner in proptest::option::of(LOGIN),
        stored_owner in proptest::option::of(LOGIN),
        scheme in prop::sample::select(vec!["http", "https"]),
        host in prop::sample::select(vec![
            GIST_HOST,
            "www.gist.github.com",
            "WWW.Gist.GitHub.com",
        ]),
        git_suffix in "(\\.[gG][iI][tT]){0,2}",
        suffix in prop::sample::select(vec!["", "/", "?file=a.rs", "#file-a-rs"]),
    ) {
        let path = stored_owner
            .as_ref()
            .map_or_else(|| id.clone(), |stored_owner| format!("{stored_owner}/{id}"));
        let stored = url(&format!("{scheme}://{host}/{path}{git_suffix}{suffix}"));
        let id = id.to_ascii_lowercase();
        prop_assert_eq!(gist_root_id(&stored), Some(id.clone()), "{}", stored);
        let canonical = gist(json!({
            "id": id,
            "html_url": format!("https://{GIST_HOST}/{id}"),
            "files": {},
            "owner": owner.map(|login| json!({ "login": login })),
        }))
        .canonical_url()
        .expect("a canonical URL");
        prop_assert!(GitHubKeys.dedup_key(&stored).is_some(), "{} has no key", stored);
        prop_assert_eq!(
            GitHubKeys.dedup_key(&canonical),
            GitHubKeys.dedup_key(&stored),
            "{} -> {}",
            stored,
            canonical
        );
        let hackernews = HackerNewsKeys::default();
        prop_assert_eq!(
            hackernews.dedup_key(&canonical),
            hackernews.dedup_key(&stored),
            "{} -> {}",
            stored,
            canonical
        );
    }

    /// A revision, with or without its owner, is a deep link `cleanup github` never moves,
    /// so it keys on its own URL.
    #[test]
    fn a_gist_revision_keys_on_its_own_url(
        id in gist_id(),
        revision in "[0-9a-fA-F]{40}",
        owner in proptest::option::of(LOGIN),
        host in prop::sample::select(vec![GIST_HOST, "www.gist.github.com"]),
        git_suffix in "(\\.[gG][iI][tT]){0,2}",
        suffix in prop::sample::select(vec!["", "/", "?file=a.rs", "#file-a-rs"]),
    ) {
        let path = owner.as_ref().map_or_else(
            || format!("{id}/{revision}{git_suffix}"),
            |owner| format!("{owner}/{id}/{revision}{git_suffix}"),
        );
        let stored = url(&format!("https://{host}/{path}{suffix}"));
        prop_assert_eq!(gist_root_id(&stored), None, "{}", stored);
        let query = stored.query().map_or_else(String::new, |query| format!("?{query}"));
        let own_url = format!("{GIST_HOST}/{}{query}", path.to_ascii_lowercase());
        prop_assert_eq!(
            GitHubKeys.dedup_key(&stored),
            Some(own_url.clone().into()),
            "{}",
            stored
        );
        prop_assert_eq!(
            HackerNewsKeys::default().dedup_key(&stored),
            Some(own_url.into()),
            "{}",
            stored
        );
    }
}
