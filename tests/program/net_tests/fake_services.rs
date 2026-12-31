//! Pinboard, Reddit, GitHub and Hacker News behind a proxy that ends the TLS itself, with
//! a certificate made for the test. The program reaches them by `HTTPS_PROXY` and trusts
//! that certificate by `SSL_CERT_FILE`, besides those in the system's folders.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use openssl::asn1::Asn1Time;
use openssl::ec::{EcGroup, EcKey};
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::{PKey, Private};
use openssl::ssl::{SslAcceptor, SslMethod};
use openssl::x509::extension::{BasicConstraints, SubjectAlternativeName};
use openssl::x509::{X509, X509Builder, X509NameBuilder};
use serde_json::{Value, json};
use url::Url;

use crate::support::{Program, SECRET, Scratch};

const PINBOARD: &str = "api.pinboard.in";
const REDDIT: &str = "old.reddit.com";
const GITHUB: &str = "api.github.com";
const HACKER_NEWS: &str = "news.ycombinator.com";
const ALGOLIA: &str = "hn.algolia.com";
const HOSTS: [&str; 5] = [PINBOARD, REDDIT, GITHUB, HACKER_NEWS, ALGOLIA];

/// What the services hold and were asked.
#[derive(Default)]
struct State {
    pinboard: Vec<Value>,
    /// Each request, as `api.github.com/user/starred`.
    requests: Vec<String>,
    /// What the proxy was asked for besides [`HOSTS`].
    refused: Vec<String>,
    is_closing: bool,
}

pub struct FakeServices {
    state: Arc<Mutex<State>>,
    address: SocketAddr,
    certificate: Vec<u8>,
    accepting: Option<JoinHandle<()>>,
}

impl FakeServices {
    pub fn start() -> Self {
        let (certificate, key) = certificate();
        let mut tls = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).unwrap();
        tls.set_certificate(&certificate).unwrap();
        tls.set_private_key(&key).unwrap();
        let tls = Arc::new(tls.build());

        let state = Arc::new(Mutex::new(State::default()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let answering = Arc::clone(&state);
        let accepting = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if answering.lock().unwrap().is_closing {
                    return;
                }
                let (tls, state) = (Arc::clone(&tls), Arc::clone(&answering));
                std::thread::spawn(move || serve(stream.unwrap(), &tls, &state));
            }
        });
        Self {
            state,
            address,
            certificate: certificate.to_pem().unwrap(),
            accepting: Some(accepting),
        }
    }

    /// `program`, run in `scratch`, reaching these services and trusting their certificate.
    pub fn reached_by(&self, program: Program, scratch: &Scratch) -> Program {
        scratch.write("trusted.pem", &self.certificate);
        program
            .env("HTTPS_PROXY", format!("http://{}", self.address))
            .env("SSL_CERT_FILE", scratch.path("trusted.pem"))
    }

    pub fn hold_on_pinboard(&self, url: &str, tags: &str) {
        self.state.lock().unwrap().pinboard.push(json!({
            "href": url,
            "description": "Title",
            "extended": "",
            "tags": tags,
            "time": "2020-01-01T00:00:00Z",
            "shared": "no",
            "toread": "no",
        }));
    }

    pub fn urls_on_pinboard(&self) -> Vec<String> {
        let state = self.state.lock().unwrap();
        let urls = state.pinboard.iter().map(|held| held["href"].as_str());
        urls.map(|url| url.unwrap().to_owned()).collect()
    }

    /// The requests since the last call.
    pub fn take_requests(&self) -> Vec<String> {
        std::mem::take(&mut self.state.lock().unwrap().requests)
    }
}

impl Drop for FakeServices {
    fn drop(&mut self) {
        self.state.lock().unwrap().is_closing = true;
        TcpStream::connect(self.address).unwrap();
        self.accepting.take().unwrap().join().unwrap();
        if !std::thread::panicking() {
            let refused = &self.state.lock().unwrap().refused;
            assert!(refused.is_empty(), "the program also asked for {refused:?}");
        }
    }
}

