use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::*;

fn client(server: &MockServer) -> LinkdingClient {
    LinkdingClient::new(&LinkdingAccount {
        url: format!("{}/links", server.uri()),
        token: Some("SECRET".into()),
        ..Default::default()
    })
    .unwrap()
}

fn bookmark(id: usize, archived: bool) -> Value {
    json!({
        "id": id,
        "url": format!("https://example.com/{id}"),
        "title": "Title",
        "description": "",
        "notes": "> quoted",
        "is_archived": archived,
        "unread": true,
        "shared": false,
        "tag_names": ["b", "a"],
        "date_added": "2020-01-02T03:04:05Z",
        "website_title": null,
    })
}

/// The ids of the active bookmarks, then of the archived ones.
type Held = [Vec<usize>; 2];

/// Answers both listings' pages from what is held at the nth request, for a page's offset.
struct Pages<F>(F, AtomicUsize);

impl<F: Fn(usize, usize) -> Held + Send + Sync> Respond for Pages<F> {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let number = |key: &str| {
            let value = request.url.query_pairs().find(|(k, _)| k == key).unwrap().1;
            value.parse::<usize>().unwrap()
        };
        let archived = request.url.path().ends_with(Listing::Archived.path());
        let held = (self.0)(self.1.fetch_add(1, Ordering::Relaxed), number("offset"));
        let ids = &held[usize::from(archived)];
        let results: Vec<Value> = ids
            .iter()
            .skip(number("offset"))
            .take(number("limit"))
            .map(|id| bookmark(*id, archived))
            .collect();
        ResponseTemplate::new(200).set_body_json(json!({
            "count": ids.len(),
            "next": "http://elsewhere.invalid/",
            "previous": null,
            "results": results,
        }))
    }
}

async fn serve(server: &MockServer, held: impl Fn(usize, usize) -> Held + Send + Sync + 'static) {
    Mock::given(method("GET"))
        .and(header("Authorization", "Token SECRET"))
        .and(query_param("sort", "added_asc"))
        .respond_with(Pages(held, AtomicUsize::new(0)))
        .mount(server)
        .await;
}

fn raw_ids(dump: &BackupDump, stream: &str) -> Vec<i64> {
    let pages = dump.raw.iter().filter(|page| page.stream == stream);
    pages
        .flat_map(|page| serde_json::from_str::<Vec<Value>>(&page.body).unwrap())
        .map(|bookmark| bookmark["id"].as_i64().unwrap())
        .collect()
}

#[tokio::test]
async fn a_dump_pages_through_both_listings() {
    let server = MockServer::start().await;
    serve(&server, |_, _| [(0..601).collect(), vec![900]]).await;
    let client = client(&server);

    let dump = client.dump().await.unwrap();

    assert_eq!(raw_ids(&dump, PRIMARY_STREAM), (0..601).collect::<Vec<_>>());
    assert_eq!(raw_ids(&dump, "archived"), [900]);
    assert!(
        dump.raw[0].body.contains("website_title"),
        "raw keeps the fields nothing reads"
    );
    let records = dump.records.unwrap();
    assert_eq!(records.len(), 602);
    assert_eq!(
        records.last().unwrap(),
        &ExportBookmark {
            url: "https://example.com/900".into(),
            title: "Title".into(),
            note: "> quoted".into(),
            tags: vec!["b".into(), "a".into()],
            timestamp: Some("2020-01-02T03:04:05Z".into()),
            public: false,
            read_later: true,
            archived: Some(true),
            dedup_key: None,
        }
    );
    assert_eq!(
        client.counts().await.unwrap(),
        Counts {
            active: 601,
            archived: 1
        }
    );
}

