//! What `cleanup` makes of bookmarks an import copied from Pinboard, against what the import
//! warned of.

use serde_json::{json, Value};

use super::notes::{pass_for, sources, Thread, COMMENT, GIST, ITEM, POST, REPO};
use super::*;
use crate::config::{Config, LinkdingAccount, NoteField, QuoteStyle};
use crate::destination::Destination;
use crate::import::mapping::{ImportSettings, Mapping};
use crate::import::{import, Export};
use crate::linkding::fake::{held, with, Fake};
use crate::test_support::tag_list;
use NoteField::{Description, Notes};

const RENAMED: &str = "https://github.com/o/old";

/// One pass of each source.
fn passes(sources: &MockServer) -> [CleanupPass; 3] {
    [REPO, POST, ITEM].map(|url| pass_for(url, sources))
}

/// The entry's `note_field` and `quote_style`.
type Entry = (NoteField, QuoteStyle);

fn client(fake: &Fake, (note_field, quote_style): Entry) -> DestinationClient {
    fake.client_with(LinkdingAccount {
        note_field: Some(note_field),
        quote_style: Some(quote_style),
        ..LinkdingAccount::default()
    })
}

async fn clean(fake: &Fake, entry: Entry, passes: &[CleanupPass]) -> Vec<String> {
    let before = fake.changes().len();
    for pass in passes {
        let client = client(fake, entry);
        let run = async {
            let view = AccountView::new(client.all().await.unwrap());
            let store = CleanupStore::new(&client, view, WriteMode::Live, OnDuplicate::Merge);
            naming_source("test", pass.run(&store)).await
        };
        Box::pin(naming_destination("linkding", run)).await.unwrap();
    }
    fake.changes().split_off(before)
}

/// One bookmark of each source, as Pinboard has it once `sync` and `cleanup` are done with it.
async fn settled(sources: &MockServer) -> Vec<Bookmark> {
    let first = [REPO, GIST, POST, COMMENT, ITEM].iter().zip(1..);
    let first = first.map(|(url, id)| {
        let is_githubs = url.contains("github.com");
        let tags: &[&str] = if is_githubs {
            &["github-star", "github-gist"]
        } else {
            &[]
        };
        let title = match *url {
            REPO => "o/r",
            GIST => "a.md",
            _ => "title",
        };
        with(
            held(id, url),
            &json!({ "notes": "", "tag_names": tags, "title": title }),
        )
    });
    let fake = Fake::holding(first.collect()).await;
    let as_on_pinboard = (Notes, QuoteStyle::Html);
    clean(&fake, as_on_pinboard, &passes(sources)).await;
    let client = client(&fake, as_on_pinboard);
    naming_destination("linkding", client.all()).await.unwrap()
}

/// A linkding with `bookmarks` imported under the `import` table `toml`, its entry, and what
/// the import warns of.
async fn imported(
    bookmarks: &[Bookmark],
    toml: &str,
    note_field: NoteField,
) -> (Fake, Entry, Vec<String>) {
    let settings: ImportSettings = toml::from_str(toml).unwrap();
    let mapping = Mapping::new(&[&settings], note_field).unwrap();
    let config = Config::parse(
        "[[pinboard]]\n[[linkding]]\nurl = \"http://127.0.0.1:9\"\n[[reddit]]\n[[github]]\n\
         [[hackernews]]\n",
    )
    .unwrap();
    let destinations = Destination::all(&config);
    let [from, to] = [&destinations[0], &destinations[1]].map(Destination::tiers);
    let warnings = mapping.warnings(&config, &from, &to);

    let entry = (note_field, QuoteStyle::Markdown);
    let fake = Fake::holding(Vec::new()).await;
    let to = OpenDestination {
        label: "linkding".into(),
        client: client(&fake, entry),
        ..open_destination(&[])
    };
    let from = Export {
        label: "pinboard".into(),
        bookmarks: bookmarks.to_vec(),
        unreadable: 0,
    };
    Box::pin(import(from, to, &mapping, WriteMode::Live))
        .await
        .unwrap();
    (fake, entry, warnings)
}

/// An import of `settled` warns `warned` times, and the next cleanup makes the changes
/// `wanted`, once.
async fn expect_changes(
    settled: &[Bookmark],
    toml: &str,
    note_field: NoteField,
    warned: usize,
    wanted: &[String],
    passes: &[CleanupPass],
) {
    let case = format!("{toml} {note_field:?}");
    let (fake, entry, warnings) = imported(settled, toml, note_field).await;
    assert_eq!(warnings.len(), warned, "{case}: {warnings:?}");
    let changes = clean(&fake, entry, passes).await;
    assert_eq!(changes, wanted, "{case}");
    let again = clean(&fake, entry, passes).await;
    assert_eq!(again, Vec::<String>::new(), "{case}");
}

