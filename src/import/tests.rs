use super::*;
use crate::config::{LinkdingAccount, NoteField, NoteTarget};
use crate::linkding::LinkdingClient;
use crate::test_support::{parse_cli, stored_at, tag_list};
use crate::timefmt::from_unix;

fn linkding() -> LinkdingClient {
    LinkdingClient::reusing_connections(&LinkdingAccount {
        url: "http://127.0.0.1:9".into(),
        token: Some("SECRET".into()),
        ..LinkdingAccount::default()
    })
}

/// What linkding holds, as if it had `held`, in its `notes` field.
fn holding(held: &[Bookmark]) -> HeldByUrl {
    HeldByUrl::from_stored(held.iter().map(|bookmark| {
        LinkdingBookmark {
            url: bookmark.url.to_string(),
            title: bookmark.title.clone(),
            description: String::new(),
            notes: bookmark.note.clone(),
            is_archived: false,
            unread: bookmark.read_later,
            shared: bookmark.public,
            tag_names: bookmark.tags.to_vec(),
            date_added: bookmark
                .timestamp
                .and_then(crate::timefmt::to_rfc3339)
                .unwrap_or_default(),
        }
    }))
}

fn plan_with(settings: &str, bookmarks: Vec<Bookmark>, held: &HeldByUrl) -> Plan {
    let settings = toml::from_str(settings).unwrap();
    let mapping = Mapping::new(&[&settings], NoteField::Notes).unwrap();
    let client = linkding().for_import(mapping.note);
    Plan::new(&client, &mapping, bookmarks, held)
}

fn plan_for(bookmarks: Vec<Bookmark>, held: &[Bookmark]) -> Plan {
    plan_with("", bookmarks, &holding(held))
}

fn new_urls(plan: &Plan) -> Vec<&str> {
    let drafts = plan.new.iter();
    drafts.map(|draft| draft.bookmark.url.as_str()).collect()
}

#[test]
fn the_oldest_is_written_first() {
    let dated = |url: &str, seconds: i64| Bookmark {
        timestamp: from_unix(seconds),
        ..stored_at(url)
    };
    let bookmarks = vec![
        dated("https://c.test/", 3),
        dated("https://a.test/", 1),
        dated("https://b.test/", 2),
    ];
    let plan = plan_for(bookmarks, &[]);
    assert_eq!(
        new_urls(&plan),
        ["https://a.test/", "https://b.test/", "https://c.test/"]
    );
}

#[test]
fn a_url_linkding_holds_in_another_spelling_is_already_there() {
    let plan = plan_for(
        vec![stored_at("https://a.test/x/?b=2&a=1")],
        &[stored_at("https://A.test/x?a=1&b=2")],
    );
    assert_eq!((plan.new.len(), plan.already_there), (0, 1));
    assert!(plan.differing.is_empty(), "{plan:?}");
}

#[test]
fn of_two_bookmarks_linkding_reads_as_one_the_first_goes_and_the_other_is_named() {
    let plan = plan_for(
        vec![
            stored_at("https://a.test/x"),
            stored_at("https://a.test/x/"),
        ],
        &[],
    );
    assert_eq!(new_urls(&plan), ["https://a.test/x"]);
    let double = &plan.doubles[0];
    assert_eq!(double.0.as_str(), "https://a.test/x/");
    assert_eq!(double.1.as_str(), "https://a.test/x");

    // And again once the first is there, which the other would only seem to differ from.
    let there = stored_at("https://a.test/x");
    let plan = plan_for(
        vec![there.clone(), stored_at("https://a.test/x/")],
        std::slice::from_ref(&there),
    );
    assert_eq!((plan.already_there, plan.doubles.len()), (1, 1));
}

#[test]
fn a_bookmark_over_a_limit_is_refused_before_any_write() {
    let long = "t".repeat(65);
    let bookmark = Bookmark {
        tags: tag_list(&["fine", &long]),
        ..stored_at("https://a.test/")
    };
    let plan = plan_for(vec![bookmark], &[]);
    assert_eq!(new_urls(&plan), Vec::<&str>::new());
    assert!(plan.refused[0].1.contains("over linkding's 64 characters"));
}

