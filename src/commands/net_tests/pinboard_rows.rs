//! `cleanup` over a Pinboard whose bookmarks aren't all spelled as their parsed URLs are, or
//! that gets more of them meanwhile. Pinboard knows each by the `href` it was saved under.

use std::collections::HashMap;

use serde_json::{json, Value};

use super::*;
use crate::bookmark::AccountState;
use crate::cleanup_pass::{self, run_pass, Plan};
use crate::test_support::{capturing_logs, url};

fn row(href: &str, note: &str) -> Value {
    json!({
        "href": href, "description": "t", "extended": note, "tags": "",
        "time": "2020-01-01T00:00:00Z", "shared": "yes", "toread": "no",
    })
}

/// A Pinboard that keeps its bookmarks by the URL as sent.
#[derive(Default)]
struct Account {
    rows: Vec<Value>,
    /// The writes and deletes, by path and URL.
    log: Vec<String>,
    /// One that is saved once this many writes and deletes are done.
    saved_meanwhile: Option<Value>,
    saved_before: usize,
    /// How many of the first writes are made and answered with an error.
    answers_lost: usize,
}

impl Account {
    fn answer(&mut self, request: &wiremock::Request) -> ResponseTemplate {
        if request.url.path() != "/posts/all" && self.log.len() == self.saved_before {
            self.rows.extend(self.saved_meanwhile.take());
        }
        let answer = self.answer_made(request);
        if request.url.path() == "/posts/add" && self.answers_lost > 0 {
            self.answers_lost -= 1;
            return ResponseTemplate::new(503);
        }
        answer
    }

    fn answer_made(&mut self, request: &wiremock::Request) -> ResponseTemplate {
        let done =
            |code: &str| ResponseTemplate::new(200).set_body_json(json!({ "result_code": code }));
        let at = request.url.path();
        if at == "/posts/all" {
            return ResponseTemplate::new(200).set_body_json(&self.rows);
        }
        let sent: HashMap<String, String> = request.url.query_pairs().into_owned().collect();
        let href = &sent["url"];
        self.log.push(format!("{at} {href}"));
        let held = self.rows.iter().position(|row| row["href"] == **href);
        if at == "/posts/delete" {
            return held.map_or_else(
                || done("item not found"),
                |held| {
                    self.rows.remove(held);
                    done("done")
                },
            );
        }
        let mut new = row(href, &sent["extended"]);
        new["tags"] = json!(sent["tags"]);
        new["description"] = json!(sent["description"]);
        match held {
            Some(_) if sent["replace"] == "no" => return done("item already exists"),
            Some(held) => self.rows[held] = new,
            None => self.rows.push(new),
        }
        done("done")
    }

    /// Each bookmark's URL and note.
    fn held(&self) -> Vec<(String, String)> {
        let text = |value: &Value| value.as_str().unwrap().to_owned();
        let rows = self.rows.iter();
        rows.map(|row| (text(&row["href"]), text(&row["extended"])))
            .collect()
    }
}

/// Each URL to move, and where to.
struct Moves<'m>(&'m [(&'m str, &'m str)]);

impl cleanup_pass::CleanupPass for Moves<'_> {
    async fn plan(&self, bookmark: &Bookmark) -> Result<Plan, SourceError> {
        let to = self.0.iter().find(|(from, _)| url(from) == bookmark.url);
        Ok(to.map_or(Plan::Unchanged, |(_, to)| {
            Plan::Bookmark(Bookmark {
                url: url(to),
                ..bookmark.clone()
            })
        }))
    }
}

/// What a `cleanup reddit` run left of the bookmarks, by URL and note, and did.
struct Cleaned {
    held: Vec<(String, String)>,
    writes: Vec<String>,
    logs: Vec<String>,
}

async fn cleaned(held: &[(&str, &str)]) -> Cleaned {
    cleaned_with(held, OnDuplicate::Merge, Account::default(), None).await
}