/// Each warning says what the next `cleanup` does, and where there is none it does nothing.
#[tokio::test]
async fn cleanup_undoes_of_an_import_only_what_the_import_warned_of() {
    let sources = sources("said", Thread::Given, true).await;
    let passes = passes(&sources);
    let settled = settled(&sources).await;
    let moved = |to: &str, from: &str| {
        [
            (1, "> said\n\nProject homepage: https://h.example/docs"),
            (2, "> said\n\nFiles: a.md, b.md"),
            (3, "> said"),
            (
                5,
                "HN Link: https://news.ycombinator.com/item?id=42\n\n> said",
            ),
        ]
        .map(|(id, note)| format!("PATCH {id} {}", json!({ to: note, from: "" })))
        .to_vec()
    };
    let retagged = |tags: &[(i64, &[&str])]| -> Vec<String> {
        let changes = tags.iter();
        let changes =
            changes.map(|(id, tags)| format!("PATCH {id} {}", json!({ "tag_names": tags })));
        changes.collect()
    };
    let post = ["author:reddit:ann", "reddit", "subreddit:rust"];
    let comment = [
        "author:reddit:ann",
        "reddit",
        "reddit-comment",
        "subreddit:rust",
    ];
    let github = ["github-star", "github-gist", "author:github:o"];
    for (toml, note_field, warned, wanted) in [
        ("", Notes, 0, vec![]),
        ("", Description, 0, vec![]),
        ("note_field = \"both\"", Notes, 1, vec![]),
        ("note_field = \"both\"", Description, 1, vec![]),
        (
            "note_field = \"notes\"",
            Description,
            1,
            moved("description", "notes"),
        ),
        (
            "note_field = \"description\"",
            Notes,
            1,
            moved("notes", "description"),
        ),
        ("public = \"always\"", Notes, 0, vec![]),
        (
            "toread = \"never\"\ntoread_tag = \"later\"",
            Notes,
            0,
            vec![],
        ),
        ("date = \"now\"", Notes, 0, vec![]),
        ("add_tags = [\"imported\"]", Notes, 0, vec![]),
        ("drop_tags = [\"github-star\"]", Notes, 1, vec![]),
        ("drop_tags = [\"github-gist\"]", Notes, 1, vec![]),
        (
            "drop_tags = [\"reddit\"]",
            Notes,
            1,
            retagged(&[(3, &post), (4, &comment)]),
        ),
        (
            "drop_tags = [\"author:github:o\"]",
            Notes,
            1,
            retagged(&[(1, &github), (2, &github)]),
        ),
        (
            "rename_tags = { \"subreddit:rust\" = \"rust\" }",
            Notes,
            2,
            retagged(&[(3, &post), (4, &comment)]),
        ),
        (
            "add_tags = [\"lang:perl\"]",
            Notes,
            1,
            retagged(&[(1, &github), (2, &github)]),
        ),
        (
            "add_tags = [\"subreddit\"]",
            Notes,
            1,
            retagged(&[(3, &post), (4, &comment)]),
        ),
    ] {
        expect_changes(&settled, toml, note_field, warned, &wanted, &passes).await;
    }
}

/// linkding takes the two spellings for one tag, and so does `cleanup`.
#[tokio::test]
async fn cleanup_knows_a_tag_the_import_spelled_another_way() {
    let sources = sources("said", Thread::Given, true).await;
    let passes = passes(&sources);
    let settled = settled(&sources).await;
    let star = "rename_tags = { github-star = \"GitHub-Star\" }";
    let star_and_more = format!("{star}\ndrop_tags = [\"author:github:o\"]");
    for (toml, warned) in [
        ("rename_tags = { reddit = \"Reddit\" }", 0),
        (
            "rename_tags = { \"author:github:o\" = \"Author:GitHub:o\" }",
            0,
        ),
        (
            "rename_tags = { \"subreddit:rust\" = \"subreddit:Rust\" }",
            0,
        ),
        (star, 0),
    ] {
        expect_changes(&settled, toml, Notes, warned, &[], &passes).await;
    }
    let github = json!({ "tag_names": ["GitHub-Star", "github-gist", "author:github:o"] });
    let put_back = [1, 2].map(|id| format!("PATCH {id} {github}"));
    expect_changes(&settled, &star_and_more, Notes, 1, &put_back, &passes).await;
}

