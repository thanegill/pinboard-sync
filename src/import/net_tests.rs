use serde_json::json;
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::config::{NoteField, NoteTarget};
use crate::linkding::fake::{Change, Fake, Fault, Held, held};
use crate::test_support::{
    capturing_logs, capturing_stdout, open_destination, stored_at, tag_list, warnings,
};
use crate::timefmt::from_unix;
use mapping::{Date, ImportSettings, Sharing, Unread};

const NEVER_CHANGES: &str = "an import never changes what is already there";
const ADVICE: &str = "run the same import again for the rest";

/// The linkding `fake`, holding nothing when the import read it.
fn read_empty(fake: &Fake) -> OpenDestination {
    OpenDestination {
        label: "linkding".into(),
        client: fake.client(),
        ..open_destination(&[])
    }
}

async fn import_into(
    fake: &Fake,
    bookmarks: &[Bookmark],
    mode: WriteMode,
) -> (Result<()>, Vec<String>) {
    import_mapped(fake, &ImportSettings::default(), bookmarks, mode).await
}

async fn import_mapped(
    fake: &Fake,
    settings: &ImportSettings,
    bookmarks: &[Bookmark],
    mode: WriteMode,
) -> (Result<()>, Vec<String>) {
    let mapping = Mapping::new(&[settings], NoteField::Notes).unwrap();
    let client = fake.client();
    let read = naming_destination("linkding", client.all()).await.unwrap();
    let to = OpenDestination {
        label: "linkding".into(),
        client,
        ..open_destination(&read)
    };
    let run = Box::pin(import(export(bookmarks), to, &mapping, mode));
    let (result, logs) = capturing_logs(async { crate::http::recording_waits(run).await.0 }).await;
    let said = format!("{result:?} {logs:?}");
    for never in ["SECRET", "api/bookmarks/?"] {
        assert!(!said.contains(never), "{said}");
    }
    (result, logs)
}

fn export(bookmarks: &[Bookmark]) -> Export {
    Export {
        label: "pinboard".into(),
        bookmarks: bookmarks.to_vec(),
        unreadable: 0,
    }
}

fn on_pinboard(number: i64) -> Bookmark {
    Bookmark {
        title: format!("title {number}"),
        note: "<blockquote>quoted</blockquote>\n\nmine".into(),
        tags: tag_list(&["tag"]),
        timestamp: from_unix(1_000_000_000 + number),
        ..stored_at(&format!("https://new.test/{number}"))
    }
}

/// The summary, whose numbers must add up to those read.
fn summary(logs: &[String]) -> &str {
    let mut lines = logs.iter();
    let summary = lines.find(|line| line.contains(": read ")).unwrap();
    let number_before = |what: &str| -> usize {
        let before = summary.split_once(what).unwrap().0;
        before.rsplit(' ').next().unwrap().parse().unwrap()
    };
    let done = if summary.contains(" to write") {
        " to write"
    } else {
        " written"
    };
    let parts = [done, " already there", " left out", " failed", " not tried"];
    let sum: usize = parts.map(number_before).iter().sum();
    assert_eq!(number_before(" from pinboard"), sum, "{summary}");
    summary
}

#[tokio::test]
async fn an_import_brings_every_field_and_a_second_one_finds_nothing_to_do() {
    let fake = Fake::holding(vec![held(1, "https://old.test/x")]).await;
    let bookmarks = [
        Bookmark {
            public: true,
            read_later: true,
            ..on_pinboard(1)
        },
        stored_at("https://OLD.test/x/"),
    ];

    let (result, logs) = import_into(&fake, &bookmarks, WriteMode::Live).await;
    result.unwrap();
    assert_eq!(fake.changes(), ["POST https://new.test/1"]);
    let stored = fake.bookmark(2);
    for (field, wanted) in [
        ("title", json!("title 1")),
        ("notes", json!("> quoted\n\nmine")),
        ("tag_names", json!(["tag"])),
        ("date_added", json!("2001-09-09T01:46:41Z")),
        ("shared", json!(true)),
        ("unread", json!(true)),
    ] {
        assert_eq!(stored[field], wanted, "{field}");
    }
    assert_eq!(fake.bookmark(1), held(1, "https://old.test/x"));
    assert_eq!(
        summary(&logs),
        "INFO linkding: read 2 from pinboard: 1 written, 1 already there (1 of them different), \
         0 left out as the same URL, 0 failed, 0 not tried; of the 1 written, 0 not shared for a \
         private tag"
    );

    let (result, logs) = import_into(&fake, &bookmarks[..1], WriteMode::Live).await;
    result.unwrap();
    assert_eq!(fake.changes().len(), 1);
    assert_eq!(logs.last().unwrap(), summary(&logs));
    assert!(!logs.iter().any(|line| line.contains(NEVER_CHANGES)));
    assert!(
        summary(&logs).contains("0 written, 1 already there (0 of them different)"),
        "{logs:?}"
    );
}

