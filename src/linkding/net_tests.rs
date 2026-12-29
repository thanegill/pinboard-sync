use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::*;
use crate::bookmark::{BookmarkStore, WriteMode};
use crate::log_context::naming_destination;
use crate::test_support::stored_at;

fn client(server: &MockServer) -> LinkdingClient {
    client_with(server, LinkdingAccount::default())
}

fn client_with(server: &MockServer, account: LinkdingAccount) -> LinkdingClient {
    let account = LinkdingAccount {
        url: format!("{}/links", server.uri()),
        token: Some("SECRET".into()),
        ..account
    };
    LinkdingClient::reusing_connections(&account)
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

    let client = LinkdingClient::new(&account, &LinkdingDefaults::default()).unwrap();
    client.counts().await.unwrap();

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
        error.starts_with("parsing bookmark 7: ") && !error.contains("SECRET"),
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
        (ResponseTemplate::new(403), "so check the token"),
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

/// Stores what is posted, as linkding does for a URL it doesn't hold.
async fn accept_writes(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/links/api/bookmarks/"))
        .and(header("Authorization", "Token SECRET"))
        .respond_with(|request: &Request| {
            let body: Value = request.body_json().unwrap();
            ResponseTemplate::new(201).set_body_json(body)
        })
        .mount(server)
        .await;
}

/// Every POST's query and body, in order.
async fn writes(server: &MockServer) -> Vec<(String, Value)> {
    let requests = server.received_requests().await.unwrap();
    requests
        .iter()
        .filter(|request| request.method == wiremock::http::Method::POST)
        .map(|request| {
            let query = request.url.query().unwrap_or_default().to_owned();
            (query, request.body_json().unwrap())
        })
        .collect()
}

/// A write to a URL linkding holds would replace that bookmark's title, notes and tags.
#[tokio::test]
async fn an_add_never_writes_over_a_bookmark_linkding_holds() {
    let server = MockServer::start().await;
    let held = [
        "https://example.com/exact",
        "https://EXAMPLE.com/case",
        "https://example.com/slash/",
        "https://example.com/query?b=2&a=1",
        "https://example.com/spaced?q=a+b",
        "https://example.com/params/;x",
        "https://example.com/été",
    ];
    for listing in Listing::ALL {
        let is_archived = listing == Listing::Archived;
        let results: Vec<Value> = held
            .iter()
            .enumerate()
            .map(|(id, url)| {
                let mut stored = bookmark(id, is_archived);
                let place = if is_archived { "/archived" } else { "" };
                stored["url"] = json!(url.replacen(".com", &format!(".com{place}"), 1));
                stored
            })
            .collect();
        Mock::given(method("GET"))
            .and(path(format!("/links/{}", listing.path())))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"count": held.len(), "results": results})),
            )
            .expect(2)
            .mount(&server)
            .await;
    }
    accept_writes(&server).await;
    let client = client(&server);

    for place in ["", "/archived"] {
        for url in [
            "/exact",
            "/case/",
            "/slash",
            "/query?a=1&b=2",
            "/spaced/?q=a%20b",
            "/params;x",
            "/%C3%A9t%C3%A9",
        ] {
            let url = format!("https://example.com{place}{url}");
            let outcome = client.add(&stored_at(&url)).await.unwrap();
            assert_eq!(outcome, AddOutcome::AlreadyExists, "{url}");
        }
    }
    assert_eq!(writes(&server).await, []);

    for url in ["http://example.com/exact", "https://example.com/exact#part"] {
        let outcome = client.add(&stored_at(url)).await.unwrap();
        assert_eq!(outcome, AddOutcome::Written, "{url}");
        let outcome = client.add(&stored_at(url)).await.unwrap();
        assert_eq!(outcome, AddOutcome::AlreadyExists, "{url} again");
    }
    assert_eq!(writes(&server).await.len(), 2);
}

