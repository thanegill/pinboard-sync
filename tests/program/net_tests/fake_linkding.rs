//! A linkding that keeps what it is sent.

use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use crate::support::SECRET;

const BOOKMARKS: &str = "/api/bookmarks/";

#[derive(Default)]
struct Held {
    bookmarks: Vec<Value>,
    /// Each POST, PATCH and DELETE, as `PATCH /api/bookmarks/1/`.
    writes: Vec<String>,
}

pub struct FakeLinkding {
    held: Arc<Mutex<Held>>,
    server: MockServer,
}

pub fn bookmark(id: usize, url: &str) -> Value {
    json!({
        "id": id,
        "url": url,
        "title": "Title",
        "description": "",
        "notes": "",
        "is_archived": false,
        "unread": false,
        "shared": false,
        "tag_names": [],
        "date_added": "2020-01-01T00:00:00Z",
        "date_modified": "2020-01-01T00:00:00Z",
    })
}

impl FakeLinkding {
    pub async fn holding(bookmarks: impl IntoIterator<Item = Value>) -> Self {
        let held = Arc::new(Mutex::new(Held {
            bookmarks: bookmarks.into_iter().collect(),
            writes: Vec::new(),
        }));
        let server = MockServer::start().await;
        let answering = Arc::clone(&held);
        Mock::given(any())
            .respond_with(move |request: &Request| answering.lock().unwrap().answer(request))
            .mount(&server)
            .await;
        Self { held, server }
    }

    #[cfg(target_os = "linux")]
    pub fn hold(&self, bookmark: Value) {
        self.held.lock().unwrap().bookmarks.push(bookmark);
    }

    /// A `[[linkding]]` entry for this server.
    pub fn config(&self, token: &str) -> String {
        let url = self.server.uri();
        format!("[[linkding]]\nurl = \"{url}\"\ntoken = \"{token}\"\n")
    }

    pub fn bookmarks(&self) -> Vec<Value> {
        self.held.lock().unwrap().bookmarks.clone()
    }

    pub fn urls(&self) -> Vec<String> {
        let bookmarks = self.bookmarks();
        let urls = bookmarks.iter().map(|held| held["url"].as_str().unwrap());
        urls.map(str::to_owned).collect()
    }

    /// The writes since the last call.
    pub fn take_writes(&self) -> Vec<String> {
        std::mem::take(&mut self.held.lock().unwrap().writes)
    }
}

impl Held {
    fn answer(&mut self, request: &Request) -> ResponseTemplate {
        let json = |status, body: Value| ResponseTemplate::new(status).set_body_json(body);
        let sent_token = request.headers.get("authorization").unwrap();
        if sent_token != format!("Token {SECRET}").as_str() {
            let quoted = sent_token.to_str().unwrap();
            return json(401, json!({ "detail": format!("no user has {quoted}") }));
        }
        let (method, path) = (request.method.as_str(), request.url.path());
        if matches!(method, "POST" | "PATCH" | "DELETE") {
            self.writes.push(format!("{method} {path}"));
        }
        let below = path.strip_prefix(BOOKMARKS).unwrap();
        let of_id = below.split('/').next().and_then(|id| id.parse().ok());
        let at = self.bookmarks.iter().position(|held| {
            let id = held["id"].as_u64();
            id.is_some() && id == of_id
        });
        match (method, below, at) {
            ("OPTIONS", ..) => ResponseTemplate::new(405),
            ("GET", "" | "archived/", _) => {
                let is_listed = |held: &&Value| held["is_archived"] == (below == "archived/");
                let listed: Vec<_> = self.bookmarks.iter().filter(is_listed).collect();
                json(200, json!({ "count": listed.len(), "results": listed }))
            }
            ("GET", "check/", _) => json(200, json!({ "bookmark": null, "auto_tags": [] })),
            ("POST", "", _) => {
                let mut created = bookmark(self.bookmarks.len() + 1, "");
                set(&mut created, request);
                self.bookmarks.push(created.clone());
                json(201, created)
            }
            ("GET", _, Some(_)) if below.ends_with("/assets/") => {
                json(200, json!({ "count": 0, "results": [] }))
            }
            ("GET", _, Some(at)) => json(200, self.bookmarks[at].clone()),
            ("PATCH", _, Some(at)) => {
                set(&mut self.bookmarks[at], request);
                json(200, self.bookmarks[at].clone())
            }
            ("DELETE", _, Some(at)) => {
                self.bookmarks.remove(at);
                ResponseTemplate::new(204)
            }
            _ => ResponseTemplate::new(404),
        }
    }
}

fn set(bookmark: &mut Value, request: &Request) {
    let sent: Map<String, Value> = request.body_json().unwrap();
    bookmark.as_object_mut().unwrap().extend(sent);
}