#[tokio::test]
async fn a_private_tag_keeps_a_bookmark_unshared_and_the_run_says_so() {
    let bookmark = Bookmark {
        public: true,
        tags: tag_list(&[".private", "tag"]),
        ..on_pinboard(1)
    };
    let fake = Fake::holding(Vec::new()).await;
    for mode in [WriteMode::DryRun, WriteMode::Live] {
        let (result, logs) = import_into(&fake, std::slice::from_ref(&bookmark), mode).await;
        result.unwrap();
        let named = "WARN linkding: https://new.test/1 is imported as not shared";
        assert!(logs.iter().any(|line| line.starts_with(named)), "{logs:?}");
        let done = if mode.is_dry_run() {
            "of the 1 to write"
        } else {
            "of the 1 written"
        };
        let wanted = format!("{done}, 1 not shared for a private tag");
        assert!(summary(&logs).ends_with(&wanted), "{logs:?}");
    }
    let stored = fake.bookmark(1);
    assert_eq!(stored["shared"], json!(false));
    assert_eq!(stored["tag_names"], json!([".private", "tag"]));
}

#[tokio::test]
async fn a_dry_run_writes_nothing_and_shows_the_notes_as_linkding_gets_them() {
    let fake = Fake::holding(Vec::new()).await;
    let ((result, logs), out) =
        capturing_stdout(import_into(&fake, &[on_pinboard(1)], WriteMode::DryRun)).await;
    result.unwrap();
    assert_eq!(fake.changes(), Vec::<String>::new());
    assert!(
        out.starts_with("linkding:\n[dry-run] https://new.test/1\n"),
        "{out}"
    );
    assert!(out.contains("notes: > quoted mine"), "{out}");
    assert!(out.ends_with("shared: no\n          unread: no\n"), "{out}");
    assert!(
        summary(&logs).contains("1 to write, 0 already there"),
        "{logs:?}"
    );
}

#[tokio::test]
async fn a_long_tag_is_imported_cut_and_named_unless_it_is_renamed() {
    let long = |end: &str| format!("{}{end}", "é".repeat(64));
    let bookmark = Bookmark {
        tags: tag_list(&[&long("a"), "fine", &long("b")]),
        ..on_pinboard(1)
    };
    let bookmarks = std::slice::from_ref(&bookmark);
    let cut_warnings: Vec<String> = ["a", "b"]
        .iter()
        .map(|end| {
            format!(
                "WARN linkding: tag `{}` of https://new.test/1 cut to linkding's 64 characters: \
                 `{}`",
                long(end),
                long("")
            )
        })
        .collect();
    let fake = Fake::holding(Vec::new()).await;

    let ((result, logs), out) =
        capturing_stdout(import_into(&fake, bookmarks, WriteMode::DryRun)).await;
    result.unwrap();
    assert_eq!(warnings(&logs), cut_warnings);
    assert!(
        out.contains(&long("")) && !out.contains(&long("a")),
        "{out}"
    );

    let (result, logs) = import_into(&fake, bookmarks, WriteMode::Live).await;
    result.unwrap();
    assert_eq!(warnings(&logs), cut_warnings);
    assert_eq!(fake.bookmark(1)["tag_names"], json!([long(""), "fine"]));

    let (result, logs) = import_into(&fake, bookmarks, WriteMode::DryRun).await;
    result.unwrap();
    let nothing = "0 to write, 1 already there (0 of them different)";
    assert!(summary(&logs).contains(nothing), "{logs:?}");
    assert_eq!(warnings(&logs), [""; 0]);

    let fake = Fake::holding(Vec::new()).await;
    let settings = ImportSettings {
        rename_tags: Some([(long("a"), "short".to_owned())].into()),
        drop_tags: Some(vec![long("b")]),
        ..ImportSettings::default()
    };
    let (result, logs) = import_mapped(&fake, &settings, bookmarks, WriteMode::Live).await;
    result.unwrap();
    assert_eq!(warnings(&logs), [""; 0]);
    assert_eq!(fake.bookmark(1)["tag_names"], json!(["short", "fine"]));
}