#[tokio::test]
async fn an_add_sends_every_field_as_the_entry_asks() {
    let new = Bookmark {
        url: Url::parse("https://example.com/new").unwrap(),
        title: "t".repeat(600),
        note: "HN Link: x\n\n<blockquote>one\n\ntwo</blockquote>".into(),
        tags: ["b".to_owned(), "a".to_owned()].into_iter().collect(),
        timestamp: parse_rfc3339("2015-06-07T10:09:10+02:00"),
        public: true,
        read_later: true,
    };
    let title = format!("{}…", "t".repeat(511));
    let description = LinkdingAccount {
        note_field: Some(NoteField::Description),
        quote_style: Some(QuoteStyle::Html),
        page_copies: Some(true),
        ..LinkdingAccount::default()
    };
    for (account, notes, described, query) in [
        (
            LinkdingAccount::default(),
            "HN Link: x\n\n> one\n>\n> two",
            "",
            "disable_scraping=true&disable_html_snapshot=true",
        ),
        (description, "", new.note.as_str(), "disable_scraping=true"),
    ] {
        let server = MockServer::start().await;
        serve(&server, |_, _| [vec![], vec![]]).await;
        accept_writes(&server).await;

        let outcome = client_with(&server, account).add(&new).await.unwrap();

        assert_eq!(outcome, AddOutcome::Written);
        let sent = json!({
            "url": "https://example.com/new",
            "title": title,
            "notes": notes,
            "description": described,
            "tag_names": ["b", "a"],
            "unread": true,
            "shared": true,
            "date_added": "2015-06-07T08:09:10Z",
        });
        assert_eq!(writes(&server).await, [(query.to_owned(), sent)]);
    }
}

/// The number of GETs so far.
async fn reads(server: &MockServer) -> usize {
    let requests = server.received_requests().await.unwrap();
    let gets = requests
        .iter()
        .filter(|request| request.method == wiremock::http::Method::GET);
    gets.count()
}

#[tokio::test]
async fn linkding_is_read_again_once_and_only_before_a_write() {
    let server = MockServer::start().await;
    serve(&server, |_, _| [vec![1], vec![]]).await;
    accept_writes(&server).await;
    let store = crate::destination::DestinationClient::Linkding(client(&server));
    let drafts = ["https://example.com/a", "https://example.com/b"].map(|url| {
        crate::source::BookmarkDraft {
            bookmark: stored_at(url),
            dedup_key: url.into(),
        }
    });

    for (drafts, mode) in [(&[][..], WriteMode::Live), (&drafts, WriteMode::DryRun)] {
        let write = crate::sync::write_drafts(&store, drafts, mode);
        let tally = naming_destination("linkding", write).await;
        assert_eq!((tally.written, tally.failed), (0, 0));
    }
    assert_eq!(reads(&server).await, 0);

    let [first, second] = &drafts;
    naming_destination("linkding", store.add(&first.bookmark))
        .await
        .unwrap();
    let once = reads(&server).await;
    assert_ne!(once, 0);
    naming_destination("linkding", store.add(&second.bookmark))
        .await
        .unwrap();
    assert_eq!(reads(&server).await, once);
    assert_eq!(writes(&server).await.len(), 2);
}

#[tokio::test]
async fn nothing_is_written_when_linkding_cannot_be_read_first() {
    let server = MockServer::start().await;
    accept_writes(&server).await;
    let client = client(&server);

    for attempt in 1..=2 {
        let error = client.add(&stored_at("https://example.com/new")).await;
        assert_eq!(reads(&server).await, attempt, "each write reads first");
        let error = error.unwrap_err().to_string();
        assert_eq!(error, "checking what linkding holds before writing");
    }

    assert_eq!(writes(&server).await, []);
}