#[test]
fn a_public_bookmark_with_a_private_tag_keeps_the_tag_and_is_not_shared() {
    let public = |url: &str, tags: &[&str]| Bookmark {
        public: true,
        tags: tag_list(tags),
        ..stored_at(url)
    };
    let private = public("https://a.test/", &["seen", ".private"]);
    let bookmarks = vec![private.clone(), public("https://b.test/", &["a.b"])];
    let plan = plan_for(bookmarks, &[]);
    let written: Vec<_> = plan.new.iter().map(|draft| &draft.bookmark).collect();
    assert_eq!(
        [written[0].public, written[1].public],
        [false, true],
        "{plan:?}"
    );
    assert_eq!(written[0].tags, private.tags);
    assert_eq!(plan.held_back, HashSet::from([private.url.clone()]));

    for (shared_there, wanted) in [(false, vec![]), (true, vec!["public"])] {
        let there = Bookmark {
            public: shared_there,
            ..private.clone()
        };
        let plan = plan_for(vec![private.clone()], &[there]);
        let fields = plan.differing.into_iter().flat_map(|(_, fields)| fields);
        assert_eq!(fields.collect::<Vec<_>>(), wanted);
        assert!(plan.held_back.is_empty());
    }
}

#[test]
fn a_difference_is_what_linkding_has_other_than_an_import_would_write() {
    let wanted = Bookmark {
        title: "Title".into(),
        note: "<blockquote>q</blockquote>".into(),
        tags: tag_list(&["Rust"]),
        ..stored_at("https://a.test/")
    };
    let there = Bookmark {
        note: "> q".into(),
        tags: tag_list(&["rust", "added"]),
        ..wanted.clone()
    };
    let differing = |there: Bookmark| {
        let plan = plan_for(vec![wanted.clone()], &[there]);
        plan.differing
            .into_iter()
            .flat_map(|(_, fields)| fields)
            .collect::<Vec<_>>()
    };
    assert_eq!(differing(there.clone()), Vec::<&str>::new());
    assert_eq!(
        differing(Bookmark {
            title: "Mine".into(),
            note: "mine".into(),
            tags: tag_list(&["other"]),
            timestamp: from_unix(1),
            public: !there.public,
            read_later: !there.read_later,
            ..there
        }),
        if wanted.timestamp.is_some() {
            vec!["title", "note", "tags", "date", "public", "unread"]
        } else {
            vec!["title", "note", "tags", "public", "unread"]
        }
    );
}

/// `cleanup` knows a note as the tool's by its being what `sync` writes.
#[test]
fn a_sources_note_is_written_as_sync_writes_it_and_a_users_quotes_are_not_garbled() {
    let written = |note: &str, client: &LinkdingClient| {
        let bookmark = Bookmark {
            note: note.into(),
            ..stored_at("https://a.test/")
        };
        client.fit_new(bookmark).note
    };
    let sync = linkding();
    let import = linkding().for_import(NoteTarget::Notes);
    for (note, wanted) in [
        ("<blockquote>a\n\nb</blockquote>", "> a\n>\n> b"),
        (
            "<blockquote>a</blockquote>\n\nProject homepage: https://h.test",
            "> a\n\nProject homepage: https://h.test",
        ),
        ("HN: x\n\n<blockquote>a</blockquote>", "HN: x\n\n> a"),
    ] {
        assert_eq!(written(note, &import), wanted);
        assert_eq!(written(note, &sync), wanted);
    }
    for users in [
        "<blockquote>a</blockquote>mine",
        "<blockquote>a</blockquote>\n\n<blockquote>b</blockquote>",
        "**mine** <b>too</b>",
    ] {
        assert_eq!(written(users, &import), users);
    }
}

#[tokio::test]
async fn only_pinboard_into_linkding_is_taken() {
    let config = Config::parse(
        "[[pinboard]]\ntoken = \"u:t\"\n[[linkding]]\nurl = \"http://127.0.0.1:9\"\n",
    )
    .unwrap();
    for (from, to, wanted) in [
        ("linkding", "pinboard", "Pinboard into linkding only"),
        ("pinboard", "pinboard", "Pinboard into linkding only"),
        ("pinboard", "nowhere", "no destination named 'nowhere'"),
    ] {
        let cli = parse_cli(["saved-bookmark-sync", "import", "--from", from, "--to", to]).unwrap();
        let crate::cli::Command::Import(cmd) = cli.command else {
            panic!("not an import");
        };
        let error = run_import(cmd, &config).await.unwrap_err().to_string();
        assert!(error.contains(wanted), "{error}");
    }
}

/// The log of `run_import` with `options`. With no tokens there is nothing it could have read
/// before the error.
async fn log_of_run(config: &str, options: &[&str]) -> Vec<String> {
    let command = ["saved-bookmark-sync", "import"];
    let ends = ["--from", "pinboard", "--to", "linkding"];
    let cli = parse_cli(command.iter().chain(&ends).chain(options).copied()).unwrap();
    let crate::cli::Command::Import(cmd) = cli.command else {
        panic!("not an import");
    };
    let config = Config::parse(config).unwrap();
    let run = Box::pin(run_import(cmd, &config));
    let (result, logs) = crate::test_support::capturing_logs(run).await;
    result.unwrap_err();
    logs
}