/// [`cleaned`], or by a pass that makes `moves` and nothing else.
async fn cleaned_with(
    held: &[(&str, &str)],
    on_duplicate: OnDuplicate,
    rows: Account,
    moves: Option<Moves<'_>>,
) -> Cleaned {
    let sources = reddit_and_algolia().await;
    let rows = Arc::new(Mutex::new(Account {
        rows: held.iter().map(|(href, note)| row(href, note)).collect(),
        ..rows
    }));
    let server = MockServer::start().await;
    let answering = Arc::clone(&rows);
    Mock::given(method("GET"))
        .respond_with(move |request: &wiremock::Request| answering.lock().unwrap().answer(request))
        .mount(&server)
        .await;
    let client = PinboardClient::with_base_url("user:tok".into(), server.uri()).unwrap();
    let client = DestinationClient::Pinboard(client);
    let run = async {
        let view = AccountView::new(client.all().await.unwrap());
        let store = CleanupStore::new(&client, view, WriteMode::Live, on_duplicate);
        let reddit = reddit_pass(&sources);
        let pass = async {
            let Some(moves) = moves else {
                return reddit.run(&store).await;
            };
            let held = store.snapshot(|_| true);
            let run = run_pass(&store, &held, "test", NO_DATING, &moves);
            run.await.into_result()
        };
        naming_source("test", pass).await.unwrap();
    };
    let run = crate::http::recording_waits(naming_destination("pinboard", run));
    let (_, logs) = capturing_logs(Box::pin(run)).await;
    let rows = rows.lock().unwrap();
    Cleaned {
        held: rows.held(),
        writes: rows.log.clone(),
        logs,
    }
}

/// `cleanup` would tag each of these, and move the first two.
const TO_MOVE: &str = "https://www.reddit.com/r/rust/comments/abc/é/";
const TO_MOVE_ENCODED: &str = "https://www.reddit.com/r/rust/comments/abc/%C3%A9/";
const IN_PLACE: &str = "https://old.reddit.com/r/rust/comments/abc/é/";
const IN_PLACE_ENCODED: &str = "https://old.reddit.com/r/rust/comments/abc/%C3%A9/";
const IN_PLACE_WITH_PORT: &str = "https://OLD.reddit.com:443/r/rust/comments/abc/%C3%A9/";

/// A write or a delete sent for one of them could reach the other.
#[tokio::test]
async fn cleanup_leaves_bookmarks_only_their_spelling_tells_apart() {
    for held in [
        [(TO_MOVE, "a"), (TO_MOVE_ENCODED, "b")].as_slice(),
        &[(IN_PLACE_ENCODED, "a"), (IN_PLACE, "b")],
        &[(IN_PLACE_WITH_PORT, "a"), (IN_PLACE_ENCODED, "b")],
        &[(IN_PLACE, "a"), (IN_PLACE_ENCODED, "b"), (TO_MOVE, "c")],
    ] {
        let after = cleaned(held).await;
        assert_eq!(after.held, owned(held));
        assert_eq!(after.writes, [""; 0]);

        let logged = |text: &str| after.logs.iter().filter(|line| line.contains(text)).count();
        assert_eq!(logged("more than once, spelled differently"), 1);
        let both = format!("as it is: {} and {}", held[0].0, held[1].0);
        assert_eq!(logged(&both), 1, "{:?}", after.logs);
        let refused = usize::from(held.len() == 3);
        assert_eq!(
            logged("occupied by several bookmarks, spelled differently"),
            refused,
            "{:?}",
            after.logs
        );
    }
}

/// Sent as the parsed URL is spelled, a write would add a second bookmark and a delete find
/// none.
#[tokio::test]
async fn cleanup_writes_and_deletes_a_bookmark_as_it_is_spelled() {
    for (held, wanted) in [
        ([(IN_PLACE, "a")].as_slice(), (IN_PLACE, "a")),
        (&[(TO_MOVE, "a")], (IN_PLACE_ENCODED, "a")),
        (
            &[(IN_PLACE_WITH_PORT, "a"), (TO_MOVE_ENCODED, "b")],
            (IN_PLACE_WITH_PORT, "a\n\nb"),
        ),
    ] {
        let after = cleaned(held).await;
        assert_eq!(after.held, [(wanted.0.into(), wanted.1.into())], "{held:?}");
        assert_ne!(after.writes, [""; 0], "{held:?}");
    }
}

