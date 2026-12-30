use proptest::prelude::*;

use super::*;
use crate::keys::RedditKeys;
use crate::source::UrlKey;

#[test]
fn an_unknown_media_type_is_refused() {
    let parse = |types: &str| Config::parse(&format!("[[reddit]]\ntag_media_types = {types}\n"));
    for types in ["[]", "[\"video\"]", "[\"image\", \"video\"]"] {
        parse(types).expect(types);
    }
    assert_eq!(
        parse("[\"image\", \"videos\"]").unwrap_err().to_string(),
        "config: `reddit[0].tag_media_types[1]` must be `image` or `video`"
    );
}

#[test]
fn empty_config_is_all_defaults() {
    let cfg = Config::parse("").unwrap();
    assert!(cfg.reddit.is_empty(), "{:?}", cfg.reddit);
    assert!(cfg.pinboard.is_empty(), "{:?}", cfg.pinboard);
    assert_eq!(cfg.hooks.on_auth_failure, None);
    assert_eq!(cfg.defaults.pinboard.limit, None);
    assert_eq!(cfg.defaults.reddit.toread, None);
}

fn assert_error_hides(text: &str, secret: &str, location: &str) {
    let err = Config::parse(text).expect_err("malformed config must not parse");
    for rendered in [format!("{err}"), format!("{err:#}"), format!("{err:?}")] {
        assert!(!rendered.contains(secret), "leaked {secret}: {rendered}");
        assert!(rendered.contains(location), "no {location} in: {rendered}");
    }
}

#[test]
fn syntax_error_on_an_inline_secret_reports_position_not_the_line() {
    assert_error_hides(
        "[hooks]\n\n[[pinboard]]\ntoken = \"user:SECRET123\ntoread = true\n",
        "SECRET123",
        "line 4, column",
    );
    assert_error_hides(
        "[[reddit]]\nname = \"main\"\ncookie = reddit_session=SECRET456\n",
        "SECRET456",
        "line 3, column",
    );
}

#[test]
fn type_error_on_an_inline_secret_reports_position_not_the_line() {
    assert_error_hides(
        "[[pinboard]]\ntoken = [\"SECRET789\"]\n",
        "SECRET789",
        "line 2, column 9",
    );
}

#[test]
fn limit_takes_auto_all_or_a_positive_count() {
    let limit = |value: &str| {
        Config::parse(&format!("[[pinboard]]\nlimit = {value}\n"))
            .unwrap()
            .pinboard[0]
            .limit
    };
    assert_eq!(limit("\"auto\""), Some(SyncLimit::Auto));
    assert_eq!(limit("\"all\""), Some(SyncLimit::All));
    assert_eq!(
        limit("25"),
        Some(SyncLimit::Max(NonZeroUsize::new(25).unwrap()))
    );
    assert_eq!(SyncLimit::default(), SyncLimit::Auto);
}

proptest! {
    #![proptest_config(crate::test_support::proptest_config())]

    #[test]
    fn a_count_reads_the_same_as_a_number_or_a_string(
        count in prop_oneof![1..=10_000i64, 1..=i64::MAX],
    ) {
        let limit = |value: &str| {
            Config::parse(&format!("[[pinboard]]\nlimit = {value}\n"))
                .unwrap()
                .pinboard[0]
                .limit
        };
        let expected = usize::try_from(count)
            .ok()
            .and_then(NonZeroUsize::new)
            .map(SyncLimit::Max);
        prop_assert_eq!(limit(&count.to_string()), expected);
        prop_assert_eq!(limit(&format!("\"{count}\"")), expected);
        prop_assert_eq!(limit(&format!("\" {count} \"")), expected);
    }

    #[test]
    fn a_bad_limit_never_echoes_the_value(value in "[A-Za-z][A-Za-z0-9_]{7,39}") {
        assert_error_hides(
            &format!("[[pinboard]]\nlimit = \"{value}\"\n"),
            &value,
            "`limit` must be `auto`",
        );
    }

    /// Negative counts, and counts too large for a `usize` (and for TOML), bare or quoted.
    #[test]
    fn a_bad_numeric_limit_never_echoes_the_value(
        value in prop_oneof!["-[1-9][0-9]{7,12}", "[1-9][0-9]{20,29}"],
        quoted in any::<bool>(),
    ) {
        let written = if quoted { format!("\"{value}\"") } else { value.clone() };
        let error = Config::parse(&format!("[[pinboard]]\nlimit = {written}\n"))
            .expect_err("an out-of-range limit must not parse");
        for rendered in [format!("{error}"), format!("{error:#}"), format!("{error:?}")] {
            prop_assert!(!rendered.contains(&value), "leaked {}: {}", value, rendered);
        }
    }
}

#[test]
fn a_bad_limit_names_the_field_not_the_value() {
    for (value, column) in [("0", 9), ("-3", 9), ("\"SECRET42\"", 9), ("1.5", 9)] {
        assert_error_hides(
            &format!("[[hackernews]]\nlimit = {value}\n"),
            "SECRET42",
            &format!("line 2, column {column}: `limit` must be `auto` (no cap;"),
        );
    }
    assert_error_hides(
        "[[hackernews]]\nlimit = [\"SECRET43\"]\n",
        "SECRET43",
        "line 2, column 9: invalid type: sequence, expected `limit` as `auto`",
    );
    assert_error_hides(
        "[[hackernews]]\nlimit = true\n",
        "`true`",
        "line 2, column 9: invalid type: boolean, expected `limit` as `auto`",
    );
}

#[test]
fn secret_under_a_non_string_key_is_not_quoted_back() {
    assert_error_hides(
        "[[pinboard]]\nrate_limit_secs = \"user:SECRET321\"\n",
        "SECRET321",
        "line 2, column 19: invalid type: string, expected u64; in `pinboard.rate_limit_secs`",
    );
    assert_error_hides(
        "[[reddit]]\ntoread = \"reddit_session=SECRET654, expected x\"\n",
        "SECRET654",
        "line 2, column 10: invalid type: string, expected a boolean",
    );
    assert_error_hides(
        "[[github]]\ntag_lang_prefix = 5\n",
        "`5`",
        "invalid type: integer, expected a string",
    );
}

#[test]
fn a_word_a_setting_does_not_take_is_not_quoted_back() {
    const LINKDING: &str = "[[linkding]]\nurl = \"https://links.example.com\"\n";
    for (key, wanted) in [
        (
            "note_field",
            "expected `notes` or `description`; in `linkding.note_field`",
        ),
        (
            "quote_style",
            "expected `markdown` or `html`; in `linkding.quote_style`",
        ),
        (
            "import.note_field",
            "expected one of `notes`, `description`, `both`; in `linkding.import.note_field`",
        ),
        (
            "import.date",
            "expected `keep` or `now`; in `linkding.import.date`",
        ),
    ] {
        for value in ["SECRET", "SECRET`, expected `x", "SECRET\\nSECRET"] {
            assert_error_hides(
                &format!("{LINKDING}{key} = \"{value}\"\n"),
                "SECRET",
                &format!(": unknown variant, {wanted}"),
            );
        }
    }
}