/// A certificate for [`HOSTS`], which vouches for itself.
fn certificate() -> (X509, PKey<Private>) {
    let curve = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
    let key = PKey::from_ec_key(EcKey::generate(&curve).unwrap()).unwrap();
    let mut name = X509NameBuilder::new().unwrap();
    name.append_entry_by_text("CN", "made for a test").unwrap();
    let name = name.build();
    let mut certificate = X509Builder::new().unwrap();
    certificate.set_version(2).unwrap();
    certificate.set_subject_name(&name).unwrap();
    certificate.set_issuer_name(&name).unwrap();
    certificate.set_pubkey(&key).unwrap();
    let (yesterday, tomorrow) = {
        let now = time_now();
        let at = |seconds| Asn1Time::from_unix(seconds).unwrap();
        (at(now - 86_400), at(now + 86_400))
    };
    certificate.set_not_before(&yesterday).unwrap();
    certificate.set_not_after(&tomorrow).unwrap();
    let is_authority = BasicConstraints::new().critical().ca().build().unwrap();
    certificate.append_extension(is_authority).unwrap();
    let mut names = SubjectAlternativeName::new();
    for host in HOSTS {
        names.dns(host);
    }
    let names = names
        .build(&certificate.x509v3_context(None, None))
        .unwrap();
    certificate.append_extension(names).unwrap();
    certificate.sign(&key, MessageDigest::sha256()).unwrap();
    (certificate.build(), key)
}

fn time_now() -> i64 {
    let since_1970 = std::time::UNIX_EPOCH.elapsed().unwrap();
    since_1970.as_secs().try_into().unwrap()
}

/// The first line and the headers of a request, none of which here has a body, or `None`
/// once the other side is done.
fn read_head(connection: &mut impl BufRead) -> Option<String> {
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if connection.read_line(&mut head).unwrap_or(0) == 0 {
            return None;
        }
    }
    Some(head)
}

/// Serve one connection to the proxy, until the program ends it.
fn serve(mut stream: TcpStream, tls: &SslAcceptor, state: &Mutex<State>) {
    let mut unbuffered = BufReader::with_capacity(1, (&mut stream).take(4096));
    let Some(head) = read_head(&mut unbuffered) else {
        return;
    };
    let target = head.split(' ').nth(1).unwrap_or_default();
    let host = HOSTS
        .into_iter()
        .find(|host| head.starts_with("CONNECT ") && target.strip_suffix(":443") == Some(host));
    let Some(host) = host else {
        state.lock().unwrap().refused.push(target.to_owned());
        write!(stream, "HTTP/1.1 403 Forbidden\r\n\r\n").unwrap();
        return;
    };
    write!(stream, "HTTP/1.1 200 OK\r\n\r\n").unwrap();
    let mut connection = BufReader::new(tls.accept(stream).unwrap());
    while let Some(head) = read_head(&mut connection) {
        let (status, kind, body) = state.lock().unwrap().answer(host, &head);
        let length = body.len();
        let answer = format!(
            "HTTP/1.1 {status} Any\r\ncontent-type: {kind}\r\ncontent-length: {length}\r\n\r\n{body}"
        );
        connection.get_mut().write_all(answer.as_bytes()).unwrap();
    }
}

