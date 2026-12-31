//! Whole runs against servers on this machine, which need a network of its own at least.
//! linkding's address is a setting. The other services' are fixed in the program, so they
//! are reached through a proxy, on Linux only ([`services`]).

mod fake_linkding;
#[cfg(target_os = "linux")]
mod fake_services;
#[cfg(target_os = "linux")]
mod services;

use serde_json::{json, Value};

use crate::support::{mode, Scratch, NO_PROXY_THERE, SECRET};
use fake_linkding::{bookmark, FakeLinkding};

#[tokio::test]
async fn doctor_counts_what_linkding_holds_and_reports_a_refused_token() {
    let linkding = FakeLinkding::holding([bookmark(1, "https://a.example/")]).await;
    let scratch = Scratch::new();
    scratch.write("config.toml", linkding.config(SECRET));
    let doctor = scratch.run("--config config.toml doctor").succeeded();
    assert_eq!(
        doctor.stdout,
        "✓ linkding — 1 bookmark(s), 0 archived\n\
         - reddit — no accounts configured\n\
         - github — no accounts configured\n\
         - hackernews — no accounts configured\n\
         All checks passed.\n"
    );

    scratch.write("config.toml", linkding.config(&format!("other-{SECRET}")));
    let refused = scratch.run("-vvv --config config.toml doctor");
    assert_eq!(refused.code, Some(1), "{refused:#?}");
    let verdict = refused.stdout.lines().next().unwrap();
    assert!(verdict.starts_with("✗ linkding — "), "{verdict}");
    assert!(verdict.contains("401"), "{verdict}");
    assert!(verdict.contains("[redacted]"), "{verdict}");
}

#[tokio::test]
async fn backup_writes_what_linkding_holds_and_a_dry_run_nothing() {
    let linkding = FakeLinkding::holding([bookmark(1, "https://a.example/")]).await;
    let scratch = Scratch::new();
    scratch.write("config.toml", linkding.config(SECRET));
    let files = scratch.files();
    let backup = "--config config.toml backup --all --out snapshot";

    let dry_run = scratch.run(&format!("{backup} --dry-run")).succeeded();
    let planned = "[dry-run] 3 file(s) would be written.\n";
    assert!(dry_run.stdout.ends_with(planned), "{}", dry_run.stdout);
    assert_eq!(scratch.files(), files);

    scratch.run(backup).succeeded();
    let read = |name: &str| -> Value {
        let path = scratch.path("snapshot").join(name);
        assert_eq!(mode(&path), 0o600, "{name}");
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    };
    assert_eq!(read("manifest.json")["complete"], true);
    assert_eq!(read("raw/linkding.json"), json!(linkding.bookmarks()));
    assert_eq!(
        read("normalized/linkding.json")[0]["url"],
        "https://a.example/"
    );
    assert_eq!(linkding.take_writes(), [""; 0]);
}

#[tokio::test]
async fn cleanup_moves_a_bookmark_once_and_a_dry_run_only_says_so() {
    const TIDY: &str = "https://old.reddit.com/r/rust/comments/abc/post/";
    let untidy = bookmark(1, "https://www.reddit.com/r/rust/comments/abc/post/");
    let linkding = FakeLinkding::holding([untidy, bookmark(2, "https://a.example/")]).await;
    let scratch = Scratch::new();
    scratch.write("config.toml", linkding.config(SECRET));
    let cleanup = "--config config.toml cleanup reddit --no-nsfw --no-titles";

    let dry_run = scratch.run(&format!("{cleanup} --dry-run")).succeeded();
    assert!(dry_run.stdout.contains(TIDY), "{}", dry_run.stdout);
    assert_eq!(linkding.take_writes(), [""; 0]);

    scratch.run(cleanup).succeeded();
    assert_eq!(linkding.take_writes(), ["PATCH /api/bookmarks/1/"]);
    assert_eq!(linkding.urls(), [TIDY, "https://a.example/"]);

    scratch.run(cleanup).succeeded();
    assert_eq!(linkding.take_writes(), [""; 0]);
}

/// `.invalid` names no host, so nothing leaves even if the program goes past the proxy.
#[test]
fn a_proxy_that_is_not_there_is_not_bypassed() {
    let scratch = Scratch::new();
    let config = format!("[[linkding]]\nurl = \"https://links.invalid\"\ntoken = \"{SECRET}\"\n");
    scratch.write("config.toml", config);
    let program = scratch.program(["-vvv", "--config", "config.toml", "doctor"]);
    // Then it waits to try again, for longer than a test should.
    let log = program.run_until("shouldn't retry!");
    let intercepted = format!("proxy({NO_PROXY_THERE}/) intercepts 'https://links.invalid/'");
    assert_eq!(log.matches("starting new connection").count(), 1, "{log}");
    assert_eq!(log.matches(&intercepted).count(), 1, "{log}");
}