#[test]
fn an_old_name_in_rename_tags_is_no_part_of_the_key_shown() {
    for name in ["SECRET", "\"SECRET.x\"", "\"a`b.SECRET\"", "\"a\\nSECRET\""] {
        assert_error_hides(
            &format!(
                "[[linkding]]\nurl = \"https://links.example.com\"\n\
                 import.rename_tags = {{ {name} = 5 }}\n"
            ),
            "SECRET",
            ": invalid type: integer, expected a string; in `linkding.import.rename_tags`",
        );
    }
}

#[test]
fn validation_error_names_the_field_not_the_value() {
    assert_error_hides(
        "[[reddit]]\nusername = \"a\"\n[[reddit]]\ntags = [\"reddit\", \"reddit_session=SECRET1 x\"]\n",
        "SECRET1",
        "`reddit[1].tags[1]` must not contain whitespace",
    );
    assert_error_hides(
        "[[github]]\ntag_lang_prefix = \"ghp SECRET2\"\n",
        "SECRET2",
        "`github[0].tag_lang_prefix` must not contain whitespace",
    );
    assert_error_hides(
        "[[github]]\ntag_author_prefix = \"ghp SECRET12\"\n",
        "SECRET12",
        "`github[0].tag_author_prefix` must not contain whitespace",
    );
    assert_error_hides(
        "[[hackernews]]\ntag_link = \"x SECRET3\"\n",
        "SECRET3",
        "`hackernews[0].tag_link` must not contain whitespace",
    );
    assert_error_hides(
        "[[reddit]]\nreddit_domain = \"user:SECRET4/x\"\n",
        "SECRET4",
        "`reddit[0].reddit_domain` contains a `/`",
    );
    assert_error_hides(
        "[[reddit]]\nreddit_domain = \"reddit_session=SECRET5 x\"\n",
        "SECRET5",
        "`reddit[0].reddit_domain` contains whitespace",
    );
    assert_error_hides(
        "[[reddit]]\nusername = \"a\"\n[[reddit]]\nreddit_domain = \"SECRET7.example:8080\"\n",
        "SECRET7",
        "`reddit[1].reddit_domain` contains a `:` (a port is not allowed)",
    );
    for not_a_host in [
        "user@SECRET8.example",
        "SECRET8%2Eexample",
        "[::SECRET8]:8080",
    ] {
        assert_error_hides(
            &format!("[[reddit]]\nreddit_domain = \"{not_a_host}\"\n"),
            "SECRET8",
            "`reddit[0].reddit_domain` is not a valid host",
        );
    }
    assert_error_hides(
        "[[reddit]]\nreddit_domain = \"SECRET9.example.\"\n",
        "SECRET9",
        "`reddit[0].reddit_domain` ends with a `.`",
    );
    assert_error_hides(
        "[[reddit]]\nreddit_domain = \"SECRET10.b\u{fc}cher.example\"\n",
        "SECRET10",
        "`reddit[0].reddit_domain` is not ASCII",
    );
    assert_error_hides(
        "[[reddit]]\nreddit_domain = \"\"\n",
        "SECRET",
        "`reddit[0].reddit_domain` is empty",
    );
    assert_error_hides(
        "[[github]]\nname = \"SECRET6\"\n[[github]]\n[[github]]\nname = \"SECRET6\"\n",
        "SECRET6",
        "github[2] has the same account name as github[0]",
    );
    assert_error_hides(
        "[[github]]\ntoken = \"ghp_SECRET7\"\n[[github]]\nname = \"work\"\n\
         [[github]]\nname = \"\"\ntoken = \"ghp_SECRET8\"\n",
        "SECRET",
        "github[0] and github[2] would both back up as `github-default`",
    );
}

/// A blank directory is refused at parse, as `backup` refuses it, so `config check` can't
/// pass a config the timer's run then rejects.
#[test]
fn a_blank_backup_directory_is_rejected() {
    for blank in ["", " ", "\t\n"] {
        let text = format!("[backup]\ndirectory = {blank:?}\n");
        assert_error_hides(&text, "SECRET", "backup.directory must not be empty");
    }
}

/// HackerNews favorites are public, so no hook could ever run for them.
#[test]
fn an_auth_failure_hook_is_refused_for_hackernews_alone() {
    let hook = "on_auth_failure = \"notify SECRET\"\n";
    assert_error_hides(
        &format!("[defaults.hackernews]\n{hook}"),
        "SECRET",
        "`defaults.hackernews.on_auth_failure` would never run",
    );
    for source in ["reddit", "github"] {
        Config::parse(&format!("[defaults.{source}]\n{hook}")).unwrap();
    }
}

#[test]
fn a_github_name_that_slugs_to_default_counts_as_unnamed() {
    for second_name in ["default", "Default", "!!", " "] {
        let text = format!("[[github]]\n[[github]]\nname = \"{second_name}\"\n");
        let error = format!("{:#}", Config::parse(&text).unwrap_err());
        assert!(
            error.contains("github[0] and github[1] would both back up"),
            "{second_name:?}: {error}"
        );
    }
}

#[test]
fn one_unnamed_github_account_is_fine() {
    let config = Config::parse("[[github]]\n[[github]]\nname = \"work\"\n").unwrap();
    assert_eq!(config.github.len(), 2);
}

#[test]
fn two_reddit_or_hn_accounts_with_neither_name_nor_username_are_rejected() {
    assert_error_hides(
        "[[reddit]]\ncookie = \"reddit_session=SECRET1\"\n[[reddit]]\nusername = \"alice\"\n\
         [[reddit]]\ncookie_file = \"/run/SECRET2\"\n",
        "SECRET",
        "reddit[0] and reddit[2] would both back up as `reddit-default`; give one of them \
         a distinct `name` (or, with no `name`, `username`)",
    );
    assert_error_hides(
        "[[hackernews]]\n[[hackernews]]\ntags = [\"SECRET3\"]\n",
        "SECRET",
        "hackernews[0] and hackernews[1] would both back up as `hackernews-default`",
    );
}

