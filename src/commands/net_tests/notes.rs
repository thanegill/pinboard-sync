//! What each source's cleanup makes of its notes on a linkding whose `note_field` or
//! `quote_style` has changed.

use serde_json::{json, Value};

use super::*;
use crate::config::{LinkdingAccount, NoteField, QuoteStyle};
use crate::htmltext::{html_to_markdown, quotes_to_markdown};
use crate::linkding::fake::{held, with, Fake, Fault};
use NoteField::{Description, Notes};
use QuoteStyle::{Html, Markdown};

pub(super) const REPO: &str = "https://github.com/o/r";
pub(super) const GIST: &str = "https://gist.github.com/o/aa5a315d61ae9438b18d";
pub(super) const POST: &str = "https://old.reddit.com/r/rust/comments/ghi/x/";
pub(super) const COMMENT: &str = "https://old.reddit.com/r/rust/comments/abc/x/def/";
const THREAD: &str = "Thread: https://old.reddit.com/r/rust/comments/abc/x/";
pub(super) const ITEM: &str = "https://news.ycombinator.com/item?id=42";
const ARTICLE: &str = "https://example.com/x";
const LINK: &str = "HN Link: https://news.ycombinator.com/item?id=42";
const SAID: &str = "<blockquote>said</blockquote>";

/// Whether `/api/info` has the `link_permalink` of a comment, as the saved listing does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Thread {
    Given,
    LeftOut,
}

/// `text` as Algolia has it.
fn story_html(text: &str) -> String {
    let escaped = text.replace('<', "&lt;").replace('>', "&gt;");
    escaped.replace("\n\n", "<p>")
}