/// Unlike linkding's web server, this one would answer again on a connection, so that one
/// used twice always shows.
#[tokio::test]
async fn each_request_has_its_own_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let account = LinkdingAccount {
        url: format!("http://{}", listener.local_addr().unwrap()),
        token: Some("SECRET".into()),
        ..LinkdingAccount::default()
    };
    let connections = std::sync::Arc::new(AtomicUsize::new(0));
    let accepted = std::sync::Arc::clone(&connections);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            accepted.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(async move {
                const PAGE: &str = "{\"count\":0,\"results\":[]}";
                let mut request = [0; 4096];
                while stream.read(&mut request).await.is_ok_and(|read| read > 0) {
                    let length = PAGE.len();
                    let answer =
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n{PAGE}");
                    stream.write_all(answer.as_bytes()).await.unwrap();
                }
            });
        }
    });

    LinkdingClient::new(&account)
        .unwrap()
        .counts()
        .await
        .unwrap();

    assert_eq!(connections.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn an_account_with_no_bookmarks_still_gives_both_files() {
    let server = MockServer::start().await;
    serve(&server, |_, _| [vec![], vec![]]).await;

    let dump = client(&server).dump().await.unwrap();

    let streams: Vec<_> = dump.raw.iter().map(|page| page.stream).collect();
    assert_eq!(streams, [PRIMARY_STREAM, "archived"]);
    assert_eq!(dump.records.unwrap(), []);
}

/// One change, after each request in turn, must not hide a bookmark that was there all along.
#[tokio::test]
async fn a_change_during_the_read_hides_no_other_bookmark() {
    type Change = fn(&mut Held);
    let changes: [(&str, Change); 7] = [
        ("delete", |[active, _]| {
            active.remove(0);
        }),
        ("delete and add", |[active, _]| {
            active.remove(0);
            active.push(1000);
        }),
        ("delete and move ahead", |[active, _]| {
            active.remove(0);
            let moved = active.remove(300);
            active.insert(0, moved);
        }),
        ("delete, move ahead and add", |[active, _]| {
            active.remove(0);
            let moved = active.remove(300);
            active.insert(0, moved);
            active.push(1000);
        }),
        ("unarchive", |[active, archived]| {
            active.insert(0, archived.remove(0));
        }),
        ("unarchive and delete", |[active, archived]| {
            active.remove(0);
            active.insert(0, archived.remove(0));
        }),
        ("archive and unarchive", |[active, archived]| {
            archived.push(active.remove(0));
            active.push(archived.remove(0));
        }),
    ];
    for (name, change) in changes {
        for changed_at in 1..10 {
            let before: Held = [(0..400).collect(), vec![900, 901]];
            let mut after = before.clone();
            change(&mut after);
            let kept: Vec<usize> = after
                .concat()
                .into_iter()
                .filter(|id| before.concat().contains(id))
                .collect();
            let server = MockServer::start().await;
            serve(&server, move |request, _| {
                if request < changed_at {
                    before.clone()
                } else {
                    after.clone()
                }
            })
            .await;

            let dump = client(&server).dump().await.unwrap();

            let read = [PRIMARY_STREAM, ARCHIVED_STREAM].map(|stream| raw_ids(&dump, stream));
            let read = read.concat();
            for id in kept {
                assert!(
                    read.contains(&i64::try_from(id).unwrap()),
                    "{name} at request {changed_at} lost {id}"
                );
            }
        }
    }
}

/// Bookmarks sharing a date can trade places between the same two pages in every read, so
/// that reads agree on missing one.
#[tokio::test]
async fn bookmarks_whose_order_varies_by_page_are_read_whole() {
    let server = MockServer::start().await;
    serve(&server, |_, offset| {
        let mut ids: Vec<usize> = (0..400).collect();
        if offset > 0 {
            ids.swap(0, 300);
        }
        [ids, vec![]]
    })
    .await;

    let dump = client(&server).dump().await.unwrap();

    assert_eq!(raw_ids(&dump, PRIMARY_STREAM), (0..400).collect::<Vec<_>>());
}

#[tokio::test]
async fn an_account_that_never_holds_still_fails_the_dump() {
    let server = MockServer::start().await;
    serve(&server, |request, _| [(0..=request).collect(), vec![]]).await;

    let error = client(&server).dump().await.err().expect("no snapshot");

    assert!(error.into_anyhow().to_string().contains("kept changing"));
}

/// The raw half is worth most when linkding's fields change.
#[tokio::test]
async fn an_unknown_shape_costs_only_the_normalized_half() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/links/api/bookmarks/"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"count": 1, "results": [{"id": 7, "unread": "SECRET"}]})),
        )
        .mount(&server)
        .await;
    serve(&server, |_, _| [vec![], vec![]]).await;

    let dump = client(&server).dump().await.unwrap();

    assert_eq!(raw_ids(&dump, PRIMARY_STREAM), [7]);
    let error = format!("{:#}", dump.records.unwrap_err());
    assert!(
        error.starts_with("parsing linkding bookmark 7: ") && !error.contains("SECRET"),
        "{error}"
    );
}

#[tokio::test]
async fn a_failure_says_what_to_check_and_hides_the_token() {
    for (response, wanted) in [
        (
            ResponseTemplate::new(401).set_body_string("Invalid token SECRET."),
            "so check the token: Invalid token [redacted].",
        ),
        (ResponseTemplate::new(404), "so check `url`"),
        (
            ResponseTemplate::new(302).insert_header("Location", "/login?SECRET"),
            "a redirect; set `url` to the address it leads to",
        ),
        (
            ResponseTemplate::new(200).set_body_string("<p>Sign in, SECRET</p>"),
            "something other than bookmarks",
        ),
        (
            ResponseTemplate::new(200).set_body_json("SECRET"),
            "something other than bookmarks",
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let error = format!("{:#}", client(&server).counts().await.unwrap_err());
        assert!(error.contains(wanted), "{error}");
        assert!(!error.contains("SECRET"), "{error}");
    }
}