#[tokio::test]
async fn an_import_cut_short_by_an_outage_is_finished_by_the_next_without_doubles() {
    let fake = Fake::holding(Vec::new()).await;
    let bookmarks: Vec<_> = (1..=8).map(on_pinboard).collect();
    fake.fail(Fault::unmade("POST", 1000));
    let (result, logs) = import_into(&fake, &bookmarks, WriteMode::Live).await;
    let error = result.unwrap_err().to_string();
    assert_eq!(
        error,
        "linkding: 4 bookmark(s) failed to write, 4 more not written"
    );
    assert!(
        logs.iter().all(|line| !line.contains("--limit")),
        "{logs:?}"
    );
    assert!(logs.last().unwrap().contains(ADVICE), "{logs:?}");

    fake.held.lock().unwrap().faults.clear();
    let (result, _) = import_into(&fake, &bookmarks, WriteMode::Live).await;
    result.unwrap();
    assert_eq!(fake.held.lock().unwrap().bookmarks.len(), 8);
}

#[tokio::test]
async fn a_write_whose_answer_was_lost_is_not_made_twice() {
    let fake = Fake::holding(Vec::new()).await;
    fake.fail(Fault::lost("POST", 1));
    let (result, _) = import_into(&fake, &[on_pinboard(1), on_pinboard(2)], WriteMode::Live).await;
    result.unwrap();
    assert_eq!(fake.held.lock().unwrap().bookmarks.len(), 2);
}

#[tokio::test]
async fn a_mapping_decides_what_is_written_and_what_differs() {
    let fake = Fake::holding(Vec::new()).await;
    let settings = ImportSettings {
        note_field: Some(NoteTarget::Both),
        public: Some(Sharing::Never),
        toread: Some(Unread::Never),
        toread_tag: Some("later".into()),
        add_tags: Some(vec!["imported".into()]),
        date: Some(Date::Now),
        ..ImportSettings::default()
    };
    let bookmark = Bookmark {
        public: true,
        read_later: true,
        ..on_pinboard(1)
    };
    let bookmarks = std::slice::from_ref(&bookmark);
    let (result, _) = import_mapped(&fake, &settings, bookmarks, WriteMode::Live).await;
    result.unwrap();
    let stored = fake.bookmark(1);
    for (field, wanted) in [
        ("notes", json!("> quoted\n\nmine")),
        ("description", json!("> quoted\n\nmine")),
        ("tag_names", json!(["tag", "later", "imported"])),
        ("shared", json!(false)),
        ("unread", json!(false)),
    ] {
        assert_eq!(stored[field], wanted, "{field}");
    }
    assert!(stored["date_added"].as_str().unwrap() > "2025", "{stored}");

    let (_, logs) = import_mapped(&fake, &settings, bookmarks, WriteMode::Live).await;
    assert!(summary(&logs).contains("(0 of them different)"), "{logs:?}");

    let undated = Bookmark {
        timestamp: None,
        ..on_pinboard(2)
    };
    let (_, logs) = import_mapped(&fake, &settings, &[undated], WriteMode::DryRun).await;
    assert!(!logs.iter().any(|line| line.contains("has no date")));

    let (_, logs) = import_into(&fake, bookmarks, WriteMode::Live).await;
    let differs = "INFO linkding: https://new.test/1 is already there and left as it is, but \
                   differs in: date, public, unread";
    assert!(logs.iter().any(|line| line == differs), "{logs:?}");
    assert!(logs.iter().any(|line| line.contains(NEVER_CHANGES)));
    assert_eq!(fake.bookmark(1), stored);

    // A copy of the note in each field, and one has been changed since.
    fake.held.lock().unwrap().bookmarks[0]["description"] = json!("changed");
    let (_, logs) = import_mapped(&fake, &settings, bookmarks, WriteMode::Live).await;
    assert!(
        logs.iter()
            .any(|line| line.ends_with("but differs in: note")),
        "{logs:?}"
    );
}

