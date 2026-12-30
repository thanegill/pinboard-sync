//! A linkding that keeps what it is sent, for the tests of `cleanup`.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::{url_identity, LinkdingClient};
use crate::config::LinkdingAccount;
use crate::destination::DestinationClient;

pub type Change = Box<dyn FnOnce(&mut Held) + Send>;

/// The bookmarks a fake linkding holds, and what it was asked to change.
#[derive(Default)]
pub struct Held {
    pub bookmarks: Vec<Value>,
    pub with_page_copies: HashSet<i64>,
    /// The bookmarks whose page copy it has yet to finish, each as it was when that began.
    pub pending_copies: Vec<Value>,
    /// Each PATCH and DELETE, as `PATCH 1 {"title":"x"}`.
    pub changes: Vec<String>,
    /// Each request since the run's own read of everything, as `GET 1/assets/`.
    pub requests: Vec<String>,
    /// Runs before the nth of `requests`, to change something behind the run's back.
    pub interloper: Option<(usize, Change)>,
    pub refuses_deletes: bool,
    /// The tags its auto-tagging adds to a bookmark on every write.
    pub auto_tags: Vec<&'static str>,
    pub faults: Vec<Fault>,
    /// Whether it says that it ignores the date of a new bookmark, if it says.
    pub ignores_dates: Option<bool>,
}

/// Requests it answers wrong, with a 502 unless told otherwise.
#[derive(Debug, Clone, Copy)]
pub struct Fault {
    /// The method, or empty for all.
    method: &'static str,
    /// What the path contains.
    path: &'static str,
    /// How many are left.
    times: usize,
    /// Whether each is carried out all the same.
    is_made: bool,
    /// Whether that leaves out the tags, which linkding saves last.
    is_halfway: bool,
    status: u16,
    /// The one of [`Held::requests`] it is for, if not for any.
    at: Option<usize>,
}

impl Fault {
    pub const fn unmade(method: &'static str, times: usize) -> Self {
        Self {
            method,
            path: "",
            times,
            is_made: false,
            is_halfway: false,
            status: 502,
            at: None,
        }
    }

    pub const fn lost(method: &'static str, times: usize) -> Self {
        Self {
            is_made: true,
            ..Self::unmade(method, times)
        }
    }

    /// Bookmarks saved without their tags.
    pub const fn halfway(times: usize) -> Self {
        Self {
            is_halfway: true,
            ..Self::lost("POST", times)
        }
    }

    /// One for the nth request alone.
    pub const fn at(at: usize, is_made: bool) -> Self {
        Self {
            is_made,
            at: Some(at),
            ..Self::unmade("", 1)
        }
    }

    /// Answers `status`, with a page of HTML.
    pub const fn answering(self, status: u16) -> Self {
        Self { status, ..self }
    }

    pub const fn on(self, path: &'static str) -> Self {
        Self { path, ..self }
    }

    fn strikes(&mut self, request: &Request, index: usize) -> bool {
        let strikes = self.times > 0
            && self.at.is_none_or(|at| at == index)
            && (self.method.is_empty() || request.method.as_str() == self.method)
            && request.url.path().contains(self.path);
        self.times -= usize::from(strikes);
        strikes
    }
}

pub fn json_answer(status: u16, body: &Value) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(body)
}

impl Held {
    /// The blocks of every note held.
    pub fn notes(&self) -> HashSet<String> {
        let notes = self
            .bookmarks
            .iter()
            .filter_map(|held| held["notes"].as_str());
        notes
            .flat_map(|note| note.split("\n\n"))
            .map(str::to_owned)
            .collect()
    }

    /// Begin a page copy of the bookmark `id`.
    pub fn begin_copy(&mut self, id: i64) {
        let bookmark = self.at(id).cloned();
        self.pending_copies.extend(bookmark);
    }

    /// End every page copy begun, which puts back all its bookmark held but the tags.
    pub fn end_copies(&mut self) {
        for begun in std::mem::take(&mut self.pending_copies) {
            let id = begun["id"].as_i64().unwrap();
            self.with_page_copies.insert(id);
            if let Some(held) = self.at(id) {
                let tags = held["tag_names"].take();
                *held = begun;
                held["tag_names"] = tags;
                held["date_modified"] = json!("2021-03-03T00:00:00Z");
            }
        }
    }