#[test]
fn a_secret_set_two_ways_is_refused_without_quoting_it() {
    for (table, at, key) in [
        ("[[pinboard]]", "pinboard[0]", "token"),
        ("[[reddit]]", "reddit[0]", "username"),
        ("[[reddit]]", "reddit[0]", "cookie"),
        ("[[github]]", "github[0]", "token"),
        ("[[hackernews]]", "hackernews[0]", "username"),
    ] {
        for (one, other) in [("", "_env"), ("", "_file"), ("_env", "_file")] {
            assert_error_hides(
                &format!("{table}\n{key}{one} = \"SECRET\"\n{key}{other} = \"SECRET\"\n"),
                "SECRET",
                &format!(
                    "`{at}` sets more than one of `{key}`, `{key}_env` and `{key}_file`; keep one"
                ),
            );
        }
    }
}

/// A likely slip is to put the secret itself, or `$NAME`, where the name goes.
#[test]
fn an_env_key_takes_only_a_variable_name() {
    for value in [
        "",
        "$SECRET",
        "user:SECRET",
        "SECRET X",
        "1SECRET",
        "ghp_SECRET",
        "github_pat_SECRET",
    ] {
        assert_error_hides(
            &format!("[[github]]\ntoken_env = \"{value}\"\n"),
            "SECRET",
            "`github[0].token_env` must be the bare name of an environment variable, like \
             \"MY_TOKEN\"",
        );
    }
    Config::parse("[[github]]\ntoken_env = \"_Work_2\"\n").unwrap();
}

/// The username a selector and a backup stem fall back on has to be in the config itself,
/// not in a variable or a file it names.
#[test]
fn reddit_and_hn_accounts_told_apart_by_username_alone_are_fine() {
    for source in ["reddit", "hackernews"] {
        for text in [
            format!("[[{source}]]\nusername = \"alice\"\n[[{source}]]\nusername = \"bob\"\n"),
            format!("[[{source}]]\n[[{source}]]\nusername = \"bob\"\n"),
            format!("[[{source}]]\n[[{source}]]\nname = \"work\"\n"),
        ] {
            Config::parse(&text).unwrap_or_else(|e| panic!("{text:?}: {e:#}"));
        }
    }
}

#[test]
fn account_names_that_slug_alike_are_rejected_without_quoting_them() {
    for (source, field) in [
        ("github", "name"),
        ("reddit", "username"),
        ("hackernews", "name"),
    ] {
        for (first, second) in [
            ("secret.a", "secret/a"),
            ("Secret", "secret"),
            ("secret-x", "secret x!"),
        ] {
            assert_error_hides(
                &format!(
                    "[[{source}]]\n{field} = \"{first}\"\n[[{source}]]\nname = \"other\"\n\
                     [[{source}]]\n{field} = \"{second}\"\n"
                ),
                "ecret",
                &format!(
                    "{source}[0] and {source}[2] would back up to the same files, since \
                     their account names make the same file name"
                ),
            );
        }
    }
    Config::parse("[[reddit]]\nusername = \"a.b\"\n[[reddit]]\nname = \"a.c\"\n").unwrap();
}

#[test]
fn a_reddit_name_that_slugs_to_default_hides_its_username() {
    let error =
        Config::parse("[[reddit]]\n[[reddit]]\nname = \"\"\nusername = \"bob\"\n").unwrap_err();
    assert!(
        format!("{error:#}").contains("reddit[0] and reddit[1] would both back up"),
        "{error:#}"
    );
}

#[test]
fn debug_of_a_parsed_config_redacts_inline_secrets() {
    let cfg = Config::parse(
        "[[pinboard]]\ntoken = \"user:PINSECRET\"\n\
         [[reddit]]\ncookie = \"reddit_session=REDDITSECRET\"\n\
         [[reddit]]\nusername = \"alt\"\ncookie_file = \"/run/cookie\"\n\
         [[github]]\ntoken = \"ghp_GITHUBSECRET\"\n\
         [[github]]\nname = \"slip\"\ntoken_env = \"MISPLACED\"\n",
    )
    .unwrap();
    for rendered in [format!("{cfg:?}"), format!("{cfg:#?}")] {
        for secret in ["PINSECRET", "REDDITSECRET", "GITHUBSECRET", "MISPLACED"] {
            assert!(!rendered.contains(secret), "leaked {secret}: {rendered}");
        }
        assert!(rendered.contains("/run/cookie"), "{rendered}");
    }
    assert_eq!(
        format!("{:?}", Redacted(cfg.pinboard[0].token.as_deref())),
        "Some(<redacted>)"
    );
    assert_eq!(
        format!("{:?}", Redacted(cfg.reddit[1].cookie.as_deref())),
        "None"
    );
    for (debug, want) in [
        (format!("{:?}", cfg.pinboard[0]), "token: Some(<redacted>)"),
        (format!("{:?}", cfg.reddit[0]), "cookie: Some(<redacted>)"),
        (format!("{:?}", cfg.reddit[1]), "cookie: None"),
        (format!("{:?}", cfg.github[0]), "token: Some(<redacted>)"),
    ] {
        assert!(debug.contains(want), "{debug}");
    }
}

#[test]
fn spanless_toml_error_still_drops_the_value() {
    let error = <toml::de::Error as serde::de::Error>::custom(
        "invalid type: string \"SECRET987\", expected usize",
    );
    assert_eq!(
        describe_toml_error(error, ""),
        "invalid type: string, expected usize"
    );
}

#[test]
fn toml_error_column_counts_characters() {
    assert_eq!(line_and_column("a = \"é\"\nb", 9), (2, 1));
    assert_eq!(line_and_column("ab", 1), (1, 2));
    assert_eq!(line_and_column("é", 1), (1, 1));
    assert_eq!(line_and_column("ab", 99), (1, 3));
}

#[test]
fn parses_per_source_defaults_and_account_overrides() {
    let cfg = Config::parse(
        r#"
            [[pinboard]]
            toread = true

            [defaults.reddit]
            toread = false
            limit = 7

            [[reddit]]
            name = "main"
            toread = true

            [[reddit]]
            name = "alt"
            "#,
    )
    .unwrap();

    assert_eq!(cfg.pinboard[0].toread, Some(true));
    assert_eq!(cfg.defaults.reddit.toread, Some(false));
    assert_eq!(
        cfg.defaults.reddit.limit,
        Some(SyncLimit::Max(NonZeroUsize::new(7).unwrap()))
    );
    assert_eq!(cfg.reddit[0].toread, Some(true));
    assert_eq!(cfg.reddit[1].toread, None);
    // An unknown key inside the per-source table is still rejected.
    Config::parse("[defaults.reddit]\nnonsense = 1").unwrap_err();
}