/// A flag beats the entry, and the entry the defaults, which could else share a private
/// bookmark.
#[tokio::test]
async fn a_run_prints_its_mapping_before_it_reads_anything() {
    let config = "[defaults.linkding]\nnote_field = \"description\"\nquote_style = \"html\"\n\
                  import = { public = \"always\", toread = \"never\", date = \"now\" }\n\
                  [[pinboard]]\n[[linkding]]\nurl = \"http://127.0.0.1:9\"\n\
                  import = { public = \"never\", toread = \"keep\", add_tags = [\"entry\"] }\n";
    let logs = log_of_run(config, &["--add-tag", "flag", "--toread", "never"]).await;
    let wanted = [
        "importing from pinboard, each field so:",
        "  href -> url: as it is",
        "  description -> title: as it is",
        "  extended -> description: quotes as HTML",
        "  tags -> tag_names: with `flag` added",
        "  time -> date_added: the time of the import instead",
        "  shared -> shared: never",
        "  toread -> unread: never",
    ];
    let wanted = wanted.map(|line| format!("INFO linkding: {line}"));
    assert_eq!(logs[..8], wanted);
    assert!(
        !logs.iter().any(|line| line.starts_with("WARN")),
        "{logs:?}"
    );

    let logs = log_of_run(config, &["--note-field", "notes"]).await;
    let warning = "WARN linkding: the entry's own `note_field` is `description`: `cleanup` will";
    assert!(logs[8].starts_with(warning), "{logs:?}");
}

/// Of a `cleanup` on linkding that dates as the one on Pinboard doesn't, not the reverse.
#[tokio::test]
async fn a_run_warns_by_the_side_it_writes_to() {
    let dating = "use_post_date = true\n";
    for (pinboard, linkding, is_warned) in [("", dating, true), (dating, "", false)] {
        let config = format!(
            "[[pinboard]]\n{pinboard}[[linkding]]\nurl = \"http://127.0.0.1:9\"\n{linkding}\
             [[reddit]]\nusername = \"u\"\n"
        );
        let logs = log_of_run(&config, &[]).await;
        let warning = "WARN linkding: `cleanup` may change the dates of what reddit[u] saved";
        let warned = logs.iter().any(|line| line.starts_with(warning));
        assert_eq!(warned, is_warned, "{logs:?}");
    }
}

#[test]
fn a_bookmark_over_a_limit_fails_each_run_though_its_twin_is_there() {
    let long = Bookmark {
        tags: tag_list(&[&"t".repeat(65)]),
        ..stored_at("https://a.test/x")
    };
    let twin = stored_at("https://a.test/x/");
    let plan = plan_for(vec![long.clone(), twin.clone()], &[]);
    assert_eq!((new_urls(&plan).len(), plan.refused.len()), (1, 1));
    let is_there = "linkding already has it, and it is left as it is";
    assert!(!plan.refused[0].1.contains(is_there), "{plan:?}");
    let plan = plan_for(vec![long, twin.clone()], &[twin]);
    assert_eq!((plan.already_there, plan.refused.len()), (1, 1));
    assert!(plan.refused[0].1.contains(is_there), "{plan:?}");
}

/// linkding can hold two bookmarks it would itself take for one. An import goes by the one
/// spelled as Pinboard has it, else by the one linkding would overwrite.
#[test]
fn of_several_there_the_right_one_is_compared_in_the_field_written_to() {
    let on_pinboard = |url: &str| Bookmark {
        note: "note".into(),
        ..stored_at(url)
    };
    let empty = stored_at("https://a.test/x/");
    let held = [
        empty.clone(),
        on_pinboard("https://a.test/x"),
        stored_at("https://A.test/x"),
    ];
    for (url, wanted) in [
        ("https://a.test/x", 0),
        ("https://a.test/x/", 1),
        ("https://a.test/x?", 1),
    ] {
        let plan = plan_for(vec![on_pinboard(url)], &held);
        assert_eq!(plan.differing.len(), wanted, "{url}");
    }
    let held = holding(&[on_pinboard("https://a.test/x")]);
    for (settings, wanted) in [
        ("", 0),
        ("note_field = \"description\"", 1),
        ("note_field = \"both\"", 1),
    ] {
        let bookmarks = vec![on_pinboard("https://a.test/x")];
        let plan = plan_with(settings, bookmarks, &held);
        assert_eq!(plan.differing.len(), wanted, "{settings}");
    }
}