    pub fn at(&mut self, id: i64) -> Option<&mut Value> {
        self.bookmarks.iter_mut().find(|held| held["id"] == id)
    }

    fn answer(&mut self, request: &Request) -> ResponseTemplate {
        if request.method.as_str() == "OPTIONS" {
            let Some(ignores_dates) = self.ignores_dates else {
                return ResponseTemplate::new(405);
            };
            let date = json!({ "date_added": { "read_only": ignores_dates } });
            return json_answer(200, &json!({ "actions": { "POST": date } }));
        }
        let path = request.url.path().trim_start_matches("/api/bookmarks/");
        let is_for_all = request.method.as_str() == "GET"
            && matches!(path, "" | "archived/")
            && !request
                .url
                .query_pairs()
                .any(|(key, _)| key == "modified_since");
        let index = self.requests.len();
        if !is_for_all {
            if let Some((_, change)) = self.interloper.take_if(|(before, _)| *before == index) {
                change(self);
            }
            self.requests.push(format!("{} {path}", request.method));
        }
        let mut faults = self.faults.iter_mut();
        let fault = faults.find_map(|fault| fault.strikes(request, index).then_some(*fault));
        let Some(fault) = fault else {
            return self.carry_out(request);
        };
        if fault.is_made {
            self.carry_out(request);
        }
        if fault.is_halfway {
            self.bookmarks.last_mut().unwrap()["tag_names"] = json!([]);
        }
        ResponseTemplate::new(fault.status).set_body_string("<html>")
    }

    fn carry_out(&mut self, request: &Request) -> ResponseTemplate {
        let path = request.url.path().trim_start_matches("/api/bookmarks/");
        let mut parts = path.split('/').filter(|part| !part.is_empty());
        let first = parts.next();
        if first == Some("check") {
            let tags: Vec<_> = self
                .auto_tags
                .iter()
                .map(|tag| tag.to_lowercase())
                .collect();
            return json_answer(200, &json!({ "bookmark": null, "auto_tags": tags }));
        }
        if first.is_none() && request.method.as_str() == "POST" {
            return self.create(request);
        }
        let Some(id) = first.and_then(|part| part.parse::<i64>().ok()) else {
            return self.listing(request, first == Some("archived"));
        };
        if parts.next() == Some("assets") {
            let complete = self.with_page_copies.contains(&id).then_some("complete");
            let mut begun = self.pending_copies.iter();
            let pending = begun.any(|begun| begun["id"] == id).then_some("pending");
            let statuses = complete.into_iter().chain(pending);
            let assets: Vec<_> = statuses.map(|status| json!({ "status": status })).collect();
            return json_answer(200, &json!({ "count": assets.len(), "results": assets }));
        }
        let Some(at) = self.bookmarks.iter().position(|held| held["id"] == id) else {
            return ResponseTemplate::new(404);
        };
        match request.method.as_str() {
            "GET" => {}
            "PATCH" => {
                let sent: Map<String, Value> = request.body_json().unwrap();
                self.changes.push(format!("PATCH {id} {}", json!(sent)));
                let is_duplicate =
                    |held: &Value| held["id"] != id && Some(&held["url"]) == sent.get("url");
                if self.bookmarks.iter().any(is_duplicate) {
                    return json_answer(400, &json!({ "url": ["already exists"] }));
                }
                for (field, value) in sent {
                    self.bookmarks[at][field] = value;
                }
                for tag in &self.auto_tags {
                    let tags = self.bookmarks[at]["tag_names"].as_array_mut().unwrap();
                    if !tags.iter().any(|held| held == tag) {
                        tags.push(json!(tag));
                    }
                }
                self.bookmarks[at]["date_modified"] = json!("2021-01-01T00:00:00Z");
            }
            "DELETE" => {
                self.changes.push(format!("DELETE {id}"));
                if self.refuses_deletes {
                    return ResponseTemplate::new(403);
                }
                self.bookmarks.remove(at);
                return ResponseTemplate::new(204);
            }
            other => panic!("{other} {path}"),
        }
        json_answer(200, &self.bookmarks[at])
    }