/// A write over it could go unnoticed.
#[tokio::test]
async fn nothing_is_written_beside_a_bookmark_whose_url_cannot_be_read() {
    for url in [Value::Null, json!(7)] {
        let server = MockServer::start().await;
        let mut unreadable = bookmark(7, false);
        unreadable["url"] = url;
        Mock::given(method("GET"))
            .and(path("/links/api/bookmarks/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"count": 1, "results": [unreadable]})),
            )
            .mount(&server)
            .await;
        serve(&server, |_, _| [vec![], vec![]]).await;
        accept_writes(&server).await;

        let add = client(&server)
            .add(&stored_at("https://example.com/new"))
            .await;

        let error = format!("{:#}", anyhow::Error::from(add.unwrap_err()));
        assert!(
            error.ends_with("bookmark 7 has no readable `url`"),
            "{error}"
        );
        assert_eq!(writes(&server).await, []);
    }
}

/// `sync` tries such a write again, perhaps after the bookmark was edited.
#[tokio::test]
async fn a_failed_write_that_was_stored_is_not_written_over() {
    let server = MockServer::start().await;
    let posted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let is_stored = std::sync::Arc::clone(&posted);
    serve(&server, move |_, _| {
        let stored = is_stored.load(Ordering::Relaxed);
        [if stored { vec![1] } else { vec![] }, vec![]]
    })
    .await;
    Mock::given(method("POST"))
        .respond_with(move |_: &Request| {
            posted.store(true, Ordering::Relaxed);
            ResponseTemplate::new(201).set_body_string("<p>Cut off")
        })
        .expect(1)
        .mount(&server)
        .await;
    let client = client(&server);
    let new = stored_at("https://example.com/1");

    let error = client.add(&new).await.unwrap_err();
    assert!(matches!(error, AddError::Service(_)), "{error:?}");
    assert_eq!(client.add(&new).await.unwrap(), AddOutcome::AlreadyExists);
}

#[tokio::test]
async fn an_add_tells_a_refused_bookmark_from_a_failing_linkding() {
    for (status, is_refusal) in [
        (400, true),
        (302, false),
        (401, false),
        (403, true),
        (404, false),
        (429, false),
        (500, false),
    ] {
        let server = MockServer::start().await;
        serve(&server, |_, _| [vec![], vec![]]).await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let new = stored_at("https://example.com/new");
        let client = client(&server);
        let (added, _) = crate::http::recording_waits(client.add(&new)).await;
        let error = added.unwrap_err();
        assert_eq!(
            matches!(error, AddError::Refused(_) | AddError::RefusedForNow(_)),
            is_refusal,
            "{status}"
        );
        assert_eq!(
            matches!(error, AddError::RefusedForNow(_)),
            status == 403,
            "{status}"
        );
        assert_eq!(
            error.to_string().contains("check the token"),
            status == 401,
            "{error}"
        );
    }
}

#[tokio::test]
async fn only_a_cut_title_or_tag_is_warned_about() {
    let server = MockServer::start().await;
    serve(&server, |_, _| [vec![], vec![]]).await;
    accept_writes(&server).await;
    let client = client(&server);
    let tag = "é".repeat(64);
    let tag_warning = format!(
        "WARN tag `{tag}é` of https://example.com/cut cut to linkding's 64 characters: `{tag}`"
    );
    for (url, over, warned) in [
        ("https://example.com/fits", 0, vec![]),
        (
            "https://example.com/cut",
            1,
            vec![
                "WARN title of https://example.com/cut cut to linkding's 512 characters",
                &tag_warning,
            ],
        ),
    ] {
        let new = Bookmark {
            title: "t".repeat(512 + over),
            tags: ["é".repeat(64 + over)].into_iter().collect(),
            ..stored_at(url)
        };
        let (added, logs) = crate::test_support::capturing_logs(client.add(&new)).await;
        added.unwrap();
        assert_eq!(crate::test_support::warnings(&logs), warned);
        let (_, sent) = writes(&server).await.pop().unwrap();
        assert_eq!(sent["tag_names"], json!([tag]));
    }
}

/// linkding may have stored the first attempt, whose bookmark the second then rewrites.
#[tokio::test]
async fn a_write_whose_answer_is_lost_is_sent_again() {
    let server = MockServer::start().await;
    serve(&server, |_, _| [vec![], vec![]]).await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(502))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    accept_writes(&server).await;
    let undated = Bookmark {
        timestamp: None,
        ..stored_at("https://example.com/new")
    };

    let client = client(&server);
    let (outcome, waits) = crate::http::recording_waits(client.add(&undated)).await;

    assert_eq!(outcome.unwrap(), AddOutcome::Written);
    assert_eq!(waits.len(), 1);
    let writes = writes(&server).await;
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0], writes[1], "a new date would read as another's");
}