#[tokio::test]
async fn sharing_what_is_private_on_pinboard_is_counted_and_marked() {
    let fake = Fake::holding(Vec::new()).await;
    let settings = ImportSettings {
        public: Some(Sharing::Always),
        ..ImportSettings::default()
    };
    let public = |number, public| Bookmark {
        public,
        ..on_pinboard(number)
    };
    let private_tag = Bookmark {
        tags: tag_list(&[".x"]),
        ..on_pinboard(4)
    };
    let bookmarks = [
        public(1, true),
        public(2, false),
        public(3, false),
        private_tag,
    ];
    for mode in [WriteMode::DryRun, WriteMode::Live] {
        let run = import_mapped(&fake, &settings, &bookmarks, mode);
        let ((result, logs), out) = capturing_stdout(run).await;
        result.unwrap();
        let before =
            "INFO linkding: 4 bookmark(s) to write, 3 public (2 of them private on Pinboard)";
        assert!(logs.iter().any(|line| line.starts_with(before)), "{logs:?}");
        let after = "1 not shared for a private tag, 2 shared though private on Pinboard";
        assert!(summary(&logs).ends_with(after), "{logs:?}");
        let mark = "shared: yes, though private on Pinboard";
        let marked: Vec<_> = out
            .split("[dry-run] ")
            .filter(|shown| shown.contains(mark))
            .map(|shown| shown.lines().next().unwrap())
            .collect();
        if mode.is_dry_run() {
            assert_eq!(marked, ["https://new.test/2", "https://new.test/3"]);
        } else {
            assert_eq!(out, "");
        }
    }
    let shared: Vec<_> = (1..=4)
        .map(|id| fake.bookmark(id)["shared"].clone())
        .collect();
    assert_eq!(shared, [true, true, true, false]);
}

/// linkding gone for good from any request on, or for that one alone, whether or not it did
/// what was asked: an import that says it is done is, and another finishes one that isn't.
#[tokio::test]
async fn an_import_interrupted_at_any_request_is_never_taken_for_done() {
    let bookmarks: Vec<_> = (1..=3).map(on_pinboard).collect();
    let mut interrupted = 0;
    for at in 0.. {
        let mut was_reached = false;
        for (fault, name) in [
            (Fault::unmade("", 1), "one not done"),
            (Fault::lost("", 1), "one done, its answer lost"),
            (Fault::unmade("", 1000), "an outage"),
        ] {
            let case = format!("{name}, at request {at}");
            let fake = Fake::holding(vec![held(1, "https://old.test/x")]).await;
            let strike: Change = Box::new(move |held| held.faults.push(fault));
            fake.held.lock().unwrap().interloper = Some((at, strike));
            let (result, logs) = import_into(&fake, &bookmarks, WriteMode::Live).await;
            summary(&logs);
            let count = fake.held.lock().unwrap().bookmarks.len();
            was_reached |= fake.held.lock().unwrap().requests.len() > at;
            assert!(result.is_err() || count == 4, "{case}: {count}, {logs:?}");
            interrupted += usize::from(result.is_err());
            let tried = fake.changes().len();

            fake.held.lock().unwrap().faults.clear();
            fake.held.lock().unwrap().interloper = None;
            let (result, _) = import_into(&fake, &bookmarks, WriteMode::Live).await;
            result.unwrap();
            assert_eq!(fake.changes().len() - tried, 4 - count, "{case}");
            assert_eq!(fake.held.lock().unwrap().bookmarks.len(), 4, "{case}");
        }
        if !was_reached {
            break;
        }
    }
    assert!(interrupted > 0);
}

/// Nothing is written without knowing what linkding holds by then.
#[tokio::test]
async fn an_import_that_cannot_read_linkding_again_writes_nothing() {
    let fake = Fake::holding(Vec::new()).await;
    fake.fail(Fault::unmade("GET", 1000));
    let bookmarks: Vec<_> = (1..=3).map(on_pinboard).collect();
    let mapping = Mapping::new(&[], NoteField::Notes).unwrap();
    let (from, to) = (export(&bookmarks), read_empty(&fake));
    let run = Box::pin(import(from, to, &mapping, WriteMode::Live));
    let (result, logs) = capturing_logs(async { crate::http::recording_waits(run).await.0 }).await;
    result.unwrap_err();
    assert!(summary(&logs).contains("0 written"), "{logs:?}");
    assert_eq!(fake.changes(), Vec::<String>::new());
}