#[test]
fn parses_hooks_pinboard_and_multiple_reddit_accounts() {
    let cfg = Config::parse(
        r#"
            [hooks]
            on_auth_failure = "notify"

            [[pinboard]]
            token = "user:TOK"
            public = true

            [[reddit]]
            name = "main"
            username = "alice"
            cookie_file = "/run/secrets/cookie"
            reddit_domain = "www.reddit.com"
            tag_media_types = ["image"]
            tags = ["reddit", "account:main"]

            [[reddit]]
            name = "alt"
            username = "bob"
            "#,
    )
    .unwrap();

    assert_eq!(cfg.hooks.on_auth_failure.as_deref(), Some("notify"));
    assert_eq!(cfg.pinboard[0].token.as_deref(), Some("user:TOK"));
    assert_eq!(cfg.pinboard[0].public, Some(true));
    assert_eq!(cfg.reddit.len(), 2);

    let main = &cfg.reddit[0];
    assert_eq!(main.username.as_deref(), Some("alice"));
    let rc = RedditConfig::from(main);
    assert_eq!(rc.domain, "www.reddit.com");
    assert_eq!(rc.tags, vec!["reddit", "account:main"]);
    assert_eq!(rc.media_types, vec!["image"]);
    // Unset tag fields keep their defaults; an unset `tags` defaults to ["reddit"].
    assert_eq!(rc.subreddit_prefix, "subreddit:");
    assert_eq!(RedditConfig::from(&cfg.reddit[1]).tags, vec!["reddit"]);
}

#[test]
fn rejects_unknown_keys() {
    Config::parse("[[reddit]]\nnonsense = 1").unwrap_err();
}

#[test]
fn rejects_whitespace_in_tags() {
    Config::parse("[[reddit]]\ntags = [\"a b\"]").unwrap_err();
    Config::parse("[[github]]\ntag_lang_prefix = \"lang :\"").unwrap_err();
    Config::parse("[[hackernews]]\ntag_link = \"find hn\"").unwrap_err();
    Config::parse("[[reddit]]\ntags = [\"reddit\", \"a-b\"]").unwrap();
}

/// `cleanup` would not know its own bookmarks by a tag linkding holds only cut.
#[test]
fn rejects_a_tag_over_linkdings_limit_when_there_is_a_linkding() {
    const LINKDING: &str = "[[linkding]]\nurl = \"https://links.example.com\"\n";
    let long = "é".repeat(65);
    let longest = "é".repeat(64);
    for (source, key, at) in [
        ("github", "tags", "tags[0]"),
        ("github", "gist_tags", "gist_tags[0]"),
        ("github", "tag_lang_prefix", "tag_lang_prefix"),
        ("reddit", "tags", "tags[0]"),
        ("hackernews", "tag_link", "tag_link"),
    ] {
        let set = |tag: &str| {
            let value = if key.ends_with("tags") {
                format!("[\"{tag}\"]")
            } else {
                format!("\"{tag}\"")
            };
            format!("[[{source}]]\n{key} = {value}\n")
        };
        Config::parse(&set(&long)).unwrap();
        Config::parse(&format!("{LINKDING}{}", set(&longest))).unwrap();
        let error = Config::parse(&format!("{LINKDING}{}", set(&long))).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("config: `{source}[0].{at}` must not be over linkding's 64 characters")
        );
    }
}

#[test]
fn rejects_commas_in_tags_without_quoting_them() {
    assert_error_hides(
        "[[reddit]]\ntags = [\"reddit\", \"SECRET7,x\"]\n",
        "SECRET7",
        "`reddit[0].tags[1]` must not contain a comma",
    );
    assert_error_hides(
        "[[reddit]]\ntag_flair_prefix = \"SECRET8,\"\n",
        "SECRET8",
        "`reddit[0].tag_flair_prefix` must not contain a comma",
    );
    assert_error_hides(
        "[[github]]\ntags = [\"SECRET9,x\"]\n",
        "SECRET9",
        "`github[0].tags[0]` must not contain a comma",
    );
    assert_error_hides(
        "[[hackernews]]\ntag_link = \"find,SECRET10\"\n",
        "SECRET10",
        "`hackernews[0].tag_link` must not contain a comma",
    );
}

#[test]
fn rejects_duplicate_account_names() {
    let dup = r#"
            [[reddit]]
            name = "main"
            [[reddit]]
            name = "main"
        "#;
    Config::parse(dup).unwrap_err();
    let ok = r#"
            [[reddit]]
            name = "main"
            [[reddit]]
            name = "alt"
            [[reddit]]
        "#;
    Config::parse(ok).unwrap();
}

#[test]
fn rejects_a_zero_cap_with_stale_to_now_as_each_account_resolves_it() {
    let rejected = |text: &str| Config::parse(text).unwrap_err().to_string();

    // Both in one tier, and split across the account, per-source and global tiers.
    assert_eq!(
        rejected("[[pinboard]]\npost_date_max_age_days = 0\ncleanup_stale_to_now = true"),
        "config: reddit (implicit CLI account) resolves `post_date_max_age_days` to 0 \
         (from the `[[pinboard]]` entry) with `cleanup_stale_to_now` on (from the \
         `[[pinboard]]` entry), so cleanup would re-date its stale bookmarks on every run; \
         raise the cap or turn `cleanup_stale_to_now` off"
    );
    let error = rejected(
        "[[pinboard]]\ncleanup_stale_to_now = true\n\
         [defaults.github]\npost_date_max_age_days = 0\n[[github]]",
    );
    assert!(error.starts_with("config: github[0] resolves "), "{error}");
    let error = rejected(
        "[defaults.hackernews]\ncleanup_stale_to_now = true\n\
         [[hackernews]]\n[[hackernews]]\nusername = \"u\"\npost_date_max_age_days = 0",
    );
    assert!(
        error.starts_with(
            "config: hackernews[1] resolves `post_date_max_age_days` to 0 (from the account) \
             with `cleanup_stale_to_now` on (from `[defaults.hackernews]`)"
        ),
        "{error}"
    );

    // An account overriding either half resolves to a combination that settles.
    Config::parse(
        "[[pinboard]]\npost_date_max_age_days = 0\ncleanup_stale_to_now = true\n\
         [[reddit]]\npost_date_max_age_days = 1\n\
         [[github]]\ncleanup_stale_to_now = false\n\
         [[hackernews]]\npost_date_max_age_days = 7",
    )
    .unwrap();
    Config::parse("[[pinboard]]\npost_date_max_age_days = 0").unwrap();

    // A source with no accounts still has its implicit CLI account to check.
    let error = rejected(
        "[[pinboard]]\npost_date_max_age_days = 0\ncleanup_stale_to_now = true\n\
         [[reddit]]\npost_date_max_age_days = 1",
    );
    assert!(
        error.starts_with("config: github (implicit CLI account) resolves "),
        "{error}"
    );
}