    /// Store a new bookmark, or, as linkding does, replace what it can of the one it holds.
    fn create(&mut self, request: &Request) -> ResponseTemplate {
        let sent: Map<String, Value> = request.body_json().unwrap();
        let url = sent["url"].as_str().unwrap().to_owned();
        self.changes.push(format!("POST {url}"));
        let is_same =
            |held: &&mut Value| url_identity(held["url"].as_str().unwrap()) == url_identity(&url);
        if let Some(held) = self.bookmarks.iter_mut().find(is_same) {
            for (field, value) in sent {
                if !matches!(field.as_str(), "url" | "date_added") {
                    held[field] = value;
                }
            }
            return json_answer(201, held);
        }
        let mut created = json!({
            "id": self.bookmarks.len() + 1,
            "is_archived": false,
            "date_modified": "2021-01-01T00:00:00Z",
        });
        created.as_object_mut().unwrap().extend(sent);
        self.bookmarks.push(created.clone());
        json_answer(201, &created)
    }

    fn listing(&self, request: &Request, archived: bool) -> ResponseTemplate {
        assert_eq!(request.method.as_str(), "GET");
        let query = |key: &str| {
            let mut pairs = request.url.query_pairs();
            pairs.find(|(k, _)| k == key).map(|(_, value)| value)
        };
        let since = query("modified_since");
        let results: Vec<&Value> = self
            .bookmarks
            .iter()
            .filter(|held| held["is_archived"] == archived)
            .filter(|held| {
                let modified = held["date_modified"].as_str().unwrap();
                since.as_ref().is_none_or(|since| modified > since.as_ref())
            })
            .collect();
        json_answer(200, &json!({ "count": results.len(), "results": results }))
    }
}

pub fn held(id: i64, url: &str) -> Value {
    json!({
        "id": id,
        "url": url,
        "title": format!("title {id}"),
        "description": "",
        "notes": format!("note {id}"),
        "is_archived": false,
        "unread": false,
        "shared": false,
        "tag_names": [format!("tag{id}")],
        "date_added": format!("2020-01-0{id}T00:00:00Z"),
        "date_modified": "2020-06-01T00:00:00Z",
    })
}

pub fn with(mut bookmark: Value, fields: &Value) -> Value {
    for (field, value) in fields.as_object().unwrap() {
        bookmark[field] = value.clone();
    }
    bookmark
}

pub struct Fake {
    pub held: Arc<Mutex<Held>>,
    pub server: MockServer,
}

impl Fake {
    pub async fn new(held: Held) -> Self {
        let server = MockServer::start().await;
        let held = Arc::new(Mutex::new(held));
        let state = Arc::clone(&held);
        Mock::given(wiremock::matchers::any())
            .respond_with(move |request: &Request| state.lock().unwrap().answer(request))
            .mount(&server)
            .await;
        Self { held, server }
    }

    pub async fn holding(bookmarks: Vec<Value>) -> Self {
        Self::new(Held {
            bookmarks,
            ..Held::default()
        })
        .await
    }

    pub fn client(&self) -> DestinationClient {
        self.client_with(LinkdingAccount::default())
    }

    /// A client with `settings`, but this server's address and token.
    pub fn client_with(&self, settings: LinkdingAccount) -> DestinationClient {
        let account = LinkdingAccount {
            url: self.server.uri(),
            token: Some("SECRET".into()),
            ..settings
        };
        DestinationClient::Linkding(LinkdingClient::reusing_connections(&account))
    }

    pub fn fail(&self, fault: Fault) {
        self.held.lock().unwrap().faults.push(fault);
    }

    /// The bookmark `id`, as held now.
    pub fn bookmark(&self, id: i64) -> Value {
        let held = self.held.lock().unwrap();
        let bookmark = held.bookmarks.iter().find(|held| held["id"] == id);
        bookmark.unwrap().clone()
    }

    pub fn changes(&self) -> Vec<String> {
        self.held.lock().unwrap().changes.clone()
    }
}