/// Every source with one of each thing it has, whose text is `text`: a repo with a homepage,
/// a gist of two files that is `starred` or not, a post, a comment and a story.
pub(super) async fn sources(text: &str, thread: Thread, starred: bool) -> MockServer {
    let gist = json!({
        "id": "aa5a315d61ae9438b18d", "html_url": GIST, "description": text,
        "files": { "a.md": { "filename": "a.md" }, "b.md": { "filename": "b.md" } },
        "owner": { "login": "o" },
        "created_at": "2020-01-02T03:04:05Z", "updated_at": "2020-01-02T03:04:05Z",
    });
    let mut comment = json!({
        "name": "t1_def", "body": text, "subreddit": "rust", "author": "ann",
        "permalink": "/r/rust/comments/abc/x/def/",
    });
    if thread == Thread::Given {
        comment["link_permalink"] = json!("/r/rust/comments/abc/x/");
    }
    let post = json!({
        "name": "t3_ghi", "title": "The post", "selftext": text, "is_self": true,
        "subreddit": "rust", "author": "ann", "permalink": "/r/rust/comments/ghi/x/",
    });
    let story_text = story_html(text);
    let starred_gists = if starred { json!([gist]) } else { json!([]) };
    let server = MockServer::start().await;
    for (at, answer) in [
        ("/user/starred", json!([])),
        (
            "/repos/o/r",
            json!({ "full_name": "o/r", "html_url": REPO, "description": text,
                    "homepage": "https://h.example/docs" }),
        ),
        ("/gists/starred", starred_gists),
        ("/gists/aa5a315d61ae9438b18d", gist),
        (
            "/api/info.json",
            json!({ "kind": "Listing", "data": { "after": null, "children": [
                { "kind": "t1", "data": comment }, { "kind": "t3", "data": post },
            ] } }),
        ),
        (
            "/api/v1/search",
            json!({ "hits": [{
                "objectID": "42", "title": "Cool", "url": ARTICLE, "author": "alice",
                "story_text": story_text, "_tags": ["story", "author_alice", "story_42"],
            }] }),
        ),
    ] {
        Mock::given(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .mount(&server)
            .await;
    }
    server
}

/// The pass of the source that `url` is of.
pub(super) fn pass_for(url: &str, sources: &MockServer) -> CleanupPass {
    if url.contains("github.com") {
        let config = GitHubConfig::default();
        CleanupPass::GitHub(GitHubCleanup {
            client: GitHubClient::with_base_url("t".into(), config.clone(), sources.uri()),
            configured: vec![config],
            dates: NO_DATING,
        })
    } else if url.contains("reddit.com") {
        reddit_pass(sources)
    } else {
        hackernews_pass(sources)
    }
}

async fn clean(
    fake: &Fake,
    pass: &CleanupPass,
    (field, style): (NoteField, QuoteStyle),
) -> Result<(), SourceError> {
    let client = fake.client_with(LinkdingAccount {
        note_field: Some(field),
        quote_style: Some(style),
        ..LinkdingAccount::default()
    });
    let run = async {
        let view = AccountView::new(client.all().await.unwrap());
        let store = CleanupStore::new(&client, view, WriteMode::Live, OnDuplicate::Merge);
        naming_source("test", pass.run(&store)).await
    };
    Box::pin(naming_destination("linkding", run)).await
}

/// The name of the field in use, then of the other.
fn names(field: NoteField) -> [&'static str; 2] {
    match field {
        Notes => ["notes", "description"],
        Description => ["description", "notes"],
    }
}

/// `bookmark` with `note` in the field `field`, and none in the other.
fn noted(bookmark: Value, field: &str, note: &str) -> Value {
    let mut texts = json!({ "notes": "", "description": "" });
    texts[field] = json!(note);
    with(bookmark, &texts)
}

/// `html` as `style` has it.
fn in_style(html: &str, style: QuoteStyle) -> String {
    match style {
        Html => html.to_owned(),
        Markdown => quotes_to_markdown(html),
    }
}

/// A star's tags, for `cleanup github` to know it by.
fn tagged(id: i64, url: &str) -> Value {
    let tags = if url.starts_with("https://gist.") {
        json!(["github-star", "github-gist", "author:github:o"])
    } else if url.contains("github.com") {
        json!(["github-star", "author:github:o"])
    } else {
        json!([])
    };
    with(held(id, url), &json!({ "tag_names": tags }))
}

/// A quoted text with a `<blockquote>` of its own is converted there and back like any other,
/// and a comment's note whether or not Reddit says what thread it is in.
#[tokio::test]
async fn each_sources_note_is_converted_and_an_annotated_one_is_not() {
    for (text, thread, starred) in [
        ("said", Thread::Given, true),
        ("said", Thread::LeftOut, false),
        (
            "use <blockquote>x</blockquote>\n\n> here",
            Thread::LeftOut,
            true,
        ),
    ] {
        let sources = sources(text, thread, starred).await;
        let quote = format!("<blockquote>{text}</blockquote>");
        let story = html_to_markdown(&story_html(text));
        let story = format!("{LINK}\n\n<blockquote>{story}</blockquote>");
        for (url, note) in [
            (
                REPO,
                format!("{quote}\n\nProject homepage: https://h.example/docs"),
            ),
            (GIST, format!("{quote}\n\nFiles: a.md, b.md")),
            (POST, quote.clone()),
            (COMMENT, format!("{THREAD}\n\n{quote}")),
            (ITEM, story.clone()),
            (ARTICLE, story),
        ] {
            let case = format!("{url} {text:?} {thread:?}");
            let pass = pass_for(url, &sources);
            let fake = Fake::holding(vec![noted(tagged(1, url), "notes", &note)]).await;
            for (field, style) in [
                (Description, Markdown),
                (Notes, Html),
                (Notes, Markdown),
                (Description, Html),
            ] {
                clean(&fake, &pass, (field, style)).await.unwrap();
                let changes = fake.changes();
                clean(&fake, &pass, (field, style)).await.unwrap();
                assert_eq!(fake.changes(), changes, "a second run of {case}");
                let [used, other] = names(field);
                let stored = fake.bookmark(1);
                assert_eq!(stored[used], in_style(&note, style), "{case}");
                assert_eq!(stored[other], "", "{case}");
            }

            let annotated = format!("{note}\n\nmine");
            let fake = Fake::holding(vec![noted(tagged(1, url), "notes", &annotated)]).await;
            clean(&fake, &pass, (Description, Markdown)).await.unwrap();
            let stored = fake.bookmark(1);
            assert_eq!(stored["notes"], json!(annotated), "{case}");
            assert_eq!(stored["description"], "", "{case}");
        }
    }
}

/// Only the comment's own thread, alone on its line, is what sync wrote.
#[tokio::test]
async fn a_comment_note_that_links_anything_but_its_thread_stays() {
    let sources = sources("said", Thread::LeftOut, true).await;
    let pass = reddit_pass(&sources);
    for (first, moves) in [
        (THREAD.to_owned(), true),
        (
            "Thread: https://www.reddit.com/r/rust/comments/abc/x/".into(),
            true,
        ),
        (format!("Thread: {POST}"), false),
        (format!("Thread: {COMMENT}"), false),
        (format!("{} mine", THREAD.trim_end_matches('/')), false),
        ("Thread: mine".into(), false),
        ("mine".into(), false),
    ] {
        let note = format!("{first}\n\n> said");
        let fake = Fake::holding(vec![noted(held(1, COMMENT), "notes", &note)]).await;
        clean(&fake, &pass, (Description, Markdown)).await.unwrap();
        let stored = fake.bookmark(1);
        let wanted = if moves { ["", &note] } else { [&note, ""] };
        assert_eq!(stored["notes"], wanted[0], "{first}");
        assert_eq!(stored["description"], wanted[1], "{first}");
    }
}

/// The note of an age-gated link is found by the post it leads to.
#[tokio::test]
async fn the_note_of_an_age_gated_post_is_converted_as_its_url_is_cleaned() {
    let sources = sources("said", Thread::Given, true).await;
    let gate = "https://old.reddit.com/over18?dest=\
                https%3A%2F%2Fold.reddit.com%2Fr%2Frust%2Fcomments%2Fghi%2Fx%2F";
    let fake = Fake::holding(vec![noted(held(1, gate), "notes", SAID)]).await;

    let pass = reddit_pass(&sources);
    clean(&fake, &pass, (Description, Markdown)).await.unwrap();

    let stored = fake.bookmark(1);
    let texts = (&stored["url"], &stored["description"], &stored["notes"]);
    assert_eq!(texts, (&json!(POST), &json!("> said"), &json!("")));
}

/// A note in the field no longer in use that isn't what its source says today stays whole and
/// alone. A bare description can be linkding's own, so it is no such note.
#[tokio::test]
async fn an_outdated_note_in_the_other_field_gets_nothing_beside_it() {
    let sources = sources("said", Thread::Given, true).await;
    let full_star = format!("{SAID}\n\nProject homepage: https://h.example/docs");
    for (url, note, rebuilt) in [
        (REPO, SAID.to_owned(), None),
        (
            REPO,
            format!("{SAID}\n\nProject homepage: https://h.example"),
            None,
        ),
        (REPO, "said".into(), Some(full_star)),
        (REPO, REPO.into(), None),
        (GIST, format!("{SAID}\n\nFiles: a.md"), None),
        (GIST, "Files: a.md".into(), None),
        (POST, "said".into(), Some(SAID.to_owned())),
    ] {
        let pass = pass_for(url, &sources);
        for (field, style) in [
            (Description, Markdown),
            (Description, Html),
            (Notes, Markdown),
            (Notes, Html),
        ] {
            for held_style in [Markdown, Html] {
                let [used, other] = names(field);
                let note = in_style(&note, held_style);
                let fake = Fake::holding(vec![noted(tagged(1, url), other, &note)]).await;
                for _ in 0..3 {
                    clean(&fake, &pass, (field, style)).await.unwrap();
                }
                let rebuilt = rebuilt.as_ref().filter(|_| field == Notes);
                let wanted = rebuilt.map_or(String::new(), |note| in_style(note, style));
                let case = format!("{url} {note:?} to {field:?} {style:?}");
                let stored = fake.bookmark(1);
                assert_eq!(stored[used], json!(wanted), "{case}");
                assert_eq!(stored[other], json!(note), "{case}");
                let changes = fake.changes().join("\n");
                let notes_sent = changes.matches("\"notes\"").count()
                    + changes.matches("\"description\"").count();
                assert_eq!(notes_sent, usize::from(rebuilt.is_some()), "{case}");
            }
        }
    }
}

/// Two bookmarks of one thing, of whose notes only one may be converted: the quote both have
/// is kept once, and each word of the user's with it.
#[tokio::test]
async fn a_merge_keeps_one_of_a_quote_in_two_styles() {
    let sources = sources("said\n\nmore", Thread::Given, true).await;
    let quote = "<blockquote>said\n\nmore</blockquote>";
    let homepage = "\n\nProject homepage: https://h.example/docs";
    for (from, to, note) in [
        (
            "https://www.reddit.com/r/rust/comments/ghi/x/",
            POST,
            quote.to_owned(),
        ),
        (
            "https://www.github.com/o/r",
            REPO,
            format!("{quote}{homepage}"),
        ),
        (ITEM, ARTICLE, format!("{LINK}\n\n{quote}")),
    ] {
        let pass = pass_for(to, &sources);
        for style in [Markdown, Html] {
            let old_style = if style == Markdown { Html } else { Markdown };
            let own = in_style(&note, old_style);
            for field in [Notes, Description] {
                for added in [
                    ["", ""],
                    ["\n\nmine", ""],
                    ["\r\n\r\nmine", ""],
                    ["", "\n\nmine"],
                    ["\n\nhers", "\n\nmine"],
                ] {
                    let [used, other] = names(field);
                    let [one, two] =
                        [(1, from, added[0]), (2, to, added[1])].map(|(id, url, added)| {
                            noted(tagged(id, url), used, &format!("{own}{added}"))
                        });
                    let fake = Fake::holding(vec![one, two]).await;
                    for _ in 0..3 {
                        clean(&fake, &pass, (field, style)).await.unwrap();
                    }
                    let case = format!("{to} {field:?} {style:?} {added:?}");
                    let left = fake.held.lock().unwrap().bookmarks.clone();
                    let [left] = &left[..] else {
                        panic!("{case}: {left:?}")
                    };
                    let text = left[used].as_str().unwrap();
                    for word in ["said", "more", "mine", "hers"] {
                        let had = word == "said" || word == "more" || added.concat().contains(word);
                        assert_eq!(
                            text.matches(word).count(),
                            usize::from(had),
                            "{case} {text}"
                        );
                    }
                    assert!(!text.contains('\r'), "{case} {text:?}");
                    if added == ["", ""] {
                        assert_eq!(text, in_style(&note, style), "{case}");
                    }
                    assert_eq!(left[other], "", "{case}");
                }
            }
        }
    }
}

/// linkding's own description of the bookmark that stays is no obstacle, but a note of the
/// user's in the field no longer in use is.
#[tokio::test]
async fn a_merge_takes_in_a_note_from_the_field_no_longer_in_use() {
    let sources = sources("said", Thread::Given, true).await;
    let pass = reddit_pass(&sources);
    let www = "https://www.reddit.com/r/rust/comments/ghi/x/";
    for (gone, kept, merges) in [
        ("> said", "", true),
        ("> said", "fetched by linkding", true),
        ("> said\n\nmine", "", false),
        ("> said\n\nmine", "fetched by linkding", false),
    ] {
        let bookmarks = || {
            vec![
                noted(held(1, www), "description", gone),
                noted(held(2, POST), "description", kept),
            ]
        };
        let fake = Fake::holding(bookmarks()).await;
        for _ in 0..2 {
            clean(&fake, &pass, (Notes, Markdown)).await.unwrap();
        }
        let left = fake.held.lock().unwrap().bookmarks.len();
        assert_eq!(left, if merges { 1 } else { 2 }, "{gone:?} {kept:?}");
        let stored = fake.bookmark(2);
        assert_eq!(stored["description"], kept);
        if merges {
            assert_eq!(stored["notes"], "> said");
        } else {
            assert_eq!(fake.bookmark(1)["description"], gone);
        }
    }
}

/// The paragraphs of the note taken along need not end up next to each other.
#[tokio::test]
async fn a_merge_takes_in_a_note_whose_quote_is_there_already() {
    let sources = sources("said", Thread::Given, true).await;
    let own = format!("{LINK}\n\n> said");
    let fake = Fake::holding(vec![
        noted(held(1, ITEM), "description", &own),
        noted(held(2, ARTICLE), "notes", "> said\n\nmine"),
    ])
    .await;

    let pass = hackernews_pass(&sources);
    clean(&fake, &pass, (Notes, Markdown)).await.unwrap();

    assert_eq!(fake.held.lock().unwrap().bookmarks.len(), 1);
    let wanted = format!("> said\n\nmine\n\n{LINK}");
    assert_eq!(fake.bookmark(2)["notes"], json!(wanted));
}

/// The pass over the notes of articles goes by what the one over the items left.
#[tokio::test]
async fn an_article_that_took_in_its_item_is_converted_with_all_it_got() {
    let sources = sources("said", Thread::Given, true).await;
    let note = format!("{LINK}\n\n{SAID}");
    let item = with(held(1, ITEM), &json!({ "tag_names": ["from-the-item"] }));
    let bookmarks = vec![
        noted(item, "notes", &note),
        noted(held(2, ARTICLE), "notes", &note),
    ];
    let fake = Fake::holding(bookmarks).await;

    let pass = hackernews_pass(&sources);
    clean(&fake, &pass, (Notes, Markdown)).await.unwrap();

    let stored = fake.bookmark(2);
    assert_eq!(stored["notes"], json!(quotes_to_markdown(&note)));
    let tags = stored["tag_names"].to_string();
    assert!(tags.contains("from-the-item"), "{tags}");
}

#[tokio::test]
async fn an_article_whose_note_could_not_be_converted_fails_the_run() {
    let sources = sources("said", Thread::Given, true).await;
    let note = format!("{LINK}\n\n{SAID}");
    let fake = Fake::holding(vec![noted(held(1, ARTICLE), "notes", &note)]).await;
    fake.fail(Fault::unmade("PATCH", usize::MAX));

    let pass = hackernews_pass(&sources);
    let run = clean(&fake, &pass, (Notes, Markdown));
    let (result, _) = crate::http::recording_waits(run).await;

    let error = result.unwrap_err().into_anyhow().to_string();
    assert!(error.contains("1 bookmark(s) failed to write"), "{error}");
}
