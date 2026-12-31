use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use serde_json::json;
use wiremock::{Mock, MockServer};

use super::*;
use crate::bookmark::{AccountState, AccountView, CleanupStore, OnDuplicate, WriteMode};
use crate::cleanup_pass::{CleanupPass, PassOutcome, Plan, run_pass};
use crate::config::LinkdingAccount;
use crate::destination::DestinationClient;
use crate::linkding::fake::{Change, Fake, Fault, Held, held, json_answer, with};
use crate::log_context::naming_destination;
use crate::source::SourceError;
use crate::test_support::{NO_DATING, capturing_logs};

/// Moves each bookmark in `0` to the URL beside it.
struct Moves(&'static [(&'static str, &'static str)]);

impl CleanupPass for Moves {
    async fn plan(&self, bookmark: &Bookmark) -> Result<Plan, SourceError> {
        let to = self
            .0
            .iter()
            .find(|(from, _)| *from == bookmark.url.as_str());
        Ok(to.map_or(Plan::Skipped, |(_, to)| {
            Plan::Bookmark(Bookmark {
                url: Url::parse(to).unwrap(),
                ..bookmark.clone()
            })
        }))
    }
}

impl Fake {
    async fn clean(&self, pass: &impl CleanupPass, mode: WriteMode) -> PassOutcome {
        clean_with(&self.client(), pass, mode).await
    }

    /// How often it was asked which tags it adds itself.
    fn tag_questions(&self) -> usize {
        let held = self.held.lock().unwrap();
        let requests = held.requests.iter();
        requests.filter(|request| *request == "GET check/").count()
    }
}

fn linkding(client: DestinationClient) -> LinkdingClient {
    match client {
        DestinationClient::Linkding(client) => client,
        DestinationClient::Pinboard(_) => panic!("not a linkding"),
    }
}

async fn clean_with(
    client: &DestinationClient,
    pass: &impl CleanupPass,
    mode: WriteMode,
) -> PassOutcome {
    let bookmarks = naming_destination(LABEL, client.all()).await.unwrap();
    let store = CleanupStore::new(
        client,
        AccountView::new(bookmarks.clone()),
        mode,
        OnDuplicate::Merge,
    );
    run_named(&store, &bookmarks, pass).await
}

const LABEL: &str = "linkding";

/// [`run_pass`] as a run makes it, in the scope that names the destination.
async fn run_named(
    store: &CleanupStore<'_, DestinationClient>,
    bookmarks: &[Bookmark],
    pass: &impl CleanupPass,
) -> PassOutcome {
    naming_destination(LABEL, run_pass(store, bookmarks, "test", NO_DATING, pass)).await
}

/// The counts of `outcome`: changed, refused and failed writes.
fn counts(outcome: &PassOutcome) -> (usize, usize, usize) {
    (outcome.changed, outcome.refused, outcome.write_failed)
}

const A: &str = "https://a.example/";
const B: &str = "https://b.example/";
const C: &str = "https://c.example/";

#[tokio::test]
async fn a_move_changes_the_url_alone_and_keeps_the_bookmark() {
    let fake = Fake::holding(vec![held(1, A)]).await;

    let outcome = fake.clean(&Moves(&[(A, B)]), WriteMode::Live).await;

    assert_eq!(counts(&outcome), (1, 0, 0));
    assert_eq!(fake.changes(), [format!("PATCH 1 {{\"url\":\"{B}\"}}")]);
}

/// serde quotes what it didn't expect, which could be the token.
#[tokio::test]
async fn a_malformed_answer_names_its_endpoint_and_not_the_token() {
    let since_then = |request: &wiremock::Request| {
        let mut query = request.url.query_pairs();
        query.any(|(key, _)| key == "modified_since")
    };
    let of_page_copies = |request: &wiremock::Request| request.url.path().ends_with("/assets/");
    let malformed = [
        (
            Mock::given(since_then),
            C,
            "/api/bookmarks/: ",
            json!({ "count": "SECRET", "results": [] }),
        ),
        (
            Mock::given(of_page_copies),
            B,
            "/api/bookmarks/1/assets/: ",
            json!({ "results": "SECRET" }),
        ),
    ];
    for (asked, to, endpoint, answer) in malformed {
        let fake = Fake::holding(vec![held(1, A), held(2, B)]).await;
        asked
            .respond_with(json_answer(200, &answer))
            .with_priority(1)
            .mount(&fake.server)
            .await;
        let moves = if to == B {
            Moves(&[(A, B)])
        } else {
            Moves(&[(A, C)])
        };
        let run = Box::pin(fake.clean(&moves, WriteMode::Live));
        let ((outcome, _), logs) = capturing_logs(crate::http::recording_waits(run)).await;
        assert_eq!(outcome.changed, 0, "{logs:#?}");
        assert_eq!(fake.changes(), Vec::<String>::new());
        let logs = logs.join("\n");
        let named = format!("{}{endpoint}", fake.server.uri());
        assert!(logs.contains(&named), "no {named:?} in {logs}");
        assert!(logs.contains("invalid type: string"), "{logs}");
        assert!(!logs.contains("SECRET"), "{logs}");
    }
}

/// linkding shows the address of a bookmark with no title, and a PATCH has it fetch none.
#[tokio::test]
async fn an_address_as_title_goes_when_the_bookmark_moves() {
    for (title, moved) in [(A, ""), ("", ""), ("Mine", "Mine"), (C, C)] {
        let fake = Fake::holding(vec![with(held(1, A), &json!({ "title": title }))]).await;

        for changed in [1, 0] {
            let outcome = fake.clean(&Moves(&[(A, B), (B, B)]), WriteMode::Live).await;
            assert_eq!(counts(&outcome), (changed, 0, 0), "{title:?}");
        }
        assert_eq!(fake.bookmark(1)["url"], B);
        assert_eq!(fake.bookmark(1)["title"], moved);

        let real = with(held(2, C), &json!({ "title": "Real" }));
        fake.held.lock().unwrap().bookmarks.push(real);
        let outcome = fake.clean(&Moves(&[(C, B)]), WriteMode::Live).await;
        assert_eq!(counts(&outcome), (1, 0, 0), "{title:?}");
        let merged = if moved.is_empty() { "Real" } else { moved };
        assert_eq!(fake.bookmark(1)["title"], merged);
    }
}

#[tokio::test]
async fn a_merge_fills_the_bookmark_there_and_deletes_the_other() {
    let fake = Fake::holding(vec![held(1, A), held(2, B)]).await;

    let outcome = fake.clean(&Moves(&[(A, B)]), WriteMode::Live).await;

    assert_eq!(counts(&outcome), (1, 0, 0));
    assert_eq!(
        fake.changes(),
        [
            r#"PATCH 2 {"notes":"note 2\n\nnote 1","tag_names":["tag2","tag1"]}"#,
            "DELETE 1"
        ]
    );
    let held = fake.held.lock().unwrap();
    assert_eq!(held.requests.last().unwrap(), "DELETE 1/");
}

#[tokio::test]
async fn a_merge_stores_every_paragraph_the_other_note_repeats() {
    let fenced = json!({ "notes": "```\n\ncode\n\n```" });
    let fake = Fake::holding(vec![with(held(1, A), &fenced), held(2, B)]).await;

    let outcome = fake.clean(&Moves(&[(A, B)]), WriteMode::Live).await;

    assert_eq!(counts(&outcome), (1, 0, 0));
    assert_eq!(fake.bookmark(2)["notes"], "note 2\n\n```\n\ncode\n\n```");
    assert_eq!(fake.held.lock().unwrap().bookmarks.len(), 1);
}

#[tokio::test]
async fn a_title_and_a_note_are_stored_trimmed_and_the_title_cut() {
    struct Rewrites;
    impl CleanupPass for Rewrites {
        async fn plan(&self, bookmark: &Bookmark) -> Result<Plan, SourceError> {
            Ok(Plan::Bookmark(Bookmark {
                title: format!(" {}", "t".repeat(600)),
                note: "mine\n".into(),
                ..bookmark.clone()
            }))
        }
    }
    let fake = Fake::holding(vec![held(1, A)]).await;
    for changed in [1, 0] {
        let outcome = fake.clean(&Rewrites, WriteMode::Live).await;
        assert_eq!(counts(&outcome), (changed, 0, 0));
    }
    let stored = fake.bookmark(1);
    let title = stored["title"].as_str().unwrap();
    assert!(title.starts_with('t') && title.chars().count() == 512);
    assert_eq!(stored["notes"], "mine");
}

#[tokio::test]
async fn a_chain_of_moves_and_a_merge_at_a_new_url_keep_every_note() {
    let fake = Fake::holding(vec![held(1, A), held(2, B), held(3, C)]).await;
    let pass = Moves(&[(A, B), (B, "https://d.example/"), (C, "https://d.example/")]);

    let outcome = fake.clean(&pass, WriteMode::Live).await;

    assert_eq!(counts(&outcome), (2, 0, 0));
    assert_eq!(
        fake.changes(),
        [
            r#"PATCH 2 {"notes":"note 2\n\nnote 3","tag_names":["tag2","tag3"],"url":"https://d.example/"}"#,
            "DELETE 3",
            &format!("PATCH 1 {{\"url\":\"{B}\"}}"),
        ]
    );
}

#[tokio::test]
async fn an_active_bookmark_wins_over_an_archived_one() {
    let archived = json!({ "is_archived": true });
    for (there, moving, wanted) in [
        (
            with(held(1, B), &archived),
            held(2, A),
            vec![json!({
                "date_added": "2020-01-02T00:00:00Z",
                "is_archived": false,
                "notes": "note 2\n\nnote 1",
                "tag_names": ["tag2", "tag1"],
                "title": "title 2",
            })],
        ),
        (
            held(1, B),
            with(held(2, A), &archived),
            vec![json!({ "notes": "note 1\n\nnote 2", "tag_names": ["tag1", "tag2"] })],
        ),
    ] {
        let fake = Fake::holding(vec![there, moving]).await;
        let outcome = fake.clean(&Moves(&[(A, B)]), WriteMode::Live).await;
        assert_eq!(counts(&outcome), (1, 0, 0));
        let mut wanted: Vec<String> = wanted
            .iter()
            .map(|sent| format!("PATCH 1 {sent}"))
            .collect();
        wanted.push("DELETE 2".into());
        assert_eq!(fake.changes(), wanted);
    }
}

#[tokio::test]
async fn one_active_bookmark_among_archived_ones_makes_the_merged_one_active() {
    let archived = json!({ "is_archived": true });
    let bookmarks = vec![
        with(held(1, B), &archived),
        held(2, A),
        with(held(3, C), &archived),
    ];
    let fake = Fake::holding(bookmarks).await;
    let pass = Moves(&[(A, B), (C, B)]);
    let outcome = fake.clean(&pass, WriteMode::Live).await;
    assert_eq!(counts(&outcome), (1, 0, 0));
    assert_eq!(fake.bookmark(1)["is_archived"], false);
    assert_eq!(fake.bookmark(1)["notes"], "note 2\n\nnote 1\n\nnote 3");
}

/// Each run is of two passes, as `cleanup` makes one per source, and a dry run's second pass
/// goes by what the first would have left.
#[tokio::test]
async fn a_later_pass_goes_on_from_what_an_earlier_one_left() {
    const D: &str = "https://d.example/";
    const X: &str = "https://x.example/x";
    const X_SLASH: &str = "https://x.example/x/";
    let archived = |bookmark| with(bookmark, &json!({ "is_archived": true }));
    let unarchived = json!({ "url": D, "is_archived": false });
    let cases = [
        // Onto a bookmark moved there, which is still archived.
        (
            vec![archived(held(1, A)), held(2, B), held(3, C)],
            [Moves(&[(A, D)]), Moves(&[(B, D)])],
            [false, true],
            (1, unarchived),
        ),
        // Onto one an active bookmark was merged into, which is no longer archived.
        (
            vec![archived(held(1, D)), held(2, B), held(3, C)],
            [Moves(&[(B, D)]), Moves(&[(C, D)])],
            [true, false],
            (1, json!({ "url": D, "is_archived": false })),
        ),
        // The active one comes last in the view, having moved.
        (
            vec![held(1, A), archived(held(2, B))],
            [Moves(&[(A, C)]), Moves(&[(C, D), (B, D)])],
            [false, false],
            (
                1,
                json!({ "title": "title 1", "notes": "note 1\n\nnote 2" }),
            ),
        ),
        // Onto another spelling of where one was moved.
        (
            vec![held(1, A), held(2, B)],
            [Moves(&[(A, X)]), Moves(&[(B, X_SLASH)])],
            [false, false],
            (1, json!({ "url": X, "notes": "note 1\n\nnote 2" })),
        ),
        // To another spelling of where one was moved away.
        (
            vec![held(1, X_SLASH), held(2, B)],
            [Moves(&[(X_SLASH, A)]), Moves(&[(B, X)])],
            [false, false],
            (2, json!({ "url": X })),
        ),
    ];
    for (index, (bookmarks, passes, unarchives, (id, wanted))) in cases.into_iter().enumerate() {
        let fake = Fake::holding(bookmarks).await;
        for mode in [WriteMode::DryRun, WriteMode::Live] {
            let client = fake.client();
            let view = AccountView::new(naming_destination(LABEL, client.all()).await.unwrap());
            let store = CleanupStore::new(&client, view, mode, OnDuplicate::Merge);
            for (pass, unarchives) in passes.iter().zip(unarchives) {
                let bookmarks = store.snapshot(|_| true);
                let outcome = run_named(&store, &bookmarks, pass).await;
                let preview = outcome.preview.join("\n");
                assert_eq!(counts(&outcome), (1, 0, 0), "{index} {mode:?} {preview}");
                if mode.is_dry_run() {
                    assert_eq!(
                        preview.contains("unarchive"),
                        unarchives,
                        "{index} {preview}"
                    );
                }
            }
        }
        let stored = fake.bookmark(id);
        assert_eq!(with(stored.clone(), &wanted), stored, "{index}");
    }
}

/// Only what a merge would lose stands in its way.
#[tokio::test]
async fn a_description_that_stays_all_the_same_is_no_obstacle() {
    for (moving, there) in [("theirs", "theirs"), ("", "theirs")] {
        let fake = Fake::holding(vec![
            with(held(1, A), &json!({ "description": moving })),
            with(held(2, B), &json!({ "description": there })),
        ])
        .await;
        let outcome = fake.clean(&Moves(&[(A, B)]), WriteMode::Live).await;
        assert_eq!(counts(&outcome), (1, 0, 0), "{moving}");
        assert_eq!(fake.bookmark(2)["description"], there);
    }
}

#[tokio::test]
async fn a_merge_that_would_lose_something_is_refused_and_a_dry_run_says_so() {
    let described = with(held(1, A), &json!({ "description": "mine" }));
    for (moving, with_page_copies, why) in [
        (held(1, A), HashSet::from([1]), "saved page copies"),
        (described, HashSet::new(), "its description"),
    ] {
        let fake = Fake::new(Held {
            bookmarks: vec![moving, held(2, B)],
            with_page_copies,
            ..Held::default()
        })
        .await;
        for mode in [WriteMode::DryRun, WriteMode::Live] {
            let outcome = fake.clean(&Moves(&[(A, B)]), mode).await;
            assert_eq!(counts(&outcome), (0, 1, 0));
            if mode.is_dry_run() {
                let preview = outcome.preview.join("\n");
                assert!(preview.contains(why), "{preview}");
            }
        }
        assert_eq!(fake.changes(), [""; 0]);
    }
}

#[tokio::test]
async fn a_bookmark_changed_since_the_read_is_left_alone() {
    type Meddle = fn(&mut Vec<Value>);
    let interlopers: [(&str, Meddle); 5] = [
        ("an edit", |held| held[0]["notes"] = json!("edited")),
        ("an edit of the other field", |held| {
            held[1]["description"] = json!("edited");
        }),
        ("archiving", |held| held[1]["is_archived"] = json!(true)),
        ("a deletion", |held| {
            held.remove(0);
        }),
        ("a deletion of the one staying", |held| {
            held.remove(1);
        }),
    ];
    for (what, change) in interlopers {
        let fake = Fake::new(Held {
            bookmarks: vec![held(1, A), held(2, B)],
            interloper: Some((0, Box::new(move |held| change(&mut held.bookmarks)))),
            ..Held::default()
        })
        .await;
        let outcome = fake.clean(&Moves(&[(A, B)]), WriteMode::Live).await;
        assert_eq!(counts(&outcome), (0, 1, 0), "{what}");
        assert_eq!(fake.changes(), [""; 0], "{what}");
    }
}

#[tokio::test]
async fn the_next_run_finishes_a_merge_whose_delete_failed() {
    let fake = Fake::new(Held {
        bookmarks: vec![held(1, A), held(2, B)],
        refuses_deletes: true,
        ..Held::default()
    })
    .await;
    let outcome = fake.clean(&Moves(&[(A, B)]), WriteMode::Live).await;
    assert_eq!(counts(&outcome), (1, 0, 1));
    {
        let mut held = fake.held.lock().unwrap();
        held.refuses_deletes = false;
        held.changes.clear();
    }

    let outcome = fake.clean(&Moves(&[(A, B)]), WriteMode::Live).await;

    assert_eq!(counts(&outcome), (1, 0, 0));
    assert_eq!(fake.changes(), ["DELETE 1"]);
}

/// linkding would let the move through, leaving two bookmarks it takes for one.
#[tokio::test]
async fn a_move_onto_a_bookmark_saved_since_the_read_is_refused() {
    const READ_AT: &str = "2020-06-01T00:00:00Z";
    const LATER: &str = "2020-06-02T00:00:00Z";
    const TARGET: &str = "https://b.example/x";
    let save = |there: &mut Held, saved_at: &str, is_archived: bool| {
        let fields = json!({ "date_modified": saved_at, "is_archived": is_archived });
        let saved = with(held(9, "https://B.example/x/"), &fields);
        there.bookmarks.push(saved);
    };
    let there: [(&str, usize, Change); 5] = [
        ("GET ", 0, Box::new(move |there| save(there, LATER, false))),
        ("GET ", 0, Box::new(move |there| save(there, LATER, true))),
        // At the very moment of the last change the run saw.
        (
            "GET ",
            0,
            Box::new(move |there| save(there, READ_AT, false)),
        ),
        // Between the two listings, the second of which then shows a later change.
        (
            "GET archived/",
            1,
            Box::new(move |there| {
                save(there, LATER, false);
                let latest =
                    json!({ "date_modified": "2020-06-03T00:00:00Z", "is_archived": true });
                there.bookmarks.push(with(held(8, C), &latest));
            }),
        ),
        // Just before a write, which linkding dates later.
        (
            "PATCH 1/",
            3,
            Box::new(move |there| save(there, LATER, false)),
        ),
    ];
    for (request, before, change) in there {
        let ahead_of_time = json!({ "date_modified": "2999-01-01T00:00:00Z" });
        let fake = Fake::new(Held {
            bookmarks: vec![
                held(1, A),
                held(2, B),
                with(held(3, "https://e.example/"), &ahead_of_time),
            ],
            interloper: Some((before, change)),
            ..Held::default()
        })
        .await;
        let pass = Moves(&[(A, "https://d.example/"), (B, TARGET)]);

        let outcome = fake.clean(&pass, WriteMode::Live).await;

        assert_eq!(counts(&outcome), (1, 1, 0), "{request}");
        assert_eq!(fake.changes().len(), 1, "{request}");
        assert_eq!(fake.held.lock().unwrap().requests[before], request);
    }
}

#[tokio::test]
async fn a_url_is_the_same_when_linkding_says_so() {
    let fake = Fake::holding(vec![
        held(1, "https://a.example/x"),
        held(2, "https://b.example/x/"),
    ])
    .await;
    let pass = Moves(&[
        ("https://a.example/x", "https://b.example/x"),
        ("https://b.example/x/", "https://b.example/x"),
    ]);

    let outcome = fake.clean(&pass, WriteMode::Live).await;

    assert_eq!(counts(&outcome), (1, 0, 0));
    assert_eq!(fake.changes().len(), 2);
    assert_eq!(fake.changes()[1], "DELETE 1");
    assert_eq!(fake.bookmark(2)["url"], "https://b.example/x/");

    // Two it already holds each keep their own.
    let fake = Fake::holding(vec![
        held(1, "https://b.example/x/"),
        held(2, "https://b.example/x//"),
    ])
    .await;
    let pass = Moves(&[
        ("https://b.example/x/", "https://b.example/x"),
        ("https://b.example/x//", "https://b.example/x"),
    ]);
    let outcome = fake.clean(&pass, WriteMode::Live).await;
    assert_eq!(counts(&outcome), (0, 0, 0));
}

/// Pinboard would write one over the other.
#[tokio::test]
async fn a_swap_is_refused() {
    let fake = Fake::holding(vec![held(1, A), held(2, B)]).await;
    for mode in [WriteMode::DryRun, WriteMode::Live] {
        let outcome = fake.clean(&Moves(&[(A, B), (B, A)]), mode).await;
        assert_eq!(counts(&outcome), (0, 2, 0));
    }
    assert_eq!(fake.changes(), [""; 0]);
}

#[tokio::test]
async fn a_dry_run_changes_nothing_and_previews_what_a_run_does() {
    let bookmarks = vec![
        held(1, A),
        with(held(2, B), &json!({ "is_archived": true })),
    ];
    let fake = Fake::holding(bookmarks).await;
    let pass = Moves(&[(A, B)]);

    let outcome = fake.clean(&pass, WriteMode::DryRun).await;

    assert_eq!(fake.changes(), [""; 0]);
    let preview = outcome.preview.join("\n");
    assert!(preview.contains(&format!("absorb {A}")), "{preview}");
    assert!(preview.contains("unarchive"), "{preview}");
    assert_eq!(
        counts(&outcome),
        counts(&fake.clean(&pass, WriteMode::Live).await)
    );
}

/// Rebuilds a note only where it is the tool's, as the sources' passes do.
struct Rebuilds;

impl CleanupPass for Rebuilds {
    async fn plan(&self, bookmark: &Bookmark) -> Result<Plan, SourceError> {
        let is_own = |old: &str| bookmark.note == format!("<blockquote>{old}</blockquote>");
        let mut planned = bookmark.clone();
        if is_own("old") || is_own("new") {
            planned.note = "<blockquote>new</blockquote>".into();
        } else if !bookmark.note.contains("HN Link:") {
            planned.note.push_str("\n\nHN Link: x");
        }
        Ok(Plan::Bookmark(planned))
    }
}

#[tokio::test]
async fn a_note_is_known_in_either_quote_style_and_never_only_restyled() {
    for (stored, wanted) in [
        ("> new", None),
        ("<blockquote>new</blockquote>", None),
        ("> old", Some("> new")),
        ("<blockquote>old</blockquote>", Some("> new")),
        ("> mine\n\nHN Link: x", None),
        ("> mine", Some("> mine\n\nHN Link: x")),
        (
            "<blockquote>mine</blockquote>",
            Some("<blockquote>mine</blockquote>\n\nHN Link: x"),
        ),
    ] {
        let fake = Fake::holding(vec![with(held(1, A), &json!({ "notes": stored }))]).await;
        let outcome = fake.clean(&Rebuilds, WriteMode::Live).await;
        let wanted: Vec<String> = wanted
            .map(|note| format!("PATCH 1 {}", json!({ "notes": note })))
            .into_iter()
            .collect();
        assert_eq!(fake.changes(), wanted, "{stored}");
        assert_eq!(counts(&outcome), (wanted.len(), 0, 0), "{stored}");
    }
}

/// Plans nothing, and says its own note is `0`.
struct Owns(&'static str);

impl CleanupPass for Owns {
    async fn plan(&self, bookmark: &Bookmark) -> Result<Plan, SourceError> {
        Ok(Plan::Bookmark(bookmark.clone()))
    }

    async fn own_note(&self, _bookmark: &Bookmark) -> Option<String> {
        Some(self.0.to_owned())
    }
}

fn notes_kept(note_field: NoteField, quote_style: QuoteStyle) -> LinkdingAccount {
    LinkdingAccount {
        note_field: Some(note_field),
        quote_style: Some(quote_style),
        ..LinkdingAccount::default()
    }
}

#[tokio::test]
async fn a_changed_setting_converts_the_tools_own_notes_alone() {
    const HTML: &str = "<blockquote>one\n\ntwo</blockquote>\n\nFiles: a";
    const MARKDOWN: &str = "> one\n>\n> two\n\nFiles: a";
    const LINK: &str = "HN Link: https://news.ycombinator.com/item?id=1";
    use NoteField::{Description, Notes};
    use QuoteStyle::{Html, Markdown};

    let annotated = format!("{MARKDOWN}\n\nand a thought");
    let others = MARKDOWN.replace("two", "three");
    // The settings, the notes and description held, the tool's own note, and what is sent.
    let cases = [
        (
            (Notes, Markdown),
            (HTML, ""),
            HTML,
            Some(json!({ "notes": MARKDOWN })),
        ),
        (
            (Notes, Html),
            (MARKDOWN, ""),
            HTML,
            Some(json!({ "notes": HTML })),
        ),
        (
            (Description, Markdown),
            (MARKDOWN, ""),
            HTML,
            Some(json!({ "description": MARKDOWN, "notes": "" })),
        ),
        (
            (Notes, Markdown),
            ("", MARKDOWN),
            HTML,
            Some(json!({ "description": "", "notes": MARKDOWN })),
        ),
        (
            (Description, Html),
            (MARKDOWN, ""),
            HTML,
            Some(json!({ "description": HTML, "notes": "" })),
        ),
        (
            (Description, Markdown),
            (LINK, ""),
            LINK,
            Some(json!({ "description": LINK, "notes": "" })),
        ),
        // The user's, or no longer what the source says.
        ((Notes, Html), (&annotated, ""), HTML, None),
        ((Notes, Html), (&others, ""), HTML, None),
        ((Description, Markdown), (&annotated, ""), HTML, None),
        ((Description, Markdown), (&others, ""), HTML, None),
        // Text in both fields.
        (
            (Description, Markdown),
            (MARKDOWN, "a page's own"),
            HTML,
            None,
        ),
        // A description linkding fetched.
        ((Notes, Markdown), ("", "one two"), HTML, None),
    ];
    for ((field, style), (notes, description), own, wanted) in cases {
        let texts = json!({ "notes": notes, "description": description });
        let fake = Fake::holding(vec![with(held(1, A), &texts)]).await;
        let client = || fake.client_with(notes_kept(field, style));

        let preview = clean_with(&client(), &Owns(own), WriteMode::DryRun).await;
        assert_eq!(fake.changes(), [""; 0]);
        let live = clean_with(&client(), &Owns(own), WriteMode::Live).await;

        let case = format!("{field:?} {style:?} {texts}");
        assert_eq!(counts(&preview), counts(&live), "{case}");
        let says = preview
            .preview
            .iter()
            .any(|line| line.contains("move the note from "));
        let moves = wanted
            .as_ref()
            .is_some_and(|sent| sent.as_object().unwrap().len() == 2);
        assert_eq!(says, moves, "{case} {:?}", preview.preview);
        let changes: Vec<_> = wanted
            .map(|sent| format!("PATCH 1 {sent}"))
            .into_iter()
            .collect();
        assert_eq!(fake.changes(), changes, "{case}");
        let again = clean_with(&client(), &Owns(own), WriteMode::Live).await;
        assert_eq!(counts(&again), (0, 0, 0), "a second run of {case}");
    }
}

/// Moves [`A`] to [`B`], and says its own note of either is `0`.
struct OwnsAndMoves(&'static str);

impl CleanupPass for OwnsAndMoves {
    async fn plan(&self, bookmark: &Bookmark) -> Result<Plan, SourceError> {
        Ok(Plan::Bookmark(Bookmark {
            url: Url::parse(B).unwrap(),
            ..bookmark.clone()
        }))
    }

    async fn own_note(&self, _bookmark: &Bookmark) -> Option<String> {
        Some(self.0.to_owned())
    }
}

/// The preview names both fields, and a note that is moved is left in one place.
#[tokio::test]
async fn a_merge_converts_the_note_of_the_bookmark_that_stays() {
    const OWN: &str = "<blockquote>own</blockquote>";
    let texts =
        |notes: &str, description: &str| json!({ "notes": notes, "description": description });
    let (old, new, bare) = (texts("> own", ""), texts("", "> own"), texts("", ""));
    let (more, both) = (texts("", "more"), texts("> own", "> own"));
    let other = texts("other", "");
    let merged = "> own\n\nmore";
    // What the bookmarks held say, all of which end up at `B`; the texts of the one that is
    // left, and whether it is said that its note is moved.
    for (held_texts, description, notes, moves) in [
        (vec![(A, &old), (B, &old)], "> own", "", true),
        (vec![(A, &bare), (B, &old)], "> own", "", true),
        (vec![(A, &old), (B, &new)], "> own", "", false),
        (vec![(A, &more), (B, &old)], merged, "", true),
        (vec![(A, &more), (B, &both)], merged, "> own", false),
        (vec![(A, &old)], "> own", "", true),
        (vec![(A, &old), (C, &bare)], "> own", "", true),
        (vec![(A, &bare), (C, &old)], "> own", "", false),
        (vec![(A, &old), (B, &bare)], "> own", "", false),
        (vec![(A, &old), (B, &more)], "more\n\n> own", "", false),
        (vec![(A, &old), (B, &other)], "> own", "other", false),
    ] {
        let bookmarks: Vec<_> = (1..)
            .zip(&held_texts)
            .map(|(id, (url, texts))| with(held(id, url), texts))
            .collect();
        let fake = Fake::holding(bookmarks).await;
        let client = || fake.client_with(notes_kept(NoteField::Description, QuoteStyle::Markdown));

        let preview = clean_with(&client(), &OwnsAndMoves(OWN), WriteMode::DryRun).await;
        let live = clean_with(&client(), &OwnsAndMoves(OWN), WriteMode::Live).await;

        assert_eq!(counts(&preview), counts(&live), "{held_texts:?}");
        assert_eq!((live.refused, live.write_failed), (0, 0), "{held_texts:?}");
        let mut lines = preview.preview.iter();
        let says = lines.any(|line| line.contains("move the note from notes to description"));
        assert_eq!(says, moves, "{held_texts:?} {:?}", preview.preview);
        let held = fake.held.lock().unwrap().bookmarks.clone();
        assert_eq!(held.len(), 1, "{held:?}");
        assert_eq!(held[0]["url"], B);
        let kept = (&held[0]["description"], &held[0]["notes"]);
        assert_eq!(kept, (&json!(description), &json!(notes)), "{held_texts:?}");
        let changes = fake.changes();
        let again = clean_with(&client(), &OwnsAndMoves(OWN), WriteMode::Live).await;
        assert_eq!(
            (counts(&again), fake.changes()),
            ((0, 0, 0), changes),
            "{held_texts:?}"
        );
    }
}

/// A user's word that also comes up in the new note is not a copy of it.
#[tokio::test]
async fn a_text_that_is_only_part_of_the_new_note_is_not_cleared() {
    let texts = json!({ "notes": "Link", "description": "" });
    let fake = Fake::holding(vec![with(held(1, A), &texts)]).await;
    let client = fake.client_with(notes_kept(NoteField::Description, QuoteStyle::Markdown));

    let outcome = clean_with(&client, &Rebuilds, WriteMode::Live).await;

    assert_eq!(counts(&outcome), (1, 0, 0));
    let stored = fake.bookmark(1);
    assert_eq!(stored["notes"], "Link");
    assert!(
        stored["description"]
            .as_str()
            .unwrap()
            .ends_with("HN Link: x")
    );
}

/// The note stays where the user added to it, so a source that finds the field in use empty
/// must not write a second copy there, only what is new.
#[tokio::test]
async fn an_annotated_note_in_the_other_field_gets_no_second_copy() {
    for (notes, wanted) in [
        ("> new\n\nmine\n\nHN Link: x", None),
        ("<blockquote>old</blockquote>", None),
        (
            "> new\n\nmine",
            Some(json!({ "description": "HN Link: x" })),
        ),
    ] {
        let fake = Fake::holding(vec![with(held(1, A), &json!({ "notes": notes }))]).await;
        let client = fake.client_with(notes_kept(NoteField::Description, QuoteStyle::Markdown));
        let outcome = clean_with(&client, &Rebuilds, WriteMode::Live).await;
        assert_eq!(outcome.write_failed, 0);
        let wanted: Vec<_> = wanted
            .map(|sent| format!("PATCH 1 {sent}"))
            .into_iter()
            .collect();
        assert_eq!(fake.changes(), wanted, "{notes}");
    }
}

/// A Markdown quote that isn't the current description may be the user's, so it stays, with
/// the title and date it says are the tool's; one in HTML is the tool's.
#[tokio::test]
async fn cleanup_github_leaves_a_markdown_quote_that_is_not_the_description() {
    let github = MockServer::start().await;
    let repo = json!({
        "full_name": "o/r",
        "html_url": "https://github.com/o/r",
        "description": "new",
        "homepage": "https://h.example",
    });
    let gist = json!({
        "id": "aa5a315d61ae9438b18d",
        "html_url": "https://gist.github.com/o/aa5a315d61ae9438b18d",
        "description": "new",
        "files": { "a.md": { "filename": "a.md" } },
        "owner": { "login": "o" },
        "created_at": "2020-01-02T03:04:05Z",
        "updated_at": "2020-01-02T03:04:05Z",
    });
    let starred = json!([{ "starred_at": "2023-01-02T03:04:05Z", "repo": repo }]);
    for (path, body) in [
        ("/repos/o/r", &repo),
        ("/user/starred", &starred),
        ("/gists/starred", &json!([gist])),
    ] {
        Mock::given(wiremock::matchers::path(path))
            .respond_with(json_answer(200, body))
            .mount(&github)
            .await;
    }
    let config = crate::github::GitHubConfig::default();
    let client =
        crate::github::GitHubClient::with_base_url("t".into(), config.clone(), github.uri());
    let dates = crate::timefmt::DateOpts {
        use_post_date: true,
        max_age_days: 365 * 100,
        stale_to_now: false,
    };
    let star = |note: &str| {
        let tags = ["github-star", "author:github:o"];
        let fields = json!({ "notes": note, "title": "o/r", "tag_names": tags });
        with(held(1, "https://github.com/o/r"), &fields)
    };
    let gist = |title: &str, note: &str| {
        let tags = ["github-star", "github-gist", "author:github:o"];
        let fields = json!({ "notes": note, "title": title, "tag_names": tags });
        with(held(1, gist["html_url"].as_str().unwrap()), &fields)
    };
    let starred_at = "2023-01-02T03:04:05Z";
    let homepage = "Project homepage: https://h.example";
    for (bookmark, wanted) in [
        (star(&format!("> old\n\n{homepage}")), None),
        (star("> old"), None),
        (star("> new\n\nand a thought of mine"), None),
        (
            star("> new"),
            Some(json!({ "date_added": starred_at, "notes": format!("> new\n\n{homepage}") })),
        ),
        (
            star(&format!("<blockquote>old</blockquote>\n\n{homepage}")),
            Some(json!({ "date_added": starred_at, "notes": format!("> new\n\n{homepage}") })),
        ),
        (
            star(&format!("<blockquote>new</blockquote>\n\n{homepage}")),
            Some(json!({ "date_added": starred_at, "notes": format!("> new\n\n{homepage}") })),
        ),
        (gist("old", "> old\n\nFiles: a.md"), None),
        (
            gist("new", "<blockquote>new</blockquote>\n\nFiles: a.md"),
            Some(json!({ "notes": "> new\n\nFiles: a.md" })),
        ),
        (
            gist("new", "> new\n\nFiles: b.md"),
            Some(json!({ "notes": "> new\n\nFiles: a.md" })),
        ),
        (
            gist("old", "<blockquote>old</blockquote>\n\nFiles: a.md"),
            Some(json!({ "notes": "> new\n\nFiles: a.md", "title": "new" })),
        ),
    ] {
        let note = bookmark["notes"].clone();
        let fake = Fake::holding(vec![bookmark]).await;
        let store = fake.client();
        let bookmarks = naming_destination(LABEL, store.all()).await.unwrap();
        let store = CleanupStore::new(
            &store,
            AccountView::new(bookmarks),
            WriteMode::Live,
            OnDuplicate::Merge,
        );

        let accounts = std::slice::from_ref(&config);
        let run = crate::github::cleanup::run(&store, &client, dates, accounts);
        naming_destination(LABEL, run).await.unwrap();

        let wanted = wanted.map(|sent| format!("PATCH 1 {sent}"));
        assert_eq!(
            fake.changes(),
            wanted.into_iter().collect::<Vec<_>>(),
            "{note}"
        );
    }
}

/// linkding fills only the description itself, so whatever is in `notes` is a note, and a star
/// with one gets no other beside it.
#[tokio::test]
async fn cleanup_github_adds_no_note_beside_one_in_the_field_no_longer_in_use() {
    const URL: &str = "https://github.com/o/r";
    use NoteField::{Description, Notes};
    let github = MockServer::start().await;
    let repo = json!({ "full_name": "o/r", "html_url": URL });
    for (path, body) in [("/repos/o/r", &repo), ("/user/starred", &json!([]))] {
        Mock::given(wiremock::matchers::path(path))
            .respond_with(json_answer(200, body))
            .mount(&github)
            .await;
    }
    let config = crate::github::GitHubConfig::default();
    let client =
        crate::github::GitHubClient::with_base_url("t".into(), config.clone(), github.uri());
    for (field, notes, description, wanted) in [
        (Description, "my words", "", None),
        (Notes, "", "> a quote\n\nmy words", None),
        (Notes, "", "<blockquote>a quote</blockquote> my words", None),
        (Description, "", "", Some(json!({ "description": URL }))),
        (
            Description,
            URL,
            "",
            Some(json!({ "description": URL, "notes": "" })),
        ),
        (Notes, "", "a page's own", Some(json!({ "notes": URL }))),
        (
            Notes,
            "",
            URL,
            Some(json!({ "description": "", "notes": URL })),
        ),
    ] {
        let texts = json!({ "notes": notes, "description": description });
        let fake = Fake::holding(vec![with(held(1, URL), &texts)]).await;
        let store = fake.client_with(notes_kept(field, QuoteStyle::Markdown));
        let bookmarks = naming_destination(LABEL, store.all()).await.unwrap();
        let store = CleanupStore::new(
            &store,
            AccountView::new(bookmarks),
            WriteMode::Live,
            OnDuplicate::Merge,
        );
        let accounts = std::slice::from_ref(&config);
        let dates = crate::timefmt::DateOpts {
            use_post_date: false,
            max_age_days: 1,
            stale_to_now: false,
        };

        let run = crate::github::cleanup::run(&store, &client, dates, accounts);
        naming_destination(LABEL, run).await.unwrap();

        let wanted = wanted.map(|sent| format!("PATCH 1 {sent}"));
        let wanted: Vec<_> = wanted.into_iter().collect();
        assert_eq!(fake.changes(), wanted, "{field:?} {texts}");
    }
}

/// linkding keeps the case a tag first had, so a plan's own would differ on every run.
#[tokio::test]
async fn a_tag_differing_only_in_case_is_no_change() {
    struct Lowercases;
    impl CleanupPass for Lowercases {
        async fn plan(&self, bookmark: &Bookmark) -> Result<Plan, SourceError> {
            let tags = bookmark.tags.iter().map(|tag| tag.to_lowercase());
            Ok(Plan::Bookmark(Bookmark {
                tags: tags.collect(),
                ..bookmark.clone()
            }))
        }
    }
    let fake = Fake::holding(vec![with(held(1, A), &json!({ "tag_names": ["Rust"] }))]).await;
    let outcome = fake.clean(&Lowercases, WriteMode::Live).await;
    assert_eq!(counts(&outcome), (0, 0, 0));
}

#[tokio::test]
async fn at_a_new_url_the_active_bookmarks_give_the_date_and_unread_state() {
    let archived = with(
        held(1, A),
        &json!({ "is_archived": true, "unread": true, "notes": "", "tag_names": [] }),
    );
    let pass = Moves(&[
        (A, "https://d.example/"),
        (B, "https://d.example/"),
        (C, "https://d.example/"),
    ]);
    let fake = Fake::holding(vec![
        archived,
        with(held(2, B), &json!({ "date_added": "2020-01-04T00:00:00Z" })),
        held(3, C),
    ])
    .await;
    let outcome = fake.clean(&pass, WriteMode::Live).await;
    assert_eq!(counts(&outcome), (1, 0, 0));
    let merged = fake.bookmark(2);
    // The earlier of the two active ones', and neither is unread.
    assert_eq!(merged["date_added"], "2020-01-03T00:00:00Z");
    assert_eq!(merged["unread"], false);
}

/// Of the two that move to a new URL, the one with page copies lives on, and the active one
/// still gives it its fields.
#[tokio::test]
async fn a_merge_at_a_new_url_keeps_the_bookmark_with_page_copies() {
    let archived = with(held(2, B), &json!({ "is_archived": true }));
    let pass = Moves(&[(A, C), (B, C)]);
    for (with_page_copies, wanted) in [
        (HashSet::from([2]), (1, 0, 0)),
        (HashSet::from([1, 2]), (1, 1, 0)),
    ] {
        let fake = Fake::new(Held {
            bookmarks: vec![held(1, A), archived.clone()],
            with_page_copies: with_page_copies.clone(),
            ..Held::default()
        })
        .await;
        let dry = fake.clean(&pass, WriteMode::DryRun).await;
        let live = fake.clean(&pass, WriteMode::Live).await;

        assert_eq!((counts(&dry), counts(&live)), (wanted, wanted));
        let preview = dry.preview.join("\n");
        if with_page_copies.len() == 2 {
            assert!(preview.contains("saved page copies"), "{preview}");
            assert_eq!(fake.changes(), [format!("PATCH 1 {{\"url\":\"{C}\"}}")]);
            continue;
        }
        assert!(preview.contains(&format!("move {B}")), "{preview}");
        assert!(preview.contains(&format!("absorb {A}")), "{preview}");
        let sent = json!({
            "date_added": "2020-01-01T00:00:00Z",
            "is_archived": false,
            "notes": "note 1\n\nnote 2",
            "tag_names": ["tag1", "tag2"],
            "title": "title 1",
            "url": C,
        });
        assert_eq!(
            fake.changes(),
            [format!("PATCH 2 {sent}"), "DELETE 1".into()]
        );
    }
}

/// Our own URL type, or our comparison, takes each pair for one, and linkding might not.
#[tokio::test]
async fn a_bookmark_at_a_doubtful_spelling_of_the_target_is_not_merged_into() {
    let to_443 = Moves(&[(A, "https://b.example/x")]);
    let to_plus = Moves(&[(A, "https://b.example/?q=a+b")]);
    for (stored, pass) in [
        ("https://b.example:443/x", to_443),
        ("https://b.example/?q=a%20b", to_plus),
    ] {
        let fake = Fake::holding(vec![held(1, A), held(2, stored)]).await;
        for mode in [WriteMode::DryRun, WriteMode::Live] {
            let outcome = fake.clean(&pass, mode).await;
            assert_eq!(counts(&outcome), (0, 1, 0), "{stored}");
            if mode.is_dry_run() {
                let preview = outcome.preview.join("\n");
                assert!(preview.contains(&format!("holds {stored}")), "{preview}");
            }
        }
        assert_eq!(fake.changes(), [""; 0], "{stored}");
    }
}

/// Adds `0` to every bookmark's tags and moves it to `1`.
struct TagsAndMoves(String, Url);

impl CleanupPass for TagsAndMoves {
    async fn plan(&self, bookmark: &Bookmark) -> Result<Plan, SourceError> {
        let mut planned = bookmark.clone();
        planned.tags.push(&self.0);
        planned.url = self.1.clone();
        Ok(Plan::Bookmark(planned))
    }
}

#[tokio::test]
async fn a_dry_run_shows_what_linkding_has_no_room_for() {
    let at_length = |length: usize| {
        let url = format!("{B}{}", "x".repeat(length - B.len()));
        Url::parse(&url).unwrap()
    };
    for (url, refused) in [(at_length(2048), false), (at_length(2049), true)] {
        for bookmarks in [vec![held(1, A)], vec![held(1, A), held(2, C)]] {
            let fake = Fake::holding(bookmarks).await;
            let pass = TagsAndMoves("tag".into(), url.clone());
            let dry = fake.clean(&pass, WriteMode::DryRun).await;
            let live = fake.clean(&pass, WriteMode::Live).await;
            assert_eq!(counts(&dry), counts(&live));
            assert_eq!(dry.refused > 0, refused);
            let preview = dry.preview.join("\n");
            assert_eq!(preview.contains("refused"), refused, "{preview}");
            assert!(!preview.contains("Pinboard"), "{preview}");
            assert_eq!(fake.changes().is_empty(), refused);
        }
    }
}

/// linkding on `SQLite` lets a user have a tag over its limit.
#[tokio::test]
async fn a_merge_cuts_the_tag_it_adds_and_no_tag_linkding_has() {
    let users = "u".repeat(70);
    let tagged = json!({ "tag_names": [users] });
    let fake = Fake::holding(vec![with(held(1, A), &tagged), held(2, C)]).await;
    let pass = TagsAndMoves("t".repeat(65), Url::parse(C).unwrap());
    let cut = "t".repeat(64);

    let (dry, logs) = capturing_logs(fake.clean(&pass, WriteMode::DryRun)).await;
    assert_eq!(counts(&dry), (1, 0, 0));
    let preview = dry.preview.join("\n");
    assert!(preview.contains(&cut), "{preview}");
    assert!(!preview.contains(&pass.0), "{preview}");
    let warning = format!(
        "WARN linkding: tag `{}` of {C} cut to linkding's 64 characters: `{cut}`",
        pass.0
    );
    assert_eq!(crate::test_support::warnings(&logs), [warning]);

    for changed in [1, 0] {
        let outcome = fake.clean(&pass, WriteMode::Live).await;
        assert_eq!(counts(&outcome), (changed, 0, 0));
    }
    assert_eq!(fake.bookmark(2)["tag_names"], json!(["tag2", cut, users]));
}

/// Removes the tag `auto`, and gives the bookmark the title `0`.
struct Untags(&'static str);

impl CleanupPass for Untags {
    async fn plan(&self, bookmark: &Bookmark) -> Result<Plan, SourceError> {
        let mut planned = bookmark.clone();
        planned.tags.retain(|tag| tag != "Auto" && tag != "mine");
        if !self.0.is_empty() {
            planned.title = self.0.into();
        }
        Ok(Plan::Bookmark(planned))
    }
}

#[tokio::test]
async fn a_tag_linkding_adds_itself_is_not_removed_on_every_run() {
    let tagged = |tags: &[&str]| with(held(1, A), &json!({ "tag_names": tags }));
    // linkding loads the page to say what it adds, so it is asked only when that decides it.
    for (tags, title, runs, asked) in [
        (vec!["a", "Auto"], "title 1", [0, 0], 2),
        (vec!["a", "Auto", "mine"], "title 1", [1, 0], 2),
        (vec!["a", "Auto"], "new", [1, 0], 1),
    ] {
        let fake = Fake::new(Held {
            bookmarks: vec![tagged(&tags)],
            auto_tags: vec!["Auto"],
            ..Held::default()
        })
        .await;
        for changed in runs {
            let outcome = fake.clean(&Untags(title), WriteMode::Live).await;
            assert_eq!(counts(&outcome), (changed, 0, 0), "{tags:?} {title}");
        }
        assert_eq!(fake.bookmark(1)["tag_names"], json!(["a", "Auto"]));
        assert_eq!(fake.tag_questions(), asked, "{tags:?} {title}");
    }
}

/// The plan's own spelling isn't stored, so the bookmark already is as it should be.
#[tokio::test]
async fn a_tag_linkding_adds_itself_stays_on_a_url_spelled_another_way() {
    struct Respells;
    impl CleanupPass for Respells {
        async fn plan(&self, bookmark: &Bookmark) -> Result<Plan, SourceError> {
            let mut planned = bookmark.clone();
            planned.tags.retain(|tag| tag != "Auto");
            planned.url = Url::parse("https://a.example/x").unwrap();
            Ok(Plan::Bookmark(planned))
        }
    }
    let tagged = json!({ "tag_names": ["a", "Auto"] });
    let fake = Fake::new(Held {
        bookmarks: vec![with(held(1, "https://a.example/x/"), &tagged)],
        auto_tags: vec!["Auto"],
        ..Held::default()
    })
    .await;
    let outcome = fake.clean(&Respells, WriteMode::Live).await;
    assert_eq!(counts(&outcome), (0, 0, 0));
}

#[tokio::test]
async fn a_dry_run_says_what_it_could_not_check() {
    let fake = Fake::holding(vec![held(1, A), held(2, B)]).await;
    fake.fail(Fault::unmade("GET", usize::MAX).on("/assets/"));
    let run = Box::pin(fake.clean(&Moves(&[(A, B)]), WriteMode::DryRun));
    let (outcome, _) = crate::http::recording_waits(run).await;
    let preview = outcome.preview.join("\n");
    assert!(preview.contains("could not check it"), "{preview}");
    let error = outcome.into_result().unwrap_err().into_anyhow().to_string();
    assert_eq!(error, "1 bookmark(s) could not be checked for a merge");
}

/// linkding fetches the page to answer, so its silence is no outage.
#[tokio::test]
async fn tags_stay_when_linkding_does_not_say_which_it_adds() {
    let bookmarks = (1..=5).map(|id| {
        let at = held(id, &format!("https://a.example/{id}"));
        with(at, &json!({ "tag_names": ["a", "Auto"] }))
    });
    let fake = Fake::new(Held {
        bookmarks: bookmarks.chain([held(6, A)]).collect(),
        faults: vec![Fault::unmade("GET", usize::MAX).on("/check/")],
        ..Held::default()
    })
    .await;
    let run = crate::http::recording_waits(fake.clean(&UntagsAndMoves, WriteMode::Live));
    let ((outcome, waits), logs) = Box::pin(capturing_logs(run)).await;
    assert_eq!(counts(&outcome), (1, 0, 0));
    assert!(!outcome.gave_up && waits.is_empty());
    assert_eq!(fake.changes(), [format!("PATCH 6 {{\"url\":\"{B}\"}}")]);
    assert_eq!(fake.tag_questions(), 3);
    let said = logs.iter().filter(|line| line.contains("leaving the tags"));
    let ends_it: Vec<bool> = said
        .map(|line| line.contains("every bookmark after"))
        .collect();
    assert_eq!(ends_it, [false, false, true]);
}

struct UntagsAndMoves;

impl CleanupPass for UntagsAndMoves {
    async fn plan(&self, bookmark: &Bookmark) -> Result<Plan, SourceError> {
        match Moves(&[(A, B)]).plan(bookmark).await? {
            Plan::Skipped => Untags("").plan(bookmark).await,
            moved @ (Plan::Bookmark(_) | Plan::Unchanged) => Ok(moved),
        }
    }
}

/// What [`held`] 2 is once 1 is merged into it.
fn merged_already() -> Value {
    json!({ "notes": "note 2\n\nnote 1", "tag_names": ["tag1", "tag2"] })
}

/// `lost` was made and its answer lost; `unmade` never was.
#[tokio::test]
async fn a_write_without_an_answer_is_made_once() {
    for (fault, wanted) in [
        (Fault::lost("PATCH", 1), vec!["PATCH 2", "DELETE 1"]),
        (Fault::unmade("PATCH", 1), vec!["PATCH 2", "DELETE 1"]),
        (Fault::lost("DELETE", 1), vec!["PATCH 2", "DELETE 1"]),
        (Fault::lost("DELETE", 1), vec!["DELETE 1"]),
        (Fault::unmade("DELETE", 2), vec!["DELETE 1"]),
    ] {
        let there = if wanted.len() == 1 {
            with(held(2, B), &merged_already())
        } else {
            held(2, B)
        };
        let fake = Fake::new(Held {
            bookmarks: vec![held(1, A), there],
            // The rule's tag comes back with the write, which is the run's all the same.
            auto_tags: vec!["Auto"],
            faults: vec![fault],
            ..Held::default()
        })
        .await;
        let run = Box::pin(fake.clean(&Moves(&[(A, B)]), WriteMode::Live));
        let (outcome, _) = crate::http::recording_waits(run).await;
        assert_eq!(counts(&outcome), (1, 0, 0), "{fault:?}");
        let made: Vec<String> = fake
            .changes()
            .iter()
            .map(|change| change.split(' ').take(2).collect::<Vec<_>>().join(" "))
            .collect();
        assert_eq!(made, wanted, "{fault:?}");
    }

    // With no tag linkding adds itself.
    let fake = Fake::holding(vec![held(1, A)]).await;
    fake.fail(Fault::lost("PATCH", 1));
    let run = Box::pin(fake.clean(&Moves(&[(A, B)]), WriteMode::Live));
    let (outcome, _) = crate::http::recording_waits(run).await;
    assert_eq!(counts(&outcome), (1, 0, 0));
}

/// What a user does to a bookmark while the run merges it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Meddling {
    Edit,
    Delete,
    Archive,
    SavePageCopy,
}

impl Meddling {
    const ALL: [Self; 4] = [Self::Edit, Self::Delete, Self::Archive, Self::SavePageCopy];

    fn with(self, id: i64, held: &mut Held) {
        let Some(bookmark) = held.at(id) else {
            return;
        };
        match self {
            Self::Edit => bookmark["notes"] = json!("edited"),
            Self::Archive => bookmark["is_archived"] = json!(true),
            Self::SavePageCopy => {
                bookmark["date_modified"] = json!("2021-02-02T00:00:00Z");
                held.with_page_copies.insert(id);
            }
            Self::Delete => held.bookmarks.retain(|held| held["id"] != id),
        }
    }
}

/// What must outlast the run: each block of a note, each bookmark with a page copy, and each
/// archived one.
fn worth_keeping(held: &Held) -> HashSet<String> {
    let mut kept = held.notes();
    for bookmark in &held.bookmarks {
        let id = bookmark["id"].as_i64().unwrap();
        if held.with_page_copies.contains(&id) {
            kept.insert(format!("page copy of {id}"));
        }
        if bookmark["is_archived"] == true {
            kept.insert(format!("archived {id}"));
        }
    }
    kept
}

/// A user meddles with each bookmark of a merge before each of its requests, some of them
/// right after a 502. Only the moment between the last look and a write is unguarded, which
/// for the bookmark merged into spans the last read of the one deleted.
#[tokio::test]
async fn a_merge_loses_nothing_a_user_does_meanwhile() {
    const D: &str = "https://d.example/";
    let merges = [
        (vec![held(1, A), held(2, B)], Moves(&[(A, B)])),
        (
            vec![held(1, A), with(held(2, B), &merged_already())],
            Moves(&[(A, B)]),
        ),
        (
            vec![held(1, A), held(2, B), held(3, C)],
            Moves(&[(A, B), (C, B)]),
        ),
        (vec![held(1, A), held(2, B)], Moves(&[(A, D), (B, D)])),
    ];
    let mut unguarded = HashSet::new();
    for (bookmarks, pass) in merges {
        let fake = Fake::holding(Vec::new()).await;
        let mut client = linkding(fake.client());
        for (id, meddling, fault) in (1..=bookmarks.len()).flat_map(|id| {
            Meddling::ALL.into_iter().flat_map(move |meddling| {
                [None, Some(false), Some(true)].map(|fault| (id, meddling, fault))
            })
        }) {
            let id = i64::try_from(id).unwrap();
            for index in 0.. {
                let wanted = Arc::new(Mutex::new(None));
                let seen = Arc::clone(&wanted);
                let meddle = move |held: &mut Held| {
                    meddling.with(id, held);
                    *seen.lock().unwrap() = Some(worth_keeping(held));
                };
                let before = index + usize::from(fault.is_some());
                *fake.held.lock().unwrap() = Held {
                    bookmarks: bookmarks.clone(),
                    faults: fault
                        .map(|made| Fault::at(index, made))
                        .into_iter()
                        .collect(),
                    interloper: Some((before, Box::new(meddle))),
                    ..Held::default()
                };
                client.failures = Failures::default();
                let store = DestinationClient::Linkding(client);
                let run = Box::pin(clean_with(&store, &pass, WriteMode::Live));
                let (outcome, _) = crate::http::recording_waits(run).await;
                assert!(!outcome.gave_up);
                client = linkding(store);

                let Some(wanted) = wanted.lock().unwrap().take() else {
                    break;
                };
                let held = fake.held.lock().unwrap();
                let kept = worth_keeping(&held);
                let lost: Vec<_> = wanted.difference(&kept).collect();
                if lost.is_empty() {
                    continue;
                }
                let next = &held.requests[before];
                let is_write = !next.starts_with("GET");
                let own_look = format!("GET {id}/");
                let is_moment = is_write
                    || held.requests[before - 1] == own_look
                        && held.requests[before + 1].starts_with("DELETE");
                assert!(
                    is_moment,
                    "{meddling:?} of {id} before request {before}, fault {fault:?}, lost {lost:?}: \
                     {:?}",
                    held.requests
                );
                unguarded.insert(next.split(' ').next().unwrap().to_owned());
            }
        }
    }
    let every_kind = ["GET", "PATCH", "DELETE"].map(str::to_owned);
    assert_eq!(unguarded, every_kind.into());
}

/// What a user does to a bookmark while the run converts its note from `notes` to
/// `description`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rewording {
    AddToTheNote,
    ReplaceTheNote,
    FillTheOtherField,
    Delete,
}

impl Rewording {
    const ALL: [Self; 4] = [
        Self::AddToTheNote,
        Self::ReplaceTheNote,
        Self::FillTheOtherField,
        Self::Delete,
    ];

    fn with(self, held: &mut Held) {
        let Some(bookmark) = held.at(1) else {
            return;
        };
        let note_at = ["notes", "description"].into_iter().find(|field| {
            let text = bookmark[*field].as_str().unwrap();
            text.contains("own")
        });
        let note_at = note_at.unwrap();
        match self {
            Self::AddToTheNote => {
                let note = bookmark[note_at].as_str().unwrap();
                bookmark[note_at] = json!(format!("{note}\n\nmine"));
            }
            Self::ReplaceTheNote => bookmark[note_at] = json!("mine"),
            Self::FillTheOtherField => {
                let other = if note_at == "notes" {
                    "description"
                } else {
                    "notes"
                };
                bookmark[other] = json!("mine");
            }
            Self::Delete => held.bookmarks.clear(),
        }
    }
}

/// How often `text` is a paragraph of either field of a bookmark held.
fn times_held(held: &Held, text: &str) -> usize {
    let fields = held.bookmarks.iter().flat_map(|held| {
        ["notes", "description"].map(|field| held[field].as_str().unwrap().to_owned())
    });
    fields
        .map(|field| field.split("\n\n").filter(|part| *part == text).count())
        .sum()
}

/// A user rewords the bookmark before each request of a conversion, some of them right after a
/// 502 or an answer that was lost, and a second run follows. Only what is done between the
/// last look and the PATCH is unguarded.
#[tokio::test]
async fn a_conversion_loses_and_doubles_nothing_a_user_writes_meanwhile() {
    const HTML: &str = "<blockquote>own</blockquote>";
    let conversions = [
        ((NoteField::Description, QuoteStyle::Markdown), "> own"),
        ((NoteField::Description, QuoteStyle::Html), "> own"),
        ((NoteField::Notes, QuoteStyle::Markdown), HTML),
    ];
    let mut unguarded = HashSet::new();
    let mut reworded = 0;
    for ((field, style), note) in conversions {
        let fake = Fake::holding(Vec::new()).await;
        let clean = async || {
            let client = fake.client_with(notes_kept(field, style));
            let run = Box::pin(clean_with(&client, &Owns(HTML), WriteMode::Live));
            let (outcome, _) = crate::http::recording_waits(run).await;
            assert!(!outcome.gave_up);
        };
        for (rewording, fault) in Rewording::ALL
            .into_iter()
            .flat_map(|rewording| [None, Some(false), Some(true)].map(|fault| (rewording, fault)))
        {
            for index in 0.. {
                let before = index + usize::from(fault.is_some());
                *fake.held.lock().unwrap() = Held {
                    bookmarks: vec![with(held(1, A), &json!({ "notes": note }))],
                    faults: fault
                        .map(|made| Fault::at(index, made))
                        .into_iter()
                        .collect(),
                    interloper: Some((before, Box::new(move |held| rewording.with(held)))),
                    ..Held::default()
                };
                clean().await;
                let (was_reworded, is_moment) = {
                    let held = fake.held.lock().unwrap();
                    let next = held.requests.get(before);
                    let is_moment = next.is_some_and(|next| next.starts_with("PATCH"));
                    (held.interloper.is_none(), is_moment)
                };
                if !was_reworded {
                    break;
                }
                reworded += 1;
                fake.held.lock().unwrap().faults.clear();
                clean().await;

                let held = fake.held.lock().unwrap();
                let case = format!(
                    "{rewording:?} before {before}, fault {fault:?}: {:?}, {:?}",
                    held.requests, held.bookmarks
                );
                let own = times_held(&held, "> own") + times_held(&held, HTML);
                let mine = times_held(&held, "mine");
                let wanted = match rewording {
                    Rewording::AddToTheNote | Rewording::FillTheOtherField => (1, 1),
                    Rewording::ReplaceTheNote => (0, 1),
                    Rewording::Delete => (0, 0),
                };
                if is_moment {
                    if (own, mine) != wanted {
                        unguarded.insert(format!("{rewording:?}"));
                    }
                    assert!(own <= 1 && mine <= 1, "{case}");
                    continue;
                }
                assert_eq!((own, mine), wanted, "{case}");
            }
        }
    }
    assert!(reworded > 40, "{reworded}");
    let edits = [
        Rewording::AddToTheNote,
        Rewording::ReplaceTheNote,
        Rewording::FillTheOtherField,
    ];
    assert_eq!(unguarded, edits.map(|edit| format!("{edit:?}")).into());
}

/// An answer that was lost, or an outage from any request on, leaves each note in one place,
/// and the next run that works converts the rest.
#[tokio::test]
async fn an_outage_amid_conversions_leaves_each_note_once_and_the_next_run_ends_them() {
    const HTML: &str = "<blockquote>own</blockquote>";
    let bookmarks: Vec<Value> = (1..=6)
        .map(|id| {
            with(
                held(id, &format!("https://a.example/{id}")),
                &json!({ "notes": "> own" }),
            )
        })
        .collect();
    let settings = || notes_kept(NoteField::Description, QuoteStyle::Markdown);
    let is_converted = |held: &Value| held["description"] == "> own" && held["notes"] == "";
    for (from, fault) in (0..12).flat_map(|from| {
        [
            Fault::lost("PATCH", 1),
            Fault::lost("PATCH", usize::MAX),
            Fault::unmade("", usize::MAX),
        ]
        .map(|fault| (from, fault))
    }) {
        let fake = Fake::new(Held {
            bookmarks: bookmarks.clone(),
            interloper: Some((from, Box::new(move |held| held.faults.push(fault)))),
            ..Held::default()
        })
        .await;
        let clean = async || {
            let client = fake.client_with(settings());
            let run = Box::pin(clean_with(&client, &Owns(HTML), WriteMode::Live));
            crate::http::recording_waits(run).await.0
        };
        let interrupted = clean().await;
        assert_eq!(interrupted.refused, 0, "{from} {fault:?}");
        {
            let mut held = fake.held.lock().unwrap();
            assert!(held.interloper.is_none());
            assert_eq!(
                times_held(&held, "> own"),
                6,
                "{from} {fault:?} {:?}",
                held.bookmarks
            );
            held.faults.clear();
        }

        let outcome = clean().await;

        assert_eq!(
            (outcome.refused, outcome.write_failed),
            (0, 0),
            "{from} {fault:?}"
        );
        let held = fake.held.lock().unwrap();
        assert!(
            held.bookmarks.iter().all(is_converted),
            "{:?}",
            held.bookmarks
        );
        assert_eq!(times_held(&held, "> own"), 6);
    }
}

/// linkding makes a page copy from the bookmark as it was at the start, and ends by saving
/// all of that. It begins and ends before each pair of requests of a merge.
#[tokio::test]
async fn a_page_copy_that_undoes_a_merge_loses_nothing() {
    const D: &str = "https://d.example/";
    let merges = [
        (vec![held(1, A), held(2, B)], Moves(&[(A, B)]), 2),
        (
            vec![held(1, A), held(2, B), held(3, C)],
            Moves(&[(A, B), (C, B)]),
            2,
        ),
        (vec![held(1, A), held(2, B)], Moves(&[(A, D), (B, D)]), 1),
    ];
    for (bookmarks, pass, kept) in merges {
        let fake = Fake::holding(bookmarks.clone()).await;
        let wanted = fake.held.lock().unwrap().notes();
        let undisturbed = fake.clean(&pass, WriteMode::Live).await;
        assert_eq!(counts(&undisturbed), (1, 0, 0));
        let requests = fake.held.lock().unwrap().requests.len();
        for (begin, end) in (0..requests).flat_map(|b| (b + 1..=requests).map(move |e| (b, e))) {
            let begin_copy = move |held: &mut Held| {
                held.begin_copy(kept);
                held.interloper = Some((end, Box::new(Held::end_copies)));
            };
            *fake.held.lock().unwrap() = Held {
                bookmarks: bookmarks.clone(),
                interloper: Some((begin, Box::new(begin_copy))),
                ..Held::default()
            };
            let outcome = fake.clean(&pass, WriteMode::Live).await;
            assert!(!outcome.gave_up);
            let mut held = fake.held.lock().unwrap();
            held.end_copies();
            assert!(
                held.notes().is_superset(&wanted),
                "{begin} to {end}: {:?}, {:?}",
                held.bookmarks,
                held.requests
            );
        }
    }
}

#[tokio::test]
async fn a_merge_waits_for_an_unfinished_page_copy_and_says_so() {
    let fake = Fake::holding(vec![held(1, A), held(2, B)]).await;
    fake.held.lock().unwrap().begin_copy(2);
    let pass = Moves(&[(A, B)]);
    let dry = fake.clean(&pass, WriteMode::DryRun).await;
    let run = fake.clean(&pass, WriteMode::Live);
    let (live, logs) = Box::pin(capturing_logs(run)).await;
    assert_eq!((counts(&dry), counts(&live)), ((0, 1, 0), (0, 1, 0)));
    for said in [dry.preview.join("\n"), logs.join("\n")] {
        assert!(said.contains("yet to finish a page copy"), "{said}");
    }
    assert_eq!(fake.changes(), [""; 0]);

    fake.held.lock().unwrap().end_copies();
    let outcome = fake.clean(&pass, WriteMode::Live).await;
    assert_eq!(counts(&outcome), (1, 0, 0));
}

/// The wait before another try is long enough to save one.
#[tokio::test]
async fn a_move_tried_again_looks_again_for_a_bookmark_there() {
    for (fault, before, wanted) in [
        (Fault::unmade("PATCH", 1), 4, (0, 0, 1)),
        // The bookmark's own read, right before the write.
        (Fault::at(2, false), 3, (0, 1, 0)),
    ] {
        let saved = with(
            held(9, "https://B.example"),
            &json!({ "date_modified": "2020-06-02T00:00:00Z" }),
        );
        let fake = Fake::new(Held {
            bookmarks: vec![held(1, A)],
            faults: vec![fault],
            interloper: Some((before, Box::new(|there| there.bookmarks.push(saved)))),
            ..Held::default()
        })
        .await;
        let pass = Moves(&[(A, B)]);
        let run = crate::http::recording_waits(fake.clean(&pass, WriteMode::Live));
        let ((outcome, waits), logs) = Box::pin(capturing_logs(run)).await;
        assert_eq!(counts(&outcome), wanted, "{fault:?}");
        assert_eq!(waits.len(), 1, "{fault:?}");
        assert_eq!(fake.changes(), [""; 0], "{fault:?}");
        let said = logs.join("\n");
        assert!(said.contains("already holds another bookmark"), "{said}");
    }
}

/// Someone else deleted it between the last look and the request.
#[tokio::test]
async fn a_bookmark_already_gone_is_as_good_as_deleted_and_can_not_be_moved() {
    for (bookmarks, write, before, wanted) in [
        (vec![held(1, A), held(2, B)], "DELETE 1/", 11, (1, 0, 0)),
        (vec![held(1, A)], "PATCH 1/", 3, (0, 1, 0)),
    ] {
        let fake = Fake::new(Held {
            bookmarks,
            interloper: Some((before, Box::new(|held| Meddling::Delete.with(1, held)))),
            ..Held::default()
        })
        .await;
        let outcome = fake.clean(&Moves(&[(A, B)]), WriteMode::Live).await;
        assert_eq!(counts(&outcome), wanted);
        assert_eq!(fake.held.lock().unwrap().requests[before], write);
    }
}

/// A store that stays down costs a bounded wait, and one that never takes some bookmarks
/// still gets the others.
#[tokio::test]
async fn an_outage_ends_the_run_and_a_few_broken_bookmarks_do_not() {
    let bookmarks: Vec<Value> = (1..=30)
        .map(|id| {
            let day = format!("2020-01-{id:02}T00:00:00Z");
            let at = held(id, &format!("https://a.example/{id}"));
            with(at, &json!({ "date_added": day }))
        })
        .collect();
    let holding = |faults: Vec<Fault>| Held {
        bookmarks: bookmarks.clone(),
        faults,
        ..Held::default()
    };
    let retitles = Untags("new");

    let down = [
        // The bookmark reads fail 5 tries each; the writes are tried 5 times, then once.
        (Fault::unmade("", usize::MAX), 3, 90),
        (Fault::unmade("", usize::MAX).answering(429), 3, 90),
        (Fault::unmade("PATCH", usize::MAX), 10, 90),
        (Fault::unmade("PATCH", usize::MAX).answering(429), 10, 90),
        // Something other than linkding answers these.
        (Fault::unmade("", usize::MAX).answering(200), 3, 0),
        (Fault::unmade("", usize::MAX).answering(302), 3, 0),
        // No later request would fare better.
        (Fault::unmade("GET", usize::MAX).answering(401), 1, 0),
        (Fault::unmade("PATCH", usize::MAX).answering(401), 1, 0),
    ];
    for (fault, failed, seconds) in down {
        let fake = Fake::new(holding(Vec::new())).await;
        let client = fake.client();
        let bookmarks = naming_destination(LABEL, client.all()).await.unwrap();
        fake.fail(fault);
        let view = AccountView::new(bookmarks.clone());
        let store = CleanupStore::new(&client, view, WriteMode::Live, OnDuplicate::Merge);
        let run = run_named(&store, &bookmarks, &retitles);
        let (outcome, waits) = Box::pin(crate::http::recording_waits(run)).await;
        assert_eq!(counts(&outcome), (0, 0, failed), "{fault:?}");
        let waited: std::time::Duration = waits.iter().sum();
        assert_eq!(waited.as_secs(), seconds, "{fault:?}");
        let error = outcome.into_result().unwrap_err().into_anyhow().to_string();
        assert!(error.contains("the rest were not tried"), "{error}");

        let again = run_named(&store, &bookmarks, &retitles);
        let (outcome, waits) = Box::pin(crate::http::recording_waits(again)).await;
        assert!(outcome.gave_up && waits.is_empty(), "{fault:?}");
    }

    let broken = [3, 4, 5, 6, 7, 12, 14, 16, 18, 20, 22].map(|id| {
        let path: &'static str = Box::leak(format!("/{id}/").into_boxed_str());
        Fault::unmade("PATCH", usize::MAX).on(path)
    });
    let fake = Fake::new(holding(broken.to_vec())).await;
    let run = Box::pin(fake.clean(&retitles, WriteMode::Live));
    let (outcome, waits) = crate::http::recording_waits(run).await;
    assert_eq!(counts(&outcome), (19, 0, 11));
    // Waiting for each would use up the time a run may waste, and end every run there.
    assert!(!outcome.gave_up && waits.is_empty(), "{waits:?}");
}

/// One left alone without a try says nothing about whether linkding takes writes again.
#[tokio::test]
async fn a_bookmark_deleted_meanwhile_does_not_prolong_an_outage() {
    let bookmarks = (1..=20).map(|id| {
        let at = held(id, &format!("https://a.example/{id}"));
        with(at, &json!({ "date_added": "2020-01-01T00:00:00Z" }))
    });
    let fake = Fake::new(Held {
        bookmarks: bookmarks.collect(),
        faults: vec![Fault::unmade("PATCH", usize::MAX)],
        interloper: Some((0, Box::new(|there| Meddling::Delete.with(5, there)))),
        ..Held::default()
    })
    .await;
    let run = Box::pin(fake.clean(&Untags("new"), WriteMode::Live));
    let (outcome, waits) = crate::http::recording_waits(run).await;
    assert_eq!(counts(&outcome), (0, 1, 10));
    let waited: std::time::Duration = waits.iter().sum();
    assert_eq!(waited.as_secs(), 90);
}

/// Failures too far apart to look like an outage would otherwise cost a wait each.
#[tokio::test]
async fn a_run_that_wasted_its_time_ends() {
    for (fault, wanted) in [
        (Fault::unmade("PATCH", 1), (0, 0, 1)),
        (Fault::unmade("GET", 1), (0, 0, 1)),
    ] {
        let fake = Fake::holding(vec![held(1, A), held(2, B)]).await;
        let client = linkding(fake.client());
        client
            .failures
            .waste(MAX_WASTED.saturating_sub(std::time::Duration::from_nanos(1)));
        let store = DestinationClient::Linkding(client);
        let bookmarks = naming_destination(LABEL, store.all()).await.unwrap();
        fake.fail(fault);
        let store = CleanupStore::new(
            &store,
            AccountView::new(bookmarks.clone()),
            WriteMode::Live,
            OnDuplicate::Merge,
        );
        let run = run_named(&store, &bookmarks, &Untags("new"));
        let (outcome, _) = Box::pin(crate::http::recording_waits(run)).await;
        assert_eq!(counts(&outcome), wanted, "{fault:?}");
        assert!(outcome.gave_up, "{fault:?}");
    }
}

/// The bookmark may have changed by the next try, so waiting for a connection is left to the
/// read before it.
#[tokio::test]
async fn a_write_does_not_wait_for_a_connection() {
    let account = crate::config::LinkdingAccount {
        url: "http://127.0.0.1:1".into(),
        token: Some("SECRET".into()),
        ..Default::default()
    };
    let client = LinkdingClient::reusing_connections(&account);
    let endpoint = client.bookmark_endpoint(1, "").unwrap();
    let sent = client.send_write(Method::DELETE, &endpoint, None);
    let (sent, waits) = Box::pin(crate::http::recording_waits(sent)).await;
    assert!(sent.is_err() && waits.is_empty(), "{waits:?}");
    let (read, waits) = Box::pin(crate::http::recording_waits(client.read_one(1))).await;
    let waited: std::time::Duration = waits.iter().sum();
    assert!(read.is_err() && waited.as_secs() >= 155, "{waits:?}");
}

#[tokio::test]
async fn a_refusal_says_what_linkding_answered() {
    let fake = Fake::new(Held {
        bookmarks: vec![held(1, A)],
        interloper: Some((3, Box::new(|there| there.bookmarks.push(held(9, B))))),
        ..Held::default()
    })
    .await;
    let run = fake.clean(&Moves(&[(A, B)]), WriteMode::Live);
    let (outcome, logs) = Box::pin(capturing_logs(run)).await;
    assert_eq!(counts(&outcome), (0, 1, 0));
    assert!(
        logs.iter().any(|line| line.contains("already exists")),
        "{logs:?}"
    );
}

/// Several can share a parsed URL here too, and are told apart by how they are stored.
#[tokio::test]
async fn bookmarks_only_their_spelling_tells_apart_are_named_as_stored() {
    let [one, other] = ["https://a.example/x", "https://A.example/x"];
    let fake = Fake::holding(vec![held(1, one), held(2, other)]).await;
    let client = fake.client();
    let bookmarks = naming_destination(LABEL, client.all()).await.unwrap();
    let opening = async {
        CleanupStore::new(
            &client,
            AccountView::new(bookmarks),
            WriteMode::Live,
            OnDuplicate::LeaveAlone,
        )
    };
    let (store, logs) = capturing_logs(opening).await;

    assert_eq!(store.snapshot(|_| true), []);
    let named = format!("as it is: {one} and {other}");
    assert!(logs.iter().any(|line| line.contains(&named)), "{logs:?}");
}

/// A target held under another spelling is taken too, and is named as it is stored. So is
/// one of two bookmarks linkding holds under spellings of one URL.
#[tokio::test]
async fn with_merging_off_a_taken_target_is_found_by_any_spelling() {
    const THERE: &str = "https://b.example/x/";
    const ASKED: &str = "https://b.example/x";
    const ONE: &str = "https://c.example/x";
    const OTHER: &str = "https://c.example/x/";
    let fake = Fake::holding(vec![
        held(1, A),
        held(2, THERE),
        held(3, ONE),
        held(4, OTHER),
    ])
    .await;
    let client = fake.client();
    let bookmarks = naming_destination(LABEL, client.all()).await.unwrap();
    let view = AccountView::new(bookmarks.clone());
    let store = CleanupStore::new(&client, view, WriteMode::Live, OnDuplicate::LeaveAlone);
    let pass = Moves(&[(A, ASKED), (ONE, ONE), (OTHER, ONE)]);

    let run = run_named(&store, &bookmarks, &pass);
    let (outcome, logs) = crate::test_support::capturing_logs(run).await;

    assert_eq!(counts(&outcome), (0, 0, 0));
    assert_eq!(outcome.left_alone, 2);
    assert_eq!(fake.changes(), [""; 0]);
    let line = logs.iter().find(|line| line.contains("leaving")).unwrap();
    assert!(line.contains(A) && line.contains(THERE), "{line}");
}

/// Every request of a `pass` with merging off, twice, and what it leaves.
async fn left_alone_and_settled(fake: &Fake, pass: &Moves) -> PassOutcome {
    let run = async || {
        let client = fake.client();
        let bookmarks = naming_destination(LABEL, client.all()).await.unwrap();
        let view = AccountView::new(bookmarks);
        let store = CleanupStore::new(&client, view, WriteMode::Live, OnDuplicate::LeaveAlone);
        let bookmarks = store.snapshot(|_| true);
        run_named(&store, &bookmarks, pass).await
    };
    let outcome = run().await;
    let changes = fake.changes();
    let second = run().await;
    assert_eq!(fake.changes(), changes, "a second run");
    assert_eq!(second.left_alone, outcome.left_alone, "a second run");
    outcome
}

/// An archived bookmark at the target keeps it, archived; of two that move, the active one
/// goes, as it would lead their merge, and neither changes its state.
#[tokio::test]
async fn with_merging_off_archived_bookmarks_stay_archived() {
    let archived = |bookmark| with(bookmark, &json!({ "is_archived": true }));
    let to_c = Moves(&[(A, C), (B, C)]);
    for (bookmarks, moved) in [
        (vec![held(1, A), archived(held(2, C))], None),
        (vec![archived(held(1, A)), held(2, C)], None),
        (vec![archived(held(1, A)), held(2, B)], Some(2)),
        (vec![held(1, A), archived(held(2, B))], Some(1)),
        (vec![archived(held(1, A)), archived(held(2, B))], Some(1)),
    ] {
        let fake = Fake::holding(bookmarks.clone()).await;

        let outcome = left_alone_and_settled(&fake, &to_c).await;

        assert_eq!(outcome.left_alone, 1);
        let wanted = moved.map(|id: i64| format!("PATCH {id} {{\"url\":\"{C}\"}}"));
        assert_eq!(fake.changes(), Vec::from_iter(wanted));
        for (id, before) in (1..).zip(&bookmarks) {
            assert_eq!(fake.bookmark(id)["is_archived"], before["is_archived"]);
        }
    }
}

/// One that an earlier pass moved comes last in the view, and leads all the same.
#[tokio::test]
async fn with_merging_off_the_active_one_moves_after_an_earlier_pass_too() {
    const D: &str = "https://d.example/";
    let archived = with(held(2, B), &json!({ "is_archived": true }));
    let fake = Fake::holding(vec![held(1, A), archived]).await;
    let client = fake.client();
    let view = AccountView::new(naming_destination(LABEL, client.all()).await.unwrap());
    let store = CleanupStore::new(&client, view, WriteMode::Live, OnDuplicate::LeaveAlone);

    for pass in [Moves(&[(A, C)]), Moves(&[(C, D), (B, D)])] {
        let bookmarks = store.snapshot(|_| true);
        assert_eq!(run_named(&store, &bookmarks, &pass).await.changed, 1);
    }

    let urls = [1, 2].map(|id| fake.bookmark(id)["url"].clone());
    assert_eq!(urls, [D, B]);
}

/// Every way three bookmarks can move among their URLs and a free one, with each write made,
/// failing once, or made with its answer lost: linkding deletes none, and each has all it had
/// but its URL.
#[tokio::test]
async fn with_merging_off_no_bookmark_is_deleted_or_rewritten() {
    struct Table([&'static str; 3]);
    impl CleanupPass for Table {
        async fn plan(&self, bookmark: &Bookmark) -> Result<Plan, SourceError> {
            let at = [A, B, C]
                .iter()
                .position(|url| *url == bookmark.url.as_str());
            Ok(at.map_or(Plan::Skipped, |at| {
                Plan::Bookmark(Bookmark {
                    url: Url::parse(self.0[at]).unwrap(),
                    ..bookmark.clone()
                })
            }))
        }
    }
    const TARGETS: [&str; 4] = [A, B, C, "https://d.example/"];
    for index in 0..64 {
        let table = Table([
            TARGETS[index % 4],
            TARGETS[index / 4 % 4],
            TARGETS[index / 16],
        ]);
        for fault in [
            None,
            Some(Fault::unmade("PATCH", 1)),
            Some(Fault::lost("PATCH", 1)),
        ] {
            let bookmarks = vec![held(1, A), held(2, B), held(3, C)];
            let fake = Fake::holding(bookmarks.clone()).await;
            if let Some(fault) = fault {
                fake.fail(fault);
            }
            let client = fake.client();
            let read = naming_destination(LABEL, client.all()).await.unwrap();
            let view = AccountView::new(read.clone());
            let store = CleanupStore::new(&client, view, WriteMode::Live, OnDuplicate::LeaveAlone);

            let run = run_named(&store, &read, &table);
            let (_, _) = crate::http::recording_waits(run).await;

            let case = format!("{:?} {fault:?}: {:?}", table.0, fake.changes());
            let mut urls = HashSet::new();
            for (id, before) in (1..).zip(&bookmarks) {
                let mut after = fake.bookmark(id);
                let url = after["url"].as_str().unwrap().to_owned();
                let target = table.0[usize::try_from(id).unwrap() - 1];
                assert!(url == before["url"] || url == target, "{case}");
                assert!(urls.insert(url), "two at one URL: {case}");
                for changing in ["url", "date_modified"] {
                    after[changing] = before[changing].clone();
                }
                assert_eq!(after, *before, "{case}");
            }
        }
    }
}