/// The repo has a new homepage since the notes were written, and another one has been renamed to it.
#[tokio::test]
async fn a_note_put_elsewhere_or_twice_goes_stale_or_stops_a_merge_as_warned() {
    let sources = sources("said", Thread::Given, true).await;
    let renamed = json!({ "full_name": "o/r", "html_url": REPO, "description": "said" });
    Mock::given(path("/repos/o/old"))
        .respond_with(ResponseTemplate::new(200).set_body_json(renamed))
        .mount(&sources)
        .await;
    let passes = [pass_for(REPO, &sources)];
    let star = |url: &str, note: &str| Bookmark {
        title: "o/r".into(),
        note: note.into(),
        tags: tag_list(&["github-star", "author:github:o"]),
        ..stored_at(url)
    };
    let fresh = "> said\n\nProject homepage: https://h.example/docs";
    let outdated = "> said\n\nProject homepage: https://old.example/";
    let written = "<blockquote>said</blockquote>\n\nProject homepage: https://old.example/";
    for (toml, note_field, notes, wanted) in [
        ("both", Notes, [fresh, outdated], None),
        ("both", Description, [outdated, fresh], None),
        ("description", Notes, ["", outdated], Some("description")),
        ("notes", Description, [outdated, ""], Some("notes")),
        ("notes", Notes, [fresh, ""], None),
    ] {
        let case = format!("{toml} {note_field:?}");
        let toml = format!("note_field = \"{toml}\"");
        let (fake, entry, _) = imported(&[star(REPO, written)], &toml, note_field).await;
        clean(&fake, entry, &passes).await;
        let stored = fake.bookmark(1);
        assert_eq!([&stored["notes"], &stored["description"]], notes, "{case}");

        let two = [star(REPO, "mine"), star(RENAMED, "mine too")];
        let (fake, entry, _) = imported(&two, &toml, note_field).await;
        clean(&fake, entry, &passes).await;
        let held: Vec<Value> = fake.held.lock().unwrap().bookmarks.clone();
        let Some(elsewhere) = wanted else {
            assert_eq!(held.len(), 1, "{case}: {held:?}");
            let kept = if note_field == Notes {
                "notes"
            } else {
                "description"
            };
            assert_eq!(held[0][kept], "mine\n\nmine too", "{case}");
            continue;
        };
        assert_eq!(held.len(), 2, "{case}: {held:?}");
        assert_eq!(held[0][elsewhere], "mine", "{case}");
        assert_eq!(held[1][elsewhere], "mine too", "{case}");
        let own_beside = if note_field == Notes { fresh } else { "" };
        let used = if note_field == Notes {
            "notes"
        } else {
            "description"
        };
        assert_eq!(held[0][used], own_beside, "{case}");
    }
}

/// `date = "now"` is undone within the cap alone, and by nothing when it is stale, as the
/// import's date is fresh; a kept date goes to now by `cleanup_stale_to_now`.
#[tokio::test]
async fn cleanup_dates_an_imported_bookmark_as_the_import_warned() {
    let sources = sources("said", Thread::Given, true).await;
    let starred = json!([{ "starred_at": "2020-01-02T03:04:05Z", "repo": {
        "full_name": "o/r", "html_url": REPO, "description": "said",
    } }]);
    Mock::given(path("/user/starred"))
        .respond_with(ResponseTemplate::new(200).set_body_json(starred))
        .with_priority(1)
        .mount(&sources)
        .await;
    let star = [settled(&sources).await.remove(0)];
    assert_eq!(star[0].url.as_str(), REPO);
    let this_year = |date: &Value| date.as_str().unwrap() > "2025";
    for (toml, max_age_days, stale_to_now, wanted) in [
        ("date = \"now\"", 100_000, false, "by its source"),
        ("date = \"now\"", 30, false, "as imported"),
        ("date = \"now\"", 30, true, "as imported"),
        ("", 100_000, false, "by its source"),
        ("", 30, false, "as imported"),
        ("", 30, true, "now"),
    ] {
        let case = format!("{toml} {max_age_days} {stale_to_now}");
        let (fake, entry, _) = imported(&star, toml, Notes).await;
        let as_imported = fake.bookmark(1)["date_added"].clone();
        assert_eq!(this_year(&as_imported), !toml.is_empty(), "{case}");
        let mut pass = pass_for(REPO, &sources);
        let CleanupPass::GitHub(github) = &mut pass else {
            panic!("not GitHub's");
        };
        github.dates = DateOpts {
            use_post_date: true,
            max_age_days,
            stale_to_now,
        };
        clean(&fake, entry, &[pass]).await;
        let date = fake.bookmark(1)["date_added"].clone();
        match wanted {
            "by its source" => assert_eq!(date, "2020-01-02T03:04:05Z", "{case}"),
            "as imported" => assert_eq!(date, as_imported, "{case}"),
            _ => assert!(date != as_imported && this_year(&date), "{case}: {date}"),
        }
    }
}