type Answer = (u16, &'static str, String);

fn json_answer(status: u16, body: &Value) -> Answer {
    (status, "application/json", body.to_string())
}

impl State {
    fn answer(&mut self, host: &str, head: &str) -> Answer {
        let path_and_query = head.split(' ').nth(1).unwrap();
        let url = Url::parse(&format!("https://{host}{path_and_query}")).unwrap();
        self.requests.push(format!("{host}{}", url.path()));
        let has_header = |name: &str, value: &str| {
            let mut headers = head.lines().filter_map(|line| line.split_once(": "));
            headers.any(|(held, sent)| held.eq_ignore_ascii_case(name) && sent.contains(value))
        };
        let query = |name: &str| {
            let mut pairs = url.query_pairs();
            pairs.find_map(|(key, value)| (key == name).then(|| value.into_owned()))
        };
        // Quoting what was sent, which must not reach the program's output.
        let refusal = json_answer(403, &json!({ "message": format!("refused: {head}") }));
        match host {
            PINBOARD if query("auth_token") == Some(format!("user:{SECRET}")) => {
                self.pinboard_answer(url.path(), query)
            }
            REDDIT if has_header("cookie", &format!("reddit_session={SECRET}")) => {
                match url.path() {
                    "/user/someone/saved.json" | "/api/info.json" => {
                        json_answer(200, &reddit_listing())
                    }
                    _ => json_answer(404, &json!({})),
                }
            }
            GITHUB if has_header("authorization", &format!("Bearer {SECRET}")) => {
                match url.path() {
                    "/user/starred" => json_answer(
                        200,
                        &json!([{ "starred_at": "2024-01-01T00:00:00Z", "repo": github_repo() }]),
                    ),
                    "/gists/starred" => json_answer(200, &json!([])),
                    "/repos/Owner/Repo" => json_answer(200, &github_repo()),
                    _ => json_answer(404, &json!({})),
                }
            }
            HACKER_NEWS => {
                let row = match query("comments") {
                    None => r#"<tr class="athing" id="42"><td>x</td></tr>"#,
                    Some(_) => "",
                };
                let page = format!(r#"<html op="favorites"><table>{row}</table></html>"#);
                (200, "text/html", page)
            }
            ALGOLIA => json_answer(200, &json!({ "hits": [algolia_hit()] })),
            _ => refusal,
        }
    }

    fn pinboard_answer(&mut self, path: &str, query: impl Fn(&str) -> Option<String>) -> Answer {
        let done = json_answer(200, &json!({ "result_code": "done" }));
        match path {
            "/v1/posts/all" => json_answer(200, &json!(self.pinboard)),
            "/v1/posts/add" => {
                let url = query("url").unwrap();
                let is_there = self.pinboard.iter().any(|held| held["href"] == *url);
                if is_there && query("replace").as_deref() == Some("no") {
                    return json_answer(200, &json!({ "result_code": "item already exists" }));
                }
                self.pinboard.retain(|held| held["href"] != *url);
                let text = |name: &str| query(name).unwrap_or_default();
                self.pinboard.push(json!({
                    "href": url,
                    "description": text("description"),
                    "extended": text("extended"),
                    "tags": text("tags"),
                    "time": query("dt").unwrap_or_else(|| "2024-01-01T00:00:00Z".to_owned()),
                    "shared": text("shared"),
                    "toread": text("toread"),
                }));
                done
            }
            "/v1/posts/delete" => {
                let url = query("url").unwrap();
                self.pinboard.retain(|held| held["href"] != *url);
                done
            }
            _ => json_answer(404, &json!({})),
        }
    }
}

fn reddit_listing() -> Value {
    let post = json!({
        "name": "t3_abc",
        "subreddit": "rust",
        "permalink": "/r/rust/comments/abc/post/",
        "title": "A post",
        "author": "someone-else",
        "url": "https://old.reddit.com/r/rust/comments/abc/post/",
        "is_self": true,
        "created_utc": 1_700_000_000.0,
    });
    json!({ "data": { "after": null, "children": [{ "kind": "t3", "data": post }] } })
}

fn github_repo() -> Value {
    json!({
        "full_name": "Owner/Repo",
        "html_url": "https://github.com/Owner/Repo",
        "description": "A repo",
        "language": "Rust",
    })
}

fn algolia_hit() -> Value {
    json!({
        "objectID": "42",
        "title": "A story",
        "url": "https://article.example/",
        "author": "someone-else",
        "_tags": ["story"],
        "created_at_i": 1_700_000_000,
    })
}
