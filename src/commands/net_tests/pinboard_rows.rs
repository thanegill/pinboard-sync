//! `cleanup` over a Pinboard whose bookmarks aren't all spelled as their parsed URLs are.
//! Pinboard knows each by the `href` it was saved under.

use std::collections::HashMap;

use serde_json::{json, Value};

use super::*;
use crate::test_support::capturing_logs;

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
}

impl Account {
    fn answer(&mut self, request: &wiremock::Request) -> ResponseTemplate {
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

/// What a `cleanup reddit` run left of the bookmarks, by URL and note, and did.
struct Cleaned {
    held: Vec<(String, String)>,
    writes: Vec<String>,
    logs: Vec<String>,
}

async fn cleaned(held: &[(&str, &str)]) -> Cleaned {
    let sources = reddit_and_algolia().await;
    let rows = held.iter().map(|(href, note)| row(href, note)).collect();
    let rows = Arc::new(Mutex::new(Account {
        rows,
        ..Account::default()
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
        let store = CleanupStore::new(&client, view, WriteMode::Live);
        naming_source("reddit", reddit_pass(&sources).run(&store))
            .await
            .unwrap();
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
        let owned = held
            .iter()
            .map(|(href, note)| ((*href).into(), (*note).into()));
        assert_eq!(after.held, owned.collect::<Vec<_>>());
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