#[test]
fn rejects_malformed_reddit_domain() {
    Config::parse("[[reddit]]\nreddit_domain = \"https://old.reddit.com\"").unwrap_err();
    Config::parse("[[reddit]]\nreddit_domain = \"old.reddit.com/\"").unwrap_err();
    Config::parse("[[reddit]]\nreddit_domain = \"\"").unwrap_err();
    Config::parse("[[reddit]]\nreddit_domain = \"www.reddit.com\"").unwrap();
}

#[test]
fn accepts_any_host_cleanup_can_set_and_reddit_keys_match() {
    for domain in [
        "Old.Reddit.com",
        "Reddit.Mirror.Example",
        "xn--bcher-kva.example",
        "127.0.0.1",
        "[::1]",
    ] {
        let config = Config::parse(&format!("[[reddit]]\nreddit_domain = \"{domain}\""))
            .unwrap_or_else(|e| panic!("{domain}: {e:#}"));
        let moved = crate::reddit::cleanup::normalize_url(
            &crate::test_support::url("https://www.reddit.com/r/rust/comments/abc/x/"),
            &config.reddit_domains()[0],
        )
        .unwrap_or_else(|| panic!("{domain}: cleanup could not set the host"));
        assert_eq!(
            RedditKeys::new([domain]).dedup_key(&moved),
            Some("/comments/abc".into()),
            "{domain}"
        );
    }
}

#[test]
fn shipped_example_config_parses() {
    let cfg = Config::parse(include_str!("../config.example.toml")).unwrap();
    assert_eq!(cfg.reddit.len(), 1);
    assert_eq!(cfg.github.len(), 1);
    assert_eq!(cfg.hackernews.len(), 1);
}

/// True if `key` appears as a TOML key in the template, active or commented out.
fn documents_key(example: &str, key: &str) -> bool {
    example.lines().any(|line| {
        let line = line.trim_start();
        let line = line.strip_prefix('#').map_or(line, str::trim_start);
        // The one field whose key is a Rust keyword.
        let key = if key == "overrides" { "override" } else { key };
        line.strip_prefix(key)
            .map(str::trim_start)
            .is_some_and(|rest| rest.starts_with('='))
    })
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one destructure per config struct, so a new field fails to compile here"
)]
fn example_config_documents_every_field() {
    // The macro destructures each struct with no `..`, so a new field fails to compile
    // until listed here, and `stringify!` then checks its key against config.example.toml.
    macro_rules! documented_fields {
        ($ty:path { $($field:ident),* $(,)? }) => {{
            let $ty { $($field: _),* } = <$ty>::default();
            [$(stringify!($field)),*]
        }};
    }

    let example = include_str!("../config.example.toml");
    let hooks = documented_fields!(Hooks { on_auth_failure });
    let pinboard = documented_fields!(PinboardAccount {
        name,
        token,
        token_env,
        token_file,
        public,
        toread,
        rate_limit_secs,
        limit,
        use_post_date,
        post_date_max_age_days,
        cleanup_stale_to_now,
        merge_duplicates,
        overrides,
    });
    let linkding = documented_fields!(LinkdingAccount {
        name,
        url,
        token,
        token_env,
        token_file,
        note_field,
        quote_style,
        page_copies,
        public,
        toread,
        limit,
        use_post_date,
        post_date_max_age_days,
        cleanup_stale_to_now,
        merge_duplicates,
        overrides,
        import,
    });
    let import = documented_fields!(crate::import::mapping::ImportSettings {
        note_field,
        public,
        toread,
        toread_tag,
        drop_tags,
        rename_tags,
        add_tags,
        date,
    });
    // `Config` itself isn't destructured, so a new top-level table must be added by hand.
    let backup = documented_fields!(BackupConfig { directory });
    let source_defaults = documented_fields!(SourceDefaults {
        toread,
        public,
        limit,
        on_auth_failure,
        use_post_date,
        post_date_max_age_days,
        cleanup_stale_to_now,
    });
    let reddit = documented_fields!(RedditAccount {
        name,
        username,
        username_env,
        username_file,
        cookie,
        cookie_env,
        cookie_file,
        on_auth_failure,
        limit,
        toread,
        public,
        use_post_date,
        post_date_max_age_days,
        cleanup_stale_to_now,
        reddit_domain,
        tag_subreddit_prefix,
        tag_comment,
        tag_nsfw,
        tag_author_prefix,
        tag_flair_prefix,
        tag_media_prefix,
        tag_media_types,
        tags,
    });
    let github = documented_fields!(GitHubAccount {
        name,
        token,
        token_env,
        token_file,
        on_auth_failure,
        limit,
        toread,
        public,
        use_post_date,
        post_date_max_age_days,
        cleanup_stale_to_now,
        tag_lang_prefix,
        tag_author_prefix,
        tags,
        gists,
        gist_tags,
        gist_tag_lang_prefix,
        gist_tag_author_prefix,
        gist_post_date,
    });
    let github_defaults = documented_fields!(GitHubDefaultsTable {
        toread,
        public,
        limit,
        on_auth_failure,
        use_post_date,
        post_date_max_age_days,
        cleanup_stale_to_now,
        gist_post_date,
    });
    let hackernews = documented_fields!(HackerNewsAccount {
        name,
        username,
        username_env,
        username_file,
        limit,
        toread,
        public,
        use_post_date,
        post_date_max_age_days,
        cleanup_stale_to_now,
        tag_comment,
        tag_author_prefix,
        tag_special_prefix,
        tag_link,
        tags,
    });

    for &key in hooks
        .iter()
        .chain(&pinboard)
        .chain(&linkding)
        .chain(&import)
        .chain(&backup)
        .chain(&source_defaults)
        .chain(&github_defaults)
        .chain(&reddit)
        .chain(&github)
        .chain(&hackernews)
    {
        assert!(
            documents_key(example, key),
            "config.example.toml does not document the `{key}` config field"
        );
    }
}

#[test]
fn select_account_by_name_or_first_or_error() {
    let accounts = vec![
        RedditAccount {
            name: Some("a".into()),
            ..Default::default()
        },
        RedditAccount {
            name: Some("b".into()),
            ..Default::default()
        },
    ];
    assert_eq!(
        select_account(&accounts, None)
            .unwrap()
            .unwrap()
            .name
            .as_deref(),
        Some("a")
    );
    assert_eq!(
        select_account(&accounts, Some("b"))
            .unwrap()
            .unwrap()
            .name
            .as_deref(),
        Some("b")
    );
    select_account(&accounts, Some("missing")).unwrap_err();
    // No accounts and no name: the caller uses flags and env.
    let empty: Vec<RedditAccount> = vec![];
    let selected = select_account(&empty, None).unwrap();
    assert!(selected.is_none(), "{selected:?}");
}