#[tokio::test]
async fn a_token_refused_midway_fails_the_import() {
    let fake = Fake::holding(Vec::new()).await;
    fake.fail(Fault::unmade("POST", 1000).answering(401));
    let bookmarks: Vec<_> = (1..=6).map(on_pinboard).collect();
    let (result, logs) = import_into(&fake, &bookmarks, WriteMode::Live).await;
    result.unwrap_err();
    assert!(
        summary(&logs).contains("0 written, 0 already there"),
        "{logs:?}"
    );
    assert!(logs.last().unwrap().contains(ADVICE), "{logs:?}");
}

/// One saved before the first write is seen and left; one saved right before its own is
/// replaced, as linkding does, and the run says so and fails.
#[tokio::test]
async fn a_bookmark_saved_meanwhile_is_kept_or_named_as_replaced() {
    let is_post = |request: &String| request.starts_with("POST");
    let probe = Fake::holding(Vec::new()).await;
    let (result, _) = import_into(&probe, &[on_pinboard(1)], WriteMode::Live).await;
    result.unwrap();
    let first_post = probe.held.lock().unwrap().requests.iter().position(is_post);

    let saves: fn(&mut Held) = |now| now.bookmarks.push(held(1, "https://new.test/2/"));
    let fake = Fake::holding(Vec::new()).await;
    fake.held.lock().unwrap().interloper = Some((first_post.unwrap(), Box::new(saves)));
    let bookmarks = [on_pinboard(1), on_pinboard(2), on_pinboard(3)];
    let (result, logs) = import_into(&fake, &bookmarks, WriteMode::Live).await;
    result.unwrap_err();
    assert!(summary(&logs).contains("2 written"), "{logs:?}");
    let named = "ERROR linkding: adding bookmark https://new.test/2: linkding already held it";
    assert!(logs.iter().any(|line| line.starts_with(named)), "{logs:?}");

    // Read before it was saved, so that only the read ahead of the first write can tell.
    let fake = Fake::holding(Vec::new()).await;
    let to = read_empty(&fake);
    saves(&mut fake.held.lock().unwrap());
    let mapping = Mapping::new(&[], NoteField::Notes).unwrap();
    let run = Box::pin(import(export(&bookmarks), to, &mapping, WriteMode::Live));
    let (result, logs) = capturing_logs(run).await;
    result.unwrap();
    assert!(
        summary(&logs).contains("2 written, 1 already there (1 of them different)"),
        "{logs:?}"
    );
    let named = "INFO linkding: https://new.test/2 is already there and left as it is, but \
                 differs in: title, note, tags, date";
    assert!(logs.iter().any(|line| line.starts_with(named)), "{logs:?}");
    assert_eq!(fake.bookmark(1), held(1, "https://new.test/2/"));
}

/// linkding saves a bookmark before its tags, so a failure in between leaves one without.
#[tokio::test]
async fn a_bookmark_saved_without_its_tags_fails_and_then_shows_as_different() {
    let fake = Fake::holding(Vec::new()).await;
    let every_attempt_at_one = 5;
    fake.fail(Fault::halfway(every_attempt_at_one));
    let bookmarks = [on_pinboard(1), on_pinboard(2)];
    let (result, logs) = import_into(&fake, &bookmarks, WriteMode::Live).await;
    result.unwrap_err();
    assert!(
        summary(&logs).contains("1 written, 0 already there (0 of them different)"),
        "{logs:?}"
    );
    assert!(summary(&logs).contains("1 failed"), "{logs:?}");

    let (result, logs) = import_into(&fake, &bookmarks, WriteMode::Live).await;
    result.unwrap();
    let named = "INFO linkding: https://new.test/1 is already there and left as it is, but \
                 differs in: tags";
    assert!(logs.iter().any(|line| line == named), "{logs:?}");
}