#[tokio::test]
async fn a_bookmark_replaced_since_the_check_is_reported() {
    let new = Bookmark {
        timestamp: parse_rfc3339("2020-01-02T03:04:05Z"),
        ..stored_at("https://example.com/new")
    };
    for (url, date_added) in [
        ("https://example.com/new", "2019-01-02T03:04:05Z"),
        ("https://example.com/new/", "2020-01-02T03:04:05Z"),
    ] {
        let server = MockServer::start().await;
        serve(&server, |_, _| [vec![], vec![]]).await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(201)
                    .set_body_json(json!({"url": url, "date_added": date_added})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server);

        let error = client.add(&new).await.unwrap_err();
        assert!(matches!(error, AddError::Refused(_)), "{error:?}");
        assert!(
            error.to_string().starts_with("linkding already held it"),
            "{error}"
        );

        let again = client.add(&new).await.unwrap();
        assert_eq!(again, AddOutcome::AlreadyExists);
    }
}

#[tokio::test]
async fn a_bookmark_whose_url_is_over_linkdings_limit_is_not_sent() {
    let at_length = |length: usize| {
        let start = "https://example.com/";
        stored_at(&format!("{start}{}", "u".repeat(length - start.len())))
    };
    let server = MockServer::start().await;
    serve(&server, |_, _| [vec![], vec![]]).await;
    accept_writes(&server).await;
    let client = client(&server);

    let error = client.add(&at_length(2049)).await.unwrap_err();
    assert!(matches!(error, AddError::Refused(_)), "{error:?}");
    let wanted = "its URL is over linkding's 2048 characters";
    assert_eq!(error.to_string(), wanted);
    assert_eq!(writes(&server).await, []);

    let outcome = client.add(&at_length(2048)).await.unwrap();
    assert_eq!(outcome, AddOutcome::Written);
}

#[tokio::test]
async fn a_refused_write_says_why_and_hides_the_token() {
    for (response, wanted) in [
        (
            ResponseTemplate::new(400).set_body_string(r#"{"url":["Enter a valid URL. SECRET"]}"#),
            "Enter a valid URL. [redacted]",
        ),
        (
            ResponseTemplate::new(401).set_body_string("Invalid token SECRET."),
            "so check the token: Invalid token [redacted].",
        ),
        (
            ResponseTemplate::new(302).insert_header("Location", "/login?SECRET"),
            "a redirect",
        ),
        (
            ResponseTemplate::new(500).set_body_string("broke on SECRET"),
            "500",
        ),
        (
            ResponseTemplate::new(201).set_body_json(json!({"url": {"SECRET": 1}})),
            "",
        ),
    ] {
        let server = MockServer::start().await;
        serve(&server, |_, _| [vec![], vec![]]).await;
        Mock::given(method("POST"))
            .respond_with(response)
            .mount(&server)
            .await;
        let client = client(&server);
        let new = stored_at("https://example.com/new");
        let (result, _) = crate::http::recording_waits(client.add(&new)).await;
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains(wanted), "{error}");
        assert!(!error.contains("SECRET"), "{error}");
    }
}