#[test]
fn account_name_falls_back_to_username() {
    // Reddit/HN: an unnamed account is selectable by its username; an explicit
    // name still wins.
    let by_username = RedditAccount {
        username: Some("alice".into()),
        ..Default::default()
    };
    assert_eq!(by_username.account_name(), Some("alice"));
    let named = RedditAccount {
        name: Some("main".into()),
        username: Some("alice".into()),
        ..Default::default()
    };
    assert_eq!(named.account_name(), Some("main"));
    // GitHub has no username, so only an explicit name selects it.
    assert_eq!(
        GitHubAccount {
            token: Some("ghp_x".into()),
            ..Default::default()
        }
        .account_name(),
        None
    );
}

/// The six shared settings an [`Account`] reports, in declaration order.
type Settings = (
    Option<SyncLimit>,
    Option<bool>,
    Option<bool>,
    Option<bool>,
    Option<u64>,
    Option<bool>,
);

fn settings_of<A: Account>(account: &A) -> Settings {
    let settings = account.settings();
    (
        settings.limit,
        settings.toread,
        settings.public,
        settings.use_post_date,
        settings.post_date_max_age_days,
        settings.cleanup_stale_to_now,
    )
}

#[test]
fn every_account_type_reports_its_own_shared_settings() {
    // Across accounts `a` and `b`, each bool setting takes a different pair of values, so
    // a getter that reads another setting's field fails.
    let a = "limit = 7\ntoread = true\npublic = true\nuse_post_date = false\n\
             post_date_max_age_days = 9\ncleanup_stale_to_now = false\n";
    let b = "limit = \"all\"\ntoread = true\npublic = false\nuse_post_date = true\n\
             post_date_max_age_days = 10\ncleanup_stale_to_now = false\n";
    let text: String = ["reddit", "github", "hackernews"]
        .iter()
        .map(|source| {
            format!(
                "[[{source}]]\nname = \"a\"\n{a}[[{source}]]\nname = \"b\"\n{b}\
                 [[{source}]]\nname = \"unset\"\n"
            )
        })
        .collect();
    let cfg = Config::parse(&text).unwrap();
    let want: [Settings; 3] = [
        (
            Some(SyncLimit::Max(NonZeroUsize::new(7).unwrap())),
            Some(true),
            Some(true),
            Some(false),
            Some(9),
            Some(false),
        ),
        (
            Some(SyncLimit::All),
            Some(true),
            Some(false),
            Some(true),
            Some(10),
            Some(false),
        ),
        (None, None, None, None, None, None),
    ];

    let reddit: Vec<Settings> = cfg.reddit.iter().map(settings_of).collect();
    let github: Vec<Settings> = cfg.github.iter().map(settings_of).collect();
    let hackernews: Vec<Settings> = cfg.hackernews.iter().map(settings_of).collect();
    assert_eq!(reddit, want, "reddit");
    assert_eq!(github, want, "github");
    assert_eq!(hackernews, want, "hackernews");
}

#[test]
fn a_config_tag_refusal_says_it_came_from_the_config() {
    let error = Config::parse("[[github]]\ntag_lang_prefix = \"a b\"").unwrap_err();
    assert_eq!(
        error.to_string(),
        "config: `github[0].tag_lang_prefix` must not contain whitespace"
    );
}

fn github_config(text: &str) -> GitHubConfig {
    let config = Config::parse(text).unwrap();
    GitHubConfig::resolve(config.github.first(), &config.defaults.github)
}

#[test]
fn gists_are_on_by_default_and_inherit_the_stars_tags() {
    let gists = github_config("[[github]]\n").gists;
    assert_eq!(gists, GitHubConfig::default().gists);
    assert!(gists.enabled);
    assert_eq!(gists.tags, ["github-star", "github-gist"]);
    assert_eq!(gists.lang_prefix, "lang:");
    assert_eq!(gists.author_prefix, "author:github:");
    assert_eq!(gists.post_date, GistPostDate::Now);

    let gists = github_config(
        "[[github]]\ntags = [\"star\", \"x\"]\ntag_lang_prefix = \"l:\"\n\
         tag_author_prefix = \"\"\n",
    )
    .gists;
    assert_eq!(gists.tags, ["star", "x", "github-gist"]);
    assert_eq!(gists.lang_prefix, "l:");
    assert_eq!(
        gists.author_prefix, "",
        "an owner tag turned off for stars is off here too"
    );
}

#[test]
fn every_gist_key_overrides_its_inherited_value() {
    let gists = github_config(
        "[[github]]\ngists = false\ngist_tags = [\"gist\"]\n\
         gist_tag_lang_prefix = \"gl:\"\ngist_tag_author_prefix = \"by:\"\n\
         gist_post_date = \"updated\"\n",
    )
    .gists;
    assert_eq!(
        gists,
        GistConfig {
            enabled: false,
            tags: vec!["gist".into()],
            lang_prefix: "gl:".into(),
            author_prefix: "by:".into(),
            post_date: GistPostDate::Updated,
        }
    );
}

#[test]
fn gist_post_date_resolves_account_then_defaults_then_now() {
    let post_date = |text: &str| github_config(text).gists.post_date;
    assert_eq!(
        post_date("[defaults.github]\ngist_post_date = \"created\"\n[[github]]\n"),
        GistPostDate::Created
    );
    assert_eq!(
        post_date(
            "[defaults.github]\ngist_post_date = \"created\"\n\
             [[github]]\ngist_post_date = \"updated\"\n"
        ),
        GistPostDate::Updated
    );
    assert_eq!(
        post_date("[defaults.github]\ngist_post_date = \"created\"\n"),
        GistPostDate::Created,
        "the implicit CLI account reads [defaults.github] too"
    );
    assert_eq!(post_date(""), GistPostDate::Now);
}

#[test]
fn defaults_github_keeps_the_shared_keys_and_rejects_unknown_ones() {
    let config = Config::parse("[defaults.github]\nuse_post_date = true\nlimit = 5\n").unwrap();
    assert_eq!(config.defaults.github.common.use_post_date, Some(true));
    assert!(config.defaults.github.common.limit.is_some());

    let unknown = Config::parse("[defaults.github]\nnot_a_key = 1\n").unwrap_err();
    assert!(format!("{unknown:#}").contains("not_a_key"), "{unknown:#}");
    let elsewhere = Config::parse("[defaults.reddit]\ngist_post_date = \"now\"\n").unwrap_err();
    assert!(
        format!("{elsewhere:#}").contains("gist_post_date"),
        "{elsewhere:#}"
    );
}