#[tokio::test]
async fn a_bookmark_saved_meanwhile_that_cannot_be_compared_is_counted_as_such() {
    let unreadable: fn(&mut Held) = |now| now.faults.push(Fault::unmade("GET", 1000));
    let gone: fn(&mut Held) = |now| now.bookmarks.clear();
    for (change, wanted) in [
        (unreadable, "saved there during the run can't be compared"),
        (
            gone,
            "https://new.test/2 was saved there during the run, and is gone",
        ),
    ] {
        let fake = Fake::holding(Vec::new()).await;
        let to = read_empty(&fake);
        {
            let mut now = fake.held.lock().unwrap();
            now.bookmarks.push(held(1, "https://new.test/2"));
            let first_write = 0;
            now.interloper = Some((first_write, Box::new(change)));
        }
        let mapping = Mapping::new(&[], NoteField::Notes).unwrap();
        let bookmarks = [on_pinboard(1), on_pinboard(2)];
        let run = Box::pin(import(export(&bookmarks), to, &mapping, WriteMode::Live));
        let quick = async { crate::http::recording_waits(run).await.0 };
        let (result, logs) = capturing_logs(quick).await;
        result.unwrap();
        assert!(logs.iter().any(|line| line.contains(wanted)), "{logs:?}");
        let counts = "1 written, 1 already there (0 of them different, 1 not compared)";
        assert!(summary(&logs).contains(counts), "{logs:?}");
        assert!(logs.last().unwrap().contains(ADVICE), "{logs:?}");
    }
}

/// `sync` dates a bookmark when it writes it, so after one to both this can be every one.
#[tokio::test]
async fn those_that_differ_only_in_the_date_are_counted_and_not_named_each() {
    let fake = Fake::holding(Vec::new()).await;
    let bookmarks: Vec<_> = (1..=3).map(on_pinboard).collect();
    let (result, _) = import_into(&fake, &bookmarks, WriteMode::Live).await;
    result.unwrap();
    for stored in &mut fake.held.lock().unwrap().bookmarks {
        stored["date_added"] = json!("2026-01-01T00:00:00Z");
    }
    let (result, logs) = import_into(&fake, &bookmarks, WriteMode::Live).await;
    result.unwrap();
    let counted = "INFO linkding: 3 already there differ in the date alone, of what is \
                   compared, and are left as they are, such as https://new.test/1";
    assert!(logs.iter().any(|line| line == counted), "{logs:?}");
    let named = logs
        .iter()
        .filter(|line| line.contains(" differs in the date alone"));
    assert_eq!(named.clone().count(), 3, "{logs:?}");
    assert!(named.clone().all(|line| line.starts_with("DEBUG")));
    assert!(!logs.iter().any(|line| line.contains("but differs in")));
    assert!(
        summary(&logs).contains("3 already there (3 of them different)"),
        "{logs:?}"
    );
}

/// Of the two, one is refused.
#[tokio::test]
async fn the_summary_counts_as_unshared_only_what_was_written() {
    let fake = Fake::holding(Vec::new()).await;
    fake.fail(Fault::unmade("POST", 1).answering(400));
    let private = |number| Bookmark {
        public: true,
        tags: tag_list(&[".private"]),
        ..on_pinboard(number)
    };
    let (result, logs) = import_into(&fake, &[private(1), private(2)], WriteMode::Live).await;
    result.unwrap_err();
    let wanted = "of the 1 written, 1 not shared for a private tag";
    assert!(summary(&logs).ends_with(wanted), "{logs:?}");
}