fn owned(held: &[(&str, &str)]) -> Vec<(String, String)> {
    let held = held.iter();
    held.map(|(href, note)| ((*href).into(), (*note).into()))
        .collect()
}

const OLD: &str = "https://www.reddit.com/r/rust/comments/abc/x/";
const NEW: &str = "https://old.reddit.com/r/rust/comments/abc/x/";

/// With merging off, a move never replaces what the run didn't see, nor deletes the old
/// bookmark unless the new one is surely its own. A change in place still replaces, and so
/// does a move with merging on.
#[tokio::test]
async fn a_move_leaves_a_bookmark_saved_at_its_target_meanwhile() {
    use OnDuplicate::{LeaveAlone, Merge};
    for (on_duplicate, from, saved, answers_lost, wanted, told) in [
        (LeaveAlone, OLD, None, 0, [(NEW, "a")].as_slice(), ""),
        (
            LeaveAlone,
            OLD,
            Some(NEW),
            0,
            &[(OLD, "a"), (NEW, "saved")],
            "holds one the run",
        ),
        (
            LeaveAlone,
            OLD,
            None,
            1,
            &[(OLD, "a"), (NEW, "a")],
            "perhaps from a first try",
        ),
        (
            LeaveAlone,
            OLD,
            Some(NEW),
            1,
            &[(OLD, "a"), (NEW, "saved")],
            "perhaps from a first try",
        ),
        (Merge, OLD, Some(NEW), 0, &[(NEW, "a")], ""),
        (LeaveAlone, NEW, None, 0, &[(NEW, "a")], ""),
        (LeaveAlone, NEW, None, 1, &[(NEW, "a")], ""),
    ] {
        let rows = Account {
            saved_meanwhile: saved.map(|url| row(url, "saved")),
            answers_lost,
            ..Account::default()
        };
        let after = cleaned_with(&[(from, "a")], on_duplicate, rows, None).await;
        let case = format!(
            "{on_duplicate:?} {from} {saved:?} {answers_lost}: {:?}",
            after.logs
        );
        assert_eq!(after.held, owned(wanted), "{case}");
        let left = after.logs.iter().find(|line| line.contains("leaving "));
        assert_eq!(left.is_some(), !told.is_empty(), "{case}");
        assert!(left.is_none_or(|line| line.contains(told)), "{case}");
    }
}

/// A URL its bookmark has just left is free, but one whose bookmark could not move isn't.
#[tokio::test]
async fn a_chain_of_moves_stops_behind_a_bookmark_saved_meanwhile() {
    const A: &str = "https://a.example/";
    const B: &str = "https://b.example/";
    const C: &str = "https://c.example/";
    for (saved, answers_lost, wanted) in [
        (None, 0, [(C, "b"), (B, "a")].as_slice()),
        (Some(C), 0, &[(A, "a"), (B, "b"), (C, "saved")]),
        (None, 1, &[(A, "a"), (B, "b"), (C, "b")]),
        (Some(B), 0, &[(A, "a"), (C, "b"), (B, "saved")]),
    ] {
        let rows = Account {
            saved_meanwhile: saved.map(|url| row(url, "saved")),
            saved_before: if saved == Some(B) { 2 } else { 0 },
            answers_lost,
            ..Account::default()
        };
        let moves = Some(Moves(&[(A, B), (B, C)]));
        let held = [(A, "a"), (B, "b")];
        let after = cleaned_with(&held, OnDuplicate::LeaveAlone, rows, moves).await;
        assert_eq!(after.held, owned(wanted), "{saved:?} {answers_lost}");
        let left = after.logs.iter().filter(|line| line.contains("leaving "));
        let wanted_left = wanted.iter().filter(|kept| held.contains(kept)).count();
        assert_eq!(left.count(), wanted_left, "{:#?}", after.logs);
        let refused = after.logs.iter().any(|line| line.contains("not made"));
        assert!(!refused, "{:#?}", after.logs);
    }
}