#[test]
fn a_bad_gist_setting_names_the_field_not_the_value() {
    assert_error_hides(
        "[[github]]\ngist_post_date = \"ghp_SECRET7\"\n",
        "SECRET7",
        "`gist_post_date` must be `now`, `created` or `updated`",
    );
    assert_error_hides(
        "[[github]]\ngist_post_date = 5\n",
        "`5`",
        "expected `gist_post_date` as `now`, `created` or `updated`",
    );
    assert_error_hides(
        "[defaults.github]\ngist_post_date = \"ghp_SECRET8\"\n",
        "SECRET8",
        "`gist_post_date` must be `now`, `created` or `updated`",
    );
    assert_error_hides(
        "[[github]]\ngist_tags = [\"ok\", \"ghp SECRET9\"]\n",
        "SECRET9",
        "`github[0].gist_tags[1]` must not contain whitespace",
    );
    assert_error_hides(
        "[[github]]\ngist_tag_lang_prefix = \"a,SECRET10\"\n",
        "SECRET10",
        "`github[0].gist_tag_lang_prefix` must not contain a comma",
    );
    assert_error_hides(
        "[[github]]\ngist_tag_author_prefix = \"a SECRET11\"\n",
        "SECRET11",
        "`github[0].gist_tag_author_prefix` must not contain whitespace",
    );
}

#[test]
fn the_old_single_pinboard_table_is_refused_with_how_to_rewrite_it() {
    for text in [
        "[pinboard]\ntoken = \"user:SECRET\"\n",
        "pinboard = { token = \"user:SECRET\" }\n",
        "[pinboard]\n",
    ] {
        assert_error_hides(text, "SECRET", "write `[[pinboard]]`");
    }
}

#[test]
fn a_pinboard_that_is_no_list_says_what_it_should_be() {
    assert_error_hides(
        "pinboard = \"SECRET\"\n",
        "SECRET",
        "expected an array of `[[pinboard]]` entries",
    );
}

#[test]
fn override_takes_general_settings_and_a_table_per_source() {
    let one_line = "[[pinboard]]\noverride = { public = false, github = { public = true } }\n";
    let several_lines = "[[pinboard]]\noverride = {\n  public = false,\n  \
                         github = { public = true },\n}\n";
    let as_tables = "[[pinboard]]\n[pinboard.override]\npublic = false\n\
                     [pinboard.override.github]\npublic = true\n";
    for text in [one_line, several_lines, as_tables] {
        let config = Config::parse(text).unwrap();
        assert_eq!(
            config.pinboard[0].overrides,
            DestinationOverride {
                public: Some(false),
                github: WriteSettings {
                    public: Some(true),
                    ..WriteSettings::default()
                },
                ..DestinationOverride::default()
            },
            "{text}"
        );
    }
}

/// A typo or a setting that can't be overridden would otherwise silently do nothing.
#[test]
fn an_unknown_override_is_refused() {
    for (overrides, field) in [
        ("{ publicly = true }", "publicly"),
        ("{ gihtub = { public = true } }", "gihtub"),
        (
            "{ github = { on_auth_failure = \"x\" } }",
            "on_auth_failure",
        ),
        ("{ rate_limit_secs = 1 }", "rate_limit_secs"),
    ] {
        let error = Config::parse(&format!("[[pinboard]]\noverride = {overrides}\n"))
            .expect_err("unknown override")
            .to_string();
        assert!(
            error.contains(&format!("unknown field `{field}`")),
            "{error}"
        );
    }
    Config::parse("[defaults.pinboard]\noverride = { public = true }\n").unwrap_err();
}

#[test]
fn a_blank_destination_name_is_refused() {
    let error = Config::parse("[[pinboard]]\n[[pinboard]]\nname = \" \"\n").unwrap_err();
    assert_eq!(
        error.to_string(),
        "config: pinboard[1].name must not be empty"
    );
}

#[test]
fn two_destinations_with_one_name_or_backup_file_are_refused() {
    for (first, second) in [
        ("", ""),
        ("", "name = \"pinboard\""),
        ("name = \"a.b\"", "name = \"a/b\""),
    ] {
        let error = Config::parse(&format!("[[pinboard]]\n{first}\n[[pinboard]]\n{second}\n"))
            .expect_err("clashing names")
            .to_string();
        assert!(
            error.starts_with("config: pinboard[0] and pinboard[1] have the same name"),
            "{error}"
        );
    }
    Config::parse("[[pinboard]]\n[[pinboard]]\nname = \"second\"\n").unwrap();
}

#[test]
fn a_linkding_entry_shares_the_destinations_names() {
    const URL: &str = "url = \"https://links.example.com\"";
    for (first, second, clash) in [
        (
            "[[linkding]]",
            format!("[[linkding]]\n{URL}"),
            "linkding[0] and linkding[1]",
        ),
        (
            "[[pinboard]]\nname = \"main\"\n[[linkding]]\nname = \"main\"",
            String::new(),
            "pinboard[0] and linkding[0]",
        ),
        (
            "[[pinboard]]\n[[linkding]]\nname = \"pinboard\"",
            String::new(),
            "pinboard[0] and linkding[0]",
        ),
    ] {
        let error = Config::parse(&format!("{first}\n{URL}\n{second}\n"))
            .expect_err("clashing names")
            .to_string();
        assert!(
            error.starts_with(&format!("config: {clash} have the same name")),
            "{error}"
        );
    }
    let config = Config::parse(&format!(
        "[[pinboard]]\n[[linkding]]\n{URL}\n[[linkding]]\nname = \"Work\"\n{URL}\n"
    ))
    .unwrap();
    let named: Vec<_> = config
        .linkding
        .iter()
        .map(|entry| (entry.label(), entry.backup_stem()))
        .collect();
    assert_eq!(
        named,
        [
            ("linkding".to_owned(), "linkding".to_owned()),
            ("linkding[Work]".to_owned(), "linkding-work".to_owned())
        ]
    );
}

/// With only linkding configured there is no implicit Pinboard entry to clash with.
#[test]
fn a_lone_linkding_entry_can_be_named_pinboard() {
    Config::parse("[[linkding]]\nname = \"pinboard\"\nurl = \"https://links.example.com\"\n")
        .unwrap();
}

/// One entry's archived bookmarks have a file of their own, which another could be named for.
#[test]
fn a_linkding_name_that_takes_the_archived_file_of_another_is_refused() {
    for (first, second) in [
        ("", "name = \"archived\""),
        ("name = \"a-archived\"", "name = \"a\""),
    ] {
        let entry = |name: &str| format!("[[linkding]]\nurl = \"https://example.com\"\n{name}\n");
        let error = Config::parse(&[entry(first), entry(second)].concat())
            .expect_err("one file for two entries")
            .to_string();
        assert!(
            error.contains("'s archived bookmarks and linkding["),
            "{error}"
        );
    }
}