#[tokio::test]
async fn awkward_bookmarks_are_imported_as_they_are_or_named() {
    let many: Vec<String> = (0..200).map(|number| format!("tag{number}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    let long_note = "long ".repeat(20_000);
    let long_url = format!("https://new.test/{}", "x".repeat(2048));
    let with_note = |number, note: &str| Bookmark {
        note: note.into(),
        ..on_pinboard(number)
    };
    let bookmarks = [
        Bookmark {
            title: String::new(),
            ..on_pinboard(1)
        },
        with_note(2, &long_note),
        with_note(3, "<b>bold</b> & **strong**\r\n\r\n> quoted\r\n"),
        Bookmark {
            title: "\u{65e5}\u{672c} \u{1f980}".into(),
            tags: tag_list(&["\u{65e5}\u{672c}", "\u{e9}t\u{e9}"]),
            ..with_note(4, "na\u{ef}ve")
        },
        Bookmark {
            tags: tag_list(&many),
            ..on_pinboard(5)
        },
        Bookmark {
            tags: tag_list(&["Rust", "rust", "RUST"]),
            ..on_pinboard(6)
        },
        Bookmark {
            timestamp: from_unix(4_000_000_000),
            ..on_pinboard(7)
        },
        Bookmark {
            timestamp: None,
            ..on_pinboard(8)
        },
        stored_at("https://new.test/9?b=2&a=1"),
        stored_at("https://NEW.test/9/?a=1&b=2"),
        stored_at(&long_url),
    ];
    let fake = Fake::holding(Vec::new()).await;
    let mapping = Mapping::new(&[], NoteField::Notes).unwrap();
    let from = Export {
        unreadable: 2,
        ..export(&bookmarks)
    };
    let run = Box::pin(import(from, read_empty(&fake), &mapping, WriteMode::Live));
    let (result, logs) = capturing_logs(run).await;
    let error = result.unwrap_err().to_string();
    assert_eq!(error, "linkding: 3 bookmark(s) failed to write");
    assert!(logs.last().unwrap().contains(ADVICE), "{logs:?}");
    let wanted = "read 13 from pinboard: 9 written, 0 already there (0 of them different), 1 left \
                  out as the same URL, 3 failed, 0 not tried";
    assert!(summary(&logs).contains(wanted), "{logs:?}");
    for named in [
        "https://new.test/8 has no date on Pinboard",
        "https://new.test/9/?a=1&b=2 is left out: to linkding it is the same URL",
        &format!("{long_url} can't be imported"),
    ] {
        assert!(logs.iter().any(|line| line.contains(named)), "{named}");
    }

    let held = fake.held.lock().unwrap().bookmarks.clone();
    for bookmark in &bookmarks[..7] {
        let stored = held
            .iter()
            .find(|held| held["url"] == bookmark.url.as_str());
        let stored = stored.unwrap();
        assert_eq!(stored["title"], bookmark.title);
        let mut tags = bookmark.tags.to_vec();
        tags.dedup_by_key(|tag| tag.to_lowercase());
        assert_eq!(stored["tag_names"], json!(tags));
        let note = bookmark
            .note
            .replace("<blockquote>quoted</blockquote>", "> quoted");
        assert_eq!(stored["notes"], note);
        let date = bookmark.timestamp.and_then(crate::timefmt::to_pinboard_dt);
        assert_eq!(stored["date_added"], date.unwrap());
    }
    let (_, logs) = import_into(&fake, &bookmarks[..7], WriteMode::Live).await;
    let unchanged = "0 written, 7 already there (0 of them different)";
    assert!(summary(&logs).contains(unchanged), "{logs:?}");
}

/// Reads an account of a Pinboard that answers `body`.
async fn read_export(body: &str) -> (Result<Export>, Vec<String>) {
    let server = MockServer::start().await;
    Mock::given(path("/posts/all"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;
    let client = PinboardClient::with_base_url("user:SECRET".into(), server.uri()).unwrap();
    capturing_logs(Box::pin(Export::read("pinboard", &client))).await
}

#[tokio::test]
async fn no_import_starts_from_an_empty_or_broken_answer() {
    let one = r#"{"href":"https://a.test/","time":"2020-01-01T00:00:00Z"}"#;
    for (body, wanted) in [
        ("[]".to_owned(), "the account has no bookmarks"),
        (format!("[{one},"), "listing its bookmarks: parsing"),
        (format!("[{one}"), "listing its bookmarks: parsing"),
        ("<html>".to_owned(), "listing its bookmarks: parsing"),
        ("{}".to_owned(), "listing its bookmarks: parsing"),
        (String::new(), "listing its bookmarks: parsing"),
    ] {
        let (read, logs) = read_export(&body).await;
        let Err(error) = read else {
            panic!("{body} was taken");
        };
        let error = format!("{error:#}");
        assert!(error.contains(wanted), "{body}: {error}");
        assert!(!format!("{error} {logs:?}").contains("SECRET"), "{error}");
    }

    let (read, logs) = read_export(&format!(r#"[{one},{{"href":"no url"}}]"#)).await;
    let read = read.unwrap();
    assert_eq!((read.bookmarks.len(), read.unreadable), (1, 1));
    let named = "unparseable URL no url";
    assert!(logs.iter().any(|line| line.contains(named)), "{logs:?}");
    let (read, _) = read_export(r#"[{"href":"no url"}]"#).await;
    assert_eq!(read.unwrap().unreadable, 1);
}