/// A GitHub account's gists have a file of their own too, whether or not it syncs them.
#[test]
fn a_github_name_that_takes_the_gists_file_of_another_is_refused() {
    let parse = |accounts: [&str; 2]| {
        let [first, second] = accounts.map(|account| format!("[[github]]\n{account}\n"));
        Config::parse(&format!("{first}{second}"))
    };
    for (accounts, clash) in [
        (
            ["name = \"SECRET\"", "name = \"SECRET-gists\""],
            "github[0]'s starred gists and github[1] would",
        ),
        (
            ["name = \"SECRET-gists\"", "name = \"SECRET\""],
            "github[1]'s starred gists and github[0] would",
        ),
        (
            ["name = \"Secret.a\"", "name = \"secret/a Gists!\""],
            "github[0]'s starred gists and github[1] would",
        ),
        (
            ["", "name = \"default-gists\""],
            "github[0]'s starred gists and github[1] would",
        ),
        (
            ["name = \"a\"\ngists = false", "name = \"a-gists\""],
            "github[0]'s starred gists and github[1] would",
        ),
    ] {
        let error = parse(accounts).expect_err("one file for two").to_string();
        assert!(error.starts_with(&format!("config: {clash}")), "{error}");
        assert!(!error.to_lowercase().contains("secret"), "{error}");
    }
    for accounts in [
        ["name = \"a\"", "name = \"b-gists\""],
        ["name = \"a\"", "name = \"agists\""],
        ["name = \"gists\"", ""],
    ] {
        parse(accounts).unwrap_or_else(|e| panic!("{accounts:?}: {e:#}"));
    }
}

#[test]
fn a_linkding_entry_needs_a_url_and_at_most_one_token() {
    assert_error_hides(
        "[[linkding]]\ntoken = \"SECRET\"\n",
        "SECRET",
        "missing field `url`",
    );
    assert_error_hides(
        "[[linkding]]\nurl = \"https://me:SECRET@example.com\"\n",
        "SECRET",
        "`linkding[0].url` must not hold a user name or password",
    );
    assert_error_hides(
        "[[linkding]]\nurl = \"https://example.com\"\ntoken = \"SECRET\"\ntoken_env = \"T\"\n",
        "SECRET",
        "linkding[0]",
    );
}

#[test]
fn an_import_mapping_is_checked_with_the_config() {
    let parse = |import: &str, defaults: &str| {
        Config::parse(&format!(
            "[[linkding]]\nurl = \"https://links.example.com\"\nimport = {{ {import} }}\n\
             [defaults.linkding]\nimport = {{ {defaults} }}\n"
        ))
    };
    parse(
        "note_field = \"both\", date = \"now\"",
        "public = \"never\"",
    )
    .unwrap();
    for (import, defaults, wanted) in [
        ("url = \"x\"", "", "unknown field `url`"),
        (
            "public = \"yes\"",
            "",
            "unknown variant, expected one of `keep`, `never`, `always`; in \
             `linkding.import.public`",
        ),
        (
            "drop_tags = [\"a\"]",
            "add_tags = [\"A\"]",
            "config: `linkding[0].import`: `add_tags` gives bookmarks the tag `A`, which \
             `drop_tags` removes",
        ),
    ] {
        let error = parse(import, defaults).unwrap_err().to_string();
        assert!(error.contains(wanted), "{error}");
    }
    let error = "config: `defaults.linkding.import`: `add_tags[0]` must not contain a comma";
    for entries in ["", "[[linkding]]\nurl = \"https://links.example.com\"\n"] {
        let defaults = "[defaults.linkding]\nimport = { add_tags = [\"a,b\"] }\n";
        let parsed = Config::parse(&format!("{entries}{defaults}"));
        assert_eq!(parsed.unwrap_err().to_string(), error);
    }
}

#[test]
fn a_linkding_entry_debug_prints_no_secret() {
    let entry = LinkdingAccount {
        url: "https://me:SECRET@example.com".into(),
        token: Some("SECRET".into()),
        token_env: Some("SECRET".into()),
        ..Default::default()
    };
    let printed = format!("{entry:?}");
    assert!(!printed.contains("SECRET"), "{printed}");
    assert!(
        printed.starts_with("LinkdingAccount { name: None, url: Some(<redacted>), token: Some("),
        "{printed}"
    );
}

#[test]
fn a_zero_cap_with_stale_to_now_is_refused_on_linkding() {
    let linkding = "[[linkding]]\nurl = \"https://links.example.com\"\n\
                    post_date_max_age_days = 0\ncleanup_stale_to_now = true\n";
    for pinboard in ["", "[[pinboard]]\n"] {
        let error = Config::parse(&format!("{pinboard}{linkding}")).unwrap_err();
        let error = error.to_string();
        assert!(error.contains("the `[[linkding]]` entry"), "{error}");
    }
}

#[test]
fn a_zero_cap_with_stale_to_now_is_refused_for_the_destination_that_resolves_it() {
    let error = Config::parse(
        "[[pinboard]]\n[[pinboard]]\nname = \"b\"\ncleanup_stale_to_now = true\n\
         override = { github = { post_date_max_age_days = 0 } }\n",
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.starts_with(
            "config: github (implicit CLI account) on pinboard[1] resolves \
             `post_date_max_age_days` to 0 (from `override.github` of the `[[pinboard]]` entry) \
             with `cleanup_stale_to_now` on (from the `[[pinboard]]` entry)"
        ),
        "{error}"
    );
}

/// Merging is a destination's alone to set: the bookmarks merged can be from several sources.
#[test]
fn merge_duplicates_is_refused_anywhere_but_on_a_destination() {
    let on = "merge_duplicates = true";
    for destination in [
        format!("[[pinboard]]\n{on}"),
        format!("[[linkding]]\nurl = \"https://l.example\"\n{on}"),
        format!("[defaults.pinboard]\n{on}"),
        format!("[defaults.linkding]\n{on}"),
    ] {
        Config::parse(&destination).unwrap_or_else(|e| panic!("{destination}: {e:#}"));
    }
    for elsewhere in [
        on.to_owned(),
        format!("[[reddit]]\n{on}"),
        format!("[[github]]\n{on}"),
        format!("[[hackernews]]\n{on}"),
        format!("[defaults.reddit]\n{on}"),
        format!("[defaults.github]\n{on}"),
        format!("[defaults.hackernews]\n{on}"),
        format!("[[pinboard]]\noverride = {{ {on} }}"),
        format!("[[pinboard]]\noverride = {{ github = {{ {on} }} }}"),
        format!("[[linkding]]\nurl = \"https://l.example\"\noverride = {{ {on} }}"),
    ] {
        let error = Config::parse(&elsewhere).err();
        let error = error.unwrap_or_else(|| panic!("{elsewhere} parsed"));
        let error = format!("{error:#}");
        assert!(
            error.contains("unknown field `merge_duplicates`"),
            "{error}"
        );
    }
}
