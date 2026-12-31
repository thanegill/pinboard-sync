use super::*;
use crate::tags::Tags;
use crate::test_support::{capturing_logs, scratch_dir, stored_at, strings, tag_list, warnings};
use time::OffsetDateTime;

fn page(stream: &'static str, kind: RawKind, body: &str) -> RawPage {
    RawPage {
        stream,
        kind,
        body: body.to_owned(),
    }
}

fn bookmark() -> Bookmark {
    Bookmark {
        title: "Title".into(),
        note: "Note".into(),
        tags: tag_list(&["reddit"]),
        timestamp: Some(OffsetDateTime::from_unix_timestamp(1_600_000_000).unwrap()),
        read_later: true,
        ..stored_at("https://example.com/a")
    }
}

#[test]
fn disabled_sink_retains_nothing() {
    let mut sink = RawSink::disabled();
    sink.push("saved", RawKind::Json, "[]");
    let pages = sink.into_dump(Ok(Vec::new())).raw;
    assert!(pages.is_empty(), "{pages:?}");
}

#[test]
fn collecting_sink_preserves_order_and_stream() {
    let mut sink = RawSink::collecting();
    sink.push("saved", RawKind::Json, "[1]");
    sink.push("saved", RawKind::Json, "[2]");
    assert_eq!(
        sink.into_dump(Ok(Vec::new())).raw,
        vec![
            page("saved", RawKind::Json, "[1]"),
            page("saved", RawKind::Json, "[2]"),
        ]
    );
}

#[test]
fn merging_preserves_every_field_but_reorders_keys() {
    // Without `preserve_order` a merge re-serializes with keys sorted, which is fine:
    // `merge_json_pages` promises fields, not bytes.
    let (merged, _) = merge_json_pages(&[r#"[{"zeta":1,"alpha":2,"href":"x"}]"#]).unwrap();
    assert_eq!(
        serde_json::to_string(&merged).unwrap(),
        r#"[{"alpha":2,"href":"x","zeta":1}]"#
    );
    assert_eq!(merged[0]["zeta"], 1, "no field is lost");
}

#[test]
fn merge_flattens_arrays_and_keeps_envelopes_whole() {
    let (flat, count) = merge_json_pages(&["[1,2]", "[3]"]).unwrap();
    assert_eq!(flat, serde_json::json!([1, 2, 3]));
    assert_eq!(count, Count::Items(3), "array bodies flatten into items");

    let (enveloped, count) = merge_json_pages(&[r#"{"a":1}"#, r#"{"a":2}"#]).unwrap();
    assert_eq!(enveloped, serde_json::json!([{"a":1},{"a":2}]));
    assert_eq!(
        count,
        Count::Pages(2),
        "envelopes stay one element per page"
    );
}

#[test]
fn merge_reports_which_page_failed_to_parse() {
    let err = merge_json_pages(&["[]", "<html>nope</html>"]).unwrap_err();
    assert!(
        format!("{err:#}").contains("page 2"),
        "error should name the failing page: {err:#}"
    );
}

#[test]
fn merged_html_keeps_every_page_verbatim_behind_a_marker() {
    let merged = merge_html_pages(&["<a>one</a>", "<a>two</a>"]);
    assert!(
        merged.contains("<!-- saved-bookmark-sync page 1 -->"),
        "{merged:?}"
    );
    assert!(
        merged.contains("<!-- saved-bookmark-sync page 2 -->"),
        "{merged:?}"
    );
    assert!(merged.contains("<a>one</a>"), "{merged:?}");
    assert!(merged.contains("<a>two</a>"), "{merged:?}");
}

#[test]
fn slugs_are_filename_safe_and_default_when_absent() {
    assert_eq!(slug(Some("Main Account")), "main-account");
    assert_eq!(slug(Some("MAIN")), "main");
    assert_eq!(slug(None), "default");
    assert_eq!(slug(Some("")), "default");
    assert_eq!(slug(Some("///")), "default");
    // A traversal attempt cannot survive: no `/` and no bare `..`.
    let escaped = slug(Some("../../etc/passwd"));
    assert!(!escaped.contains('/'), "{escaped}");
    assert_eq!(escaped, "etc-passwd");
    // The documented collision: distinct names, one slug.
    assert_eq!(slug(Some("a.b")), slug(Some("a/b")));
}

#[test]
fn collisions_are_caught_before_any_write() {
    assert!(check_stem_collisions(["reddit-a", "reddit-b"]).is_ok());

    let err = check_stem_collisions(["reddit-a-b", "reddit-a-b"]).unwrap_err();
    assert!(format!("{err:#}").contains("reddit-a-b"), "{err:#}");
}

#[test]
fn export_bookmark_is_the_on_disk_contract() {
    let exported = ExportBookmark::from(&bookmark());
    let json = serde_json::to_value(&exported).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "url": "https://example.com/a",
            "title": "Title",
            "note": "Note",
            "tags": ["reddit"],
            "timestamp": "2020-09-13T12:26:40Z",
            "public": false,
            "read_later": true,
        })
    );
}

#[test]
fn export_lists_a_repeated_tag_once() {
    let mut b = bookmark();
    b.tags = Tags::parse("a b a");
    assert_eq!(ExportBookmark::from(&b).tags, ["a", "b"]);
}

#[test]
fn export_omits_absent_timestamp_and_carries_a_draft_dedup_key() {
    let mut b = bookmark();
    b.timestamp = None;
    let json = serde_json::to_value(ExportBookmark::from(&b)).unwrap();
    assert!(
        json.get("timestamp").is_none(),
        "an absent timestamp is omitted, not null: {json}"
    );
    assert_eq!(json.get("dedup_key"), None);

    let draft = BookmarkDraft {
        bookmark: bookmark(),
        dedup_key: "reddit:/r/x/".into(),
    };
    let json = serde_json::to_value(ExportBookmark::from(&draft)).unwrap();
    assert_eq!(json["dedup_key"], "reddit:/r/x/");
}

#[test]
fn layout_names_one_file_per_stream_plus_the_normalized_half() {
    let dump = BackupDump {
        raw: vec![
            page("", RawKind::Json, r#"{"hits":[1]}"#),
            page("", RawKind::Json, r#"{"hits":[2]}"#),
            page("favorites", RawKind::Html, "<a>one</a>"),
        ],
        records: Ok(vec![ExportBookmark::from(&bookmark())]),
        truncated: None,
    };
    let files = layout("hackernews-me", &dump).unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "raw/hackernews-me.json",
            "raw/hackernews-me-favorites.html",
            "normalized/hackernews-me.json",
        ]
    );
    assert_eq!(files[0].count, Count::Pages(2), "envelopes count as pages");
    assert_eq!(files[2].count, Count::Items(1));
}

#[test]
fn layout_flattens_a_source_whose_pages_are_arrays() {
    let dump = BackupDump {
        raw: vec![
            page("", RawKind::Json, r#"[{"full_name":"a/b"}]"#),
            page("", RawKind::Json, r#"[{"full_name":"c/d"}]"#),
        ],
        records: Ok(vec![]),
        truncated: None,
    };
    let files = layout("github-main", &dump).unwrap();
    assert_eq!(files[0].path, "raw/github-main.json");
    assert_eq!(
        files[0].count,
        Count::Items(2),
        "array bodies flatten, so this is an item count"
    );
}

#[test]
fn a_stream_that_produced_nothing_still_overwrites_its_file() {
    // An emptied HackerNews favorites list makes no Algolia request, and `raw/*.json` must
    // not keep last run's hits beside an emptied `normalized/*.json`.
    let dump = BackupDump {
        raw: vec![page("favorites", RawKind::Html, "<a>none</a>")],
        records: Ok(vec![]),
        truncated: None,
    };
    let files = layout("hackernews-me", &dump).unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert!(
        paths.contains(&"raw/hackernews-me.json"),
        "the primary stream is always written: {paths:?}"
    );
    let primary = files.iter().find(|f| f.path.ends_with("me.json")).unwrap();
    assert_eq!(primary.body, "[]");
    assert!(check_writable(primary).is_ok(), "an empty array is valid");
}

#[test]
fn a_failed_normalization_keeps_the_raw_half_and_drops_the_normalized_one() {
    let dump = BackupDump {
        raw: vec![page("", RawKind::Json, "[1,2]")],
        records: Err(anyhow::anyhow!("the response shape changed")),
        truncated: None,
    };
    let files = layout("reddit-main", &dump).unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        paths,
        vec!["raw/reddit-main.json"],
        "normalized/ is skipped, not emptied — an empty file would look like real data"
    );
}

/// Put a real file behind a manifest entry, as `write_manifest` drops one with no file.
fn touch(dir: &Path, rel: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "[]").unwrap();
}

#[test]
fn a_partial_run_is_marked_incomplete_in_the_manifest() {
    let scratch = scratch_dir("backup-manifest");
    let dir = scratch.path();
    touch(dir, "raw/pinboard.json");
    let entries = vec![ManifestEntry {
        path: "raw/pinboard.json".into(),
        items: Some(3),
        pages: None,
        bytes: 10,
        generated_at: String::new(),
        unusable: None,
    }];

    write_manifest(dir, &entries, &[], &[], "2026-08-29T00:00:00Z").unwrap();
    let ok: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(ok["complete"], true);
    assert_eq!(ok.get("failed"), None);
    assert_eq!(ok["files"][0]["items"], 3);
    assert!(ok["files"][0].get("pages").is_none(), "never both counts");

    // A failed target left its previous files in place; without this the fresh
    // `generated_at` would vouch for them.
    write_manifest(
        dir,
        &entries,
        &[],
        &strings(&["github[work]"]),
        "2026-08-29T00:00:00Z",
    )
    .unwrap();
    let partial: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(partial["complete"], false);
    assert_eq!(partial["failed"][0], "github[work]");
}

fn manifest_in(dir: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap()
}

#[test]
fn a_run_that_never_ends_leaves_the_manifest_incomplete() {
    let scratch = scratch_dir("backup-start-run");
    let dir = scratch.path().join("new");

    start_run(&dir).unwrap();
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        0,
        "a first run has no claim to take back"
    );

    touch(&dir, "raw/pinboard.json");
    let entry = ManifestEntry {
        path: "raw/pinboard.json".into(),
        items: Some(3),
        pages: None,
        bytes: 2,
        generated_at: String::new(),
        unusable: None,
    };
    write_manifest(&dir, &[entry], &[], &[], "2026-08-01T00:00:00Z").unwrap();
    assert_eq!(manifest_in(&dir)["complete"], true);

    start_run(&dir).unwrap();
    let interrupted = manifest_in(&dir);
    assert_eq!(interrupted["complete"], false);
    assert_eq!(interrupted["generated_at"], "2026-08-01T00:00:00Z");
    assert_eq!(interrupted["files"][0]["items"], 3, "the entries stay");
}

#[test]
fn a_run_clears_the_leftovers_of_killed_ones_from_every_directory() {
    let scratch = scratch_dir("backup-start-leftovers");
    let dir = scratch.path();
    let hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 60 * 60);
    let leftovers = [
        ".manifest.json.tmp.12.ab",
        "raw/.pinboard.json.tmp.12.ab",
        "normalized/.pinboard.json.tmp.12.ab",
    ];
    for leftover in leftovers {
        touch(dir, leftover);
        let file = std::fs::File::options()
            .write(true)
            .open(dir.join(leftover));
        file.unwrap().set_modified(hours_ago).unwrap();
    }

    start_run(dir).unwrap();
    for leftover in leftovers {
        assert!(!dir.join(leftover).exists(), "{leftover}");
    }
}

/// The run goes on, but its claim to a complete snapshot, if it makes one, stays till the end.
#[tokio::test]
async fn a_manifest_that_cannot_be_used_is_warned_about_at_the_start_of_a_run() {
    let scratch = scratch_dir("backup-start-unreadable");
    let dir = scratch.path();
    let ((), logs) = capturing_logs(async { start_run(dir).unwrap() }).await;
    assert_eq!(warnings(&logs), Vec::<&str>::new(), "none is no problem");

    for (manifest, problem) in [
        (UNREADABLE, "manifest.json exists but could not be read"),
        (
            b"{ truncated",
            "manifest.json exists but could not be parsed",
        ),
    ] {
        std::fs::write(dir.join("manifest.json"), manifest).unwrap();
        let ((), logs) = capturing_logs(async { start_run(dir).unwrap() }).await;
        let warnings = warnings(&logs);
        let [warning] = warnings.as_slice() else {
            panic!("expected one warning, got {warnings:?}");
        };
        assert!(warning.contains(problem), "{warning}");
        assert!(warning.contains("`complete`"), "{warning}");
    }
}

#[test]
fn a_run_takes_back_the_claim_of_a_manifest_with_a_malformed_entry() {
    let scratch = scratch_dir("backup-start-malformed");
    let dir = scratch.path();
    let malformed = r#"{"complete": true, "failed": ["x"], "files": [{"path": 7}]}"#;
    std::fs::write(dir.join("manifest.json"), malformed).unwrap();
    start_run(dir).unwrap();
    let expected = serde_json::json!({ "complete": false, "files": [{ "path": 7 }] });
    assert_eq!(manifest_in(dir), expected);
}

fn json_file(path: &str, body: &str) -> BackupFile {
    BackupFile {
        path: path.into(),
        kind: RawKind::Json,
        body: body.into(),
        count: Count::Items(0),
    }
}

#[test]
fn write_files_creates_the_tree_and_replaces_atomically() {
    let scratch = scratch_dir("backup-write-ok");
    let dir = scratch.path();
    let target = dir.join("raw/pinboard.json");
    write_files(
        dir,
        &[json_file("raw/pinboard.json", "[1]")],
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "[1]");

    write_files(
        dir,
        &[json_file("raw/pinboard.json", "[2]")],
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "[2]");
    assert_eq!(
        std::fs::read_dir(dir.join("raw")).unwrap().count(),
        1,
        "no temp left"
    );
}

#[test]
fn written_snapshots_are_not_world_readable() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = scratch_dir("backup-write-perms");
    let dir = scratch.path();
    write_files(
        dir,
        &[json_file("raw/pinboard.json", "[]")],
        &mut Vec::new(),
    )
    .unwrap();

    // A snapshot holds every private bookmark: file and directory alike stay private.
    let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(dir.join("raw/pinboard.json")), 0o600);
    assert_eq!(mode(dir.join("raw")), 0o700);
}

#[test]
fn a_bad_body_anywhere_leaves_every_previous_file_intact() {
    let scratch = scratch_dir("backup-write-bad");
    let dir = scratch.path();
    write_files(
        dir,
        &[json_file("raw/pinboard.json", "[1]")],
        &mut Vec::new(),
    )
    .unwrap();

    // A 200 that isn't a JSON array, or one cut off mid-array, must not clobber a good
    // snapshot. Every file is checked first, so a bad second one can't replace the first.
    for bad in [
        "",
        "  ",
        "<html>Back off</html>",
        r#"[{"href":"https://x/"}"#,
    ] {
        let err = write_files(
            dir,
            &[
                json_file("raw/pinboard.json", "[2]"),
                json_file("raw/reddit-main.json", bad),
            ],
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("refusing to overwrite"),
            "{err:#}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("raw/pinboard.json")).unwrap(),
        "[1]",
        "the good file from the previous run survives"
    );
    assert!(!dir.join("raw/reddit-main.json").exists());
}

/// A source that hands back a fixed payload.
struct FakeSource(&'static str);

impl BackupSource for FakeSource {
    async fn dump(&self) -> Result<BackupDump, SourceError> {
        Ok(BackupDump {
            raw: vec![page("", RawKind::Json, self.0)],
            records: Ok(vec![]),
            truncated: None,
        })
    }
}

/// Each file a dry run would write: its path, then its item count and size.
#[tokio::test]
async fn a_dry_run_previews_each_file() {
    let scratch = scratch_dir("backup-dry-run-preview");
    let dir = scratch.path();

    let (job, out) = crate::test_support::capturing_stdout(run_job(
        &FakeSource("[1,2]"),
        "pinboard",
        dir,
        WriteMode::DryRun,
    ))
    .await;
    job.unwrap();

    let dir = dir.display();
    assert_eq!(
        out,
        format!(
            "[dry-run] {dir}/raw/pinboard.json\n\
             \x20         items -> 2\n\
             \x20         bytes -> 12\n\
             [dry-run] {dir}/normalized/pinboard.json\n\
             \x20         items -> 0\n\
             \x20         bytes -> 2\n"
        )
    );
}

#[tokio::test]
async fn dry_run_writes_nothing_and_refuses_what_the_real_run_would() {
    let scratch = scratch_dir("backup-dry-run");
    let dir = scratch.path();

    run_job(&FakeSource("[1]"), "pinboard", dir, WriteMode::DryRun)
        .await
        .unwrap();
    assert!(!dir.join("raw").exists(), "a dry run touches no files");

    // A dry run must not bless a plan the real run aborts on, such as a captive portal's
    // page, or an operator validating a config would think it good.
    let err = run_job(
        &FakeSource("<html>portal</html>"),
        "pinboard",
        dir,
        WriteMode::DryRun,
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("parsing captured response page 1"),
        "{err:#}"
    );
    assert!(!dir.join("raw").exists());
}

/// A source whose pagination stopped at a page cap.
struct TruncatedSource;

impl BackupSource for TruncatedSource {
    async fn dump(&self) -> Result<BackupDump, SourceError> {
        Ok(BackupDump {
            raw: vec![page("", RawKind::Json, "[1]")],
            records: Ok(vec![]),
            truncated: Some("stopped at the 100-page cap".into()),
        })
    }
}

#[tokio::test]
async fn a_truncated_dump_is_written_but_reported_failed() {
    let scratch = scratch_dir("backup-truncated");
    let dir = scratch.path();

    // With no earlier snapshot the files are still written, as a partial one beats none,
    // but the target is reported failed.
    let outcome = run_job(&TruncatedSource, "github-main", dir, WriteMode::Live)
        .await
        .unwrap();
    let msg = format!("{:#}", outcome.failure.expect("reported unusable"));
    assert!(msg.contains("100-page cap"), "{msg}");
    assert!(msg.contains("incomplete"), "{msg}");
    assert!(dir.join("raw/github-main.json").exists());
    // The entries still come back, or the merged manifest would describe the previous run's
    // file at this path.
    assert!(
        outcome
            .written
            .iter()
            .any(|e| e.path == "raw/github-main.json"),
        "a written-but-untrustworthy target still reports its files"
    );
}

/// Run `source` for `stem` and record it in the manifest, as `commands::back_up` does.
async fn back_up_once(source: &impl BackupSource, stem: &str, dir: &Path) -> JobOutcome {
    let outcome = run_job(source, stem, dir, WriteMode::Live).await.unwrap();
    write_manifest(
        dir,
        &outcome.written,
        &outcome.removed,
        &[],
        "2026-08-01T00:00:00Z",
    )
    .unwrap();
    outcome
}

/// Every snapshot file under `dir` with its text, sorted by path.
fn snapshot(dir: &Path) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for half in [
        "raw",
        "normalized",
        "incomplete/raw",
        "incomplete/normalized",
    ] {
        for entry in std::fs::read_dir(dir.join(half)).into_iter().flatten() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            found.push((
                format!("{half}/{name}"),
                text.replace(char::is_whitespace, ""),
            ));
        }
    }
    found.sort();
    found
}

fn files(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    let owned = expected
        .iter()
        .map(|(path, text)| ((*path).into(), (*text).into()));
    owned.collect()
}

#[tokio::test]
async fn an_unusable_read_is_set_aside_while_there_is_a_good_snapshot() {
    let scratch = scratch_dir("backup-set-aside");
    let dir = scratch.path();
    let good = [
        ("normalized/github-main.json", "[]"),
        ("raw/github-main.json", "[1,2,3]"),
    ];
    back_up_once(&FakeSource("[1,2,3]"), "github-main", dir).await;
    assert_eq!(snapshot(dir), files(&good));

    let outcome = back_up_once(&TruncatedSource, "github-main", dir).await;
    let reason = outcome.failure.unwrap();
    assert!(reason.contains("100-page cap"), "{reason}");
    assert!(reason.contains("the last good snapshot stays"), "{reason}");
    let mut with_partial = files(&[
        ("incomplete/normalized/github-main.json", "[]"),
        ("incomplete/raw/github-main.json", "[1]"),
    ]);
    with_partial.extend(files(&good));
    assert_eq!(snapshot(dir), with_partial);
    for entry in manifest_in(dir)["files"].as_array().unwrap() {
        let path = entry["path"].as_str().unwrap();
        let set_aside = path.starts_with("incomplete/");
        assert_eq!(entry.get("unusable").is_some(), set_aside, "{path}");
    }

    // A changed shape has no normalized half, and one set aside before would not match it.
    back_up_once(&ShapeBrokenSource, "github-main", dir).await;
    let mut with_broken = files(&[("incomplete/raw/github-main.json", "[1]")]);
    with_broken.extend(files(&good));
    assert_eq!(snapshot(dir), with_broken);

    back_up_once(&FakeSource("[1,2,3,4]"), "github-main", dir).await;
    let newer = [good[0], ("raw/github-main.json", "[1,2,3,4]")];
    assert_eq!(snapshot(dir), files(&newer));
    assert!(!dir.join("incomplete").exists());
    assert_eq!(manifest_in(dir)["files"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_good_read_of_one_target_keeps_what_another_set_aside() {
    let scratch = scratch_dir("backup-set-aside-two");
    let dir = scratch.path();
    for stem in ["github-main", "github-work"] {
        back_up_once(&FakeSource("[1,2]"), stem, dir).await;
        back_up_once(&TruncatedSource, stem, dir).await;
    }
    back_up_once(&FakeSource("[1,2]"), "github-main", dir).await;
    assert!(!dir.join("incomplete/raw/github-main.json").exists());
    assert!(dir.join("incomplete/raw/github-work.json").exists());
}

/// A source with this many bookmarks.
struct Holding(usize);

impl BackupSource for Holding {
    async fn dump(&self) -> Result<BackupDump, SourceError> {
        let body = serde_json::to_string(&vec![0; self.0]).unwrap();
        Ok(BackupDump {
            raw: vec![page("", RawKind::Json, &body)],
            records: Ok(vec![ExportBookmark::from(&bookmark()); self.0]),
            truncated: None,
        })
    }
}

#[tokio::test]
async fn an_answer_with_no_bookmarks_does_not_replace_a_snapshot_that_has_some() {
    let scratch = scratch_dir("backup-emptied");
    let dir = scratch.path();
    back_up_once(&Holding(0), "pinboard", dir).await;
    back_up_once(&Holding(0), "pinboard", dir).await;
    back_up_once(&Holding(2), "pinboard", dir).await;
    let kept = snapshot(dir);

    let normalized = dir.join("normalized/pinboard.json");
    for mode in [WriteMode::DryRun, WriteMode::Live] {
        let error = run_job(&Holding(0), "pinboard", dir, mode).await;
        let error = format!("{:#}", error.unwrap_err());
        assert!(error.contains("the last snapshot has 2"), "{error}");
        assert!(error.contains(&normalized.display().to_string()), "{error}");
        assert_eq!(snapshot(dir), kept);
    }

    back_up_once(&Holding(1), "pinboard", dir).await;
    std::fs::remove_file(normalized).unwrap();
    back_up_once(&Holding(0), "pinboard", dir).await;
    let emptied = [
        ("normalized/pinboard.json", "[]"),
        ("raw/pinboard.json", "[]"),
    ];
    assert_eq!(snapshot(dir), files(&emptied));
}

#[tokio::test]
async fn an_empty_answer_does_not_replace_a_snapshot_that_cannot_be_used() {
    let scratch = scratch_dir("backup-emptied-damaged");
    let dir = scratch.path();
    back_up_once(&Holding(2), "pinboard", dir).await;
    let normalized = dir.join("normalized/pinboard.json");
    for (damaged, problem) in [
        (&b"[{\"title\": \"cut o"[..], "can't be parsed"),
        (UNREADABLE, "can't be read"),
    ] {
        std::fs::write(&normalized, damaged).unwrap();
        for mode in [WriteMode::DryRun, WriteMode::Live] {
            let error = run_job(&Holding(0), "pinboard", dir, mode).await;
            let error = format!("{:#}", error.unwrap_err());
            assert!(error.contains("answered with no bookmarks"), "{error}");
            assert!(error.contains(problem), "{error}");
            let accepting = format!("delete {} and run", normalized.display());
            assert!(error.contains(&accepting), "{error}");
            assert_eq!(std::fs::read(&normalized).unwrap(), damaged);
        }
    }

    back_up_once(&Holding(1), "pinboard", dir).await;
}

#[tokio::test]
async fn an_empty_answer_replaces_nothing_after_a_first_run_that_died_between_the_halves() {
    let scratch = scratch_dir("backup-died-between");
    let dir = scratch.path();
    // Dies after the first file, and so before `write_manifest`.
    run_with_no_room_for_raw(&Holding(1), dir).await;
    let landed = snapshot(dir);

    let refused = run_job(&Holding(0), "pinboard", dir, WriteMode::Live).await;
    assert!(refused.is_err());
    assert_eq!(snapshot(dir), landed);
}

#[tokio::test]
async fn an_unusable_read_replaces_an_unusable_one() {
    let scratch = scratch_dir("backup-partial-twice");
    let dir = scratch.path();
    for source in [&TruncatedSource, &TruncatedSource] {
        back_up_once(source, "github-main", dir).await;
        assert!(dir.join("raw/github-main.json").exists());
        assert!(!dir.join("incomplete").exists());
    }
}

#[tokio::test]
async fn good_files_of_a_run_that_died_survive_the_next_unusable_read() {
    let scratch = scratch_dir("backup-died-after-good");
    let dir = scratch.path();
    back_up_once(&TruncatedSource, "github-main", dir).await;

    // As long as the bad file, so that size can't tell them apart. The run dies before
    // `write_manifest`.
    let good = run_job(&FakeSource("[2]"), "github-main", dir, WriteMode::Live).await;
    assert!(good.unwrap().failure.is_none());

    back_up_once(&TruncatedSource, "github-main", dir).await;
    back_up_once(&ShapeBrokenSource, "github-main", dir).await;
    let kept = files(&[
        ("incomplete/raw/github-main.json", "[1]"),
        ("normalized/github-main.json", "[]"),
        ("raw/github-main.json", "[2]"),
    ]);
    assert_eq!(snapshot(dir), kept);
}

#[tokio::test]
async fn good_files_a_killed_older_version_left_marked_survive_the_next_unusable_read() {
    let scratch = scratch_dir("backup-died-older");
    let dir = scratch.path();
    back_up_once(&TruncatedSource, "github-main", dir).await;
    std::fs::write(dir.join("raw/github-main.json"), "[1,2,3,4,5]").unwrap();

    back_up_once(&TruncatedSource, "github-main", dir).await;
    let kept = std::fs::read_to_string(dir.join("raw/github-main.json"));
    assert_eq!(kept.unwrap(), "[1,2,3,4,5]");
}

/// Run `source` for `pinboard` with a disk that takes the normalized half and no raw one.
async fn run_with_no_room_for_raw(source: &impl BackupSource, dir: &Path) -> JobOutcome {
    use std::os::unix::fs::PermissionsExt;

    let raw = dir.join("raw");
    std::fs::create_dir_all(&raw).unwrap();
    std::fs::set_permissions(&raw, PermissionsExt::from_mode(0o500)).unwrap();
    let outcome = run_job(source, "pinboard", dir, WriteMode::Live).await;
    std::fs::set_permissions(&raw, PermissionsExt::from_mode(0o700)).unwrap();
    outcome.unwrap()
}

fn record(outcome: &JobOutcome, dir: &Path) {
    let failed = strings(&["pinboard"]);
    write_manifest(dir, &outcome.written, &[], &failed, "2026-08-01T00:00:00Z").unwrap();
}

#[tokio::test]
async fn a_good_file_that_landed_before_the_disk_was_full_survives_an_unusable_read() {
    let scratch = scratch_dir("backup-full-disk");
    let dir = scratch.path();
    let outcome = run_with_no_room_for_raw(&FakeSource("[1,2]"), dir).await;
    assert!(outcome.failure.is_some());
    record(&outcome, dir);
    let landed = snapshot(dir);
    assert_eq!(landed.len(), 1);
    assert_eq!(manifest_in(dir)["files"][0].get("unusable"), None);

    back_up_once(&TruncatedSource, "pinboard", dir).await;
    let mut kept = snapshot(dir);
    kept.retain(|(path, _)| !path.starts_with("incomplete/"));
    assert_eq!(kept, landed);
}

#[tokio::test]
async fn an_unusable_read_keeps_its_mark_when_a_write_fails() {
    let scratch = scratch_dir("backup-full-disk-partial");
    let dir = scratch.path();
    let outcome = run_with_no_room_for_raw(&TruncatedSource, dir).await;
    record(&outcome, dir);

    let failure = outcome.failure.unwrap();
    assert!(failure.contains("100-page cap"), "{failure}");
    assert!(failure.contains("raw"), "{failure}");
    let manifest = manifest_in(dir);
    assert_eq!(manifest["files"][0]["path"], "normalized/pinboard.json");
    let mark = manifest["files"][0]["unusable"].as_str().unwrap();
    assert!(mark.contains("100-page cap"), "{mark}");
}

#[tokio::test]
async fn good_files_are_not_written_while_the_manifest_cannot_stop_calling_them_bad() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = scratch_dir("backup-manifest-stuck");
    let dir = scratch.path();
    back_up_once(&TruncatedSource, "github-main", dir).await;
    let before = snapshot(dir);

    std::fs::set_permissions(dir, PermissionsExt::from_mode(0o500)).unwrap();
    let refused = run_job(&FakeSource("[2]"), "github-main", dir, WriteMode::Live).await;
    std::fs::set_permissions(dir, PermissionsExt::from_mode(0o700)).unwrap();

    assert!(refused.is_err());
    assert_eq!(snapshot(dir), before);
}

#[tokio::test]
async fn a_manifest_that_can_be_read_again_does_not_call_good_files_bad() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = scratch_dir("backup-manifest-back");
    let dir = scratch.path();
    back_up_once(&TruncatedSource, "github-main", dir).await;
    let manifest = dir.join("manifest.json");
    let bad = snapshot(dir);
    let described = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(&manifest, UNREADABLE).unwrap();

    // It can't be removed either, so nothing is written.
    std::fs::set_permissions(dir, PermissionsExt::from_mode(0o500)).unwrap();
    let refused = run_job(&FakeSource("[2]"), "github-main", dir, WriteMode::Live).await;
    std::fs::set_permissions(dir, PermissionsExt::from_mode(0o700)).unwrap();
    let refused = format!("{:#}", refused.unwrap_err());
    assert!(refused.contains("removing"), "{refused}");
    assert_eq!(snapshot(dir), bad);

    // As long as the bad file, so that size can't tell them apart. The run dies before
    // `write_manifest`, and what was read of the old manifest comes back if it is still there.
    let run = run_job(&FakeSource("[2]"), "github-main", dir, WriteMode::Live);
    let (good, logs) = capturing_logs(run).await;
    assert!(good.unwrap().failure.is_none());
    let warnings = warnings(&logs);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("it is being removed"), "{warnings:?}");
    if manifest.exists() {
        std::fs::write(&manifest, described).unwrap();
    }

    back_up_once(&TruncatedSource, "github-main", dir).await;
    let kept = std::fs::read_to_string(dir.join("raw/github-main.json")).unwrap();
    assert_eq!(kept.replace(char::is_whitespace, ""), "[2]");
}

#[tokio::test]
async fn a_file_the_manifest_does_not_describe_is_not_replaced_by_an_unusable_read() {
    let scratch = scratch_dir("backup-undescribed");
    let dir = scratch.path();
    std::fs::create_dir(dir.join("raw")).unwrap();
    std::fs::write(dir.join("raw/github-main.json"), "[1,2]").unwrap();

    let dry = run_job(&TruncatedSource, "github-main", dir, WriteMode::DryRun).await;
    let live = run_job(&TruncatedSource, "github-main", dir, WriteMode::Live).await;
    assert_eq!(dry.unwrap().failure, live.unwrap().failure);
    let kept = std::fs::read_to_string(dir.join("raw/github-main.json"));
    assert_eq!(kept.unwrap(), "[1,2]");
}

#[test]
fn a_failed_target_updates_its_manifest_entry_rather_than_keeping_the_old_one() {
    let scratch = scratch_dir("backup-manifest-failed");
    let dir = scratch.path();
    touch(dir, "raw/github-main.json");
    let big = ManifestEntry {
        path: "raw/github-main.json".into(),
        items: Some(3000),
        pages: None,
        bytes: 12_000_000,
        generated_at: String::new(),
        unusable: None,
    };
    write_manifest(dir, &[big], &[], &[], "2026-08-01T00:00:00Z").unwrap();

    // A smaller read replaces the file. Since the manifest merges, dropping this entry would
    // leave the old one vouching for 3000 items in a file of one.
    let small = ManifestEntry {
        path: "raw/github-main.json".into(),
        items: Some(1),
        pages: None,
        bytes: 7,
        generated_at: String::new(),
        unusable: None,
    };
    write_manifest(
        dir,
        &[small],
        &[],
        &strings(&["github[main]"]),
        "2026-08-29T00:00:00Z",
    )
    .unwrap();

    let m: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(m["files"][0]["items"], 1, "describes what is on disk now");
    assert_eq!(m["files"][0]["generated_at"], "2026-08-29T00:00:00Z");
    assert_eq!(m["complete"], false);
    assert_eq!(m["failed"][0], "github[main]");
}

#[test]
fn a_removed_file_loses_its_manifest_entry() {
    let scratch = scratch_dir("backup-manifest-removed");
    let dir = scratch.path();
    touch(dir, "raw/reddit-main.json");
    touch(dir, "normalized/reddit-main.json");
    let entry = |path: &str| ManifestEntry {
        path: path.into(),
        items: Some(1),
        pages: None,
        bytes: 2,
        generated_at: String::new(),
        unusable: None,
    };
    write_manifest(
        dir,
        &[
            entry("raw/reddit-main.json"),
            entry("normalized/reddit-main.json"),
        ],
        &[],
        &[],
        "2026-08-01T00:00:00Z",
    )
    .unwrap();

    // A shape break removes the normalized half; its entry must go too, or a consumer
    // walking the manifest hits ENOENT.
    std::fs::remove_file(dir.join("normalized/reddit-main.json")).unwrap();
    write_manifest(
        dir,
        &[entry("raw/reddit-main.json")],
        &strings(&["normalized/reddit-main.json"]),
        &strings(&["reddit[main]"]),
        "2026-08-29T00:00:00Z",
    )
    .unwrap();

    let m: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
    let paths: Vec<&str> = m["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["raw/reddit-main.json"]);
}

/// Bytes that aren't text, which `read_to_string` fails on, whoever runs the test.
const UNREADABLE: &[u8] = b"{\"complete\": true}\xFF";

#[tokio::test]
async fn a_corrupt_or_unreadable_previous_manifest_is_reported_not_silently_dropped() {
    for (corrupt, problem) in [
        (&b"{ truncated"[..], "could not be parsed"),
        (UNREADABLE, "could not be read"),
    ] {
        let scratch = scratch_dir("backup-manifest-corrupt");
        let dir = scratch.path();
        touch(dir, "raw/pinboard.json");
        std::fs::write(dir.join("manifest.json"), corrupt).unwrap();

        // It still writes, since the manifest is metadata, not the backup, but must warn
        // that the entries it can't read are gone.
        let entry = ManifestEntry {
            path: "raw/pinboard.json".into(),
            items: Some(1),
            pages: None,
            bytes: 2,
            generated_at: String::new(),
            unusable: None,
        };
        let (written, logs) = capturing_logs(async {
            write_manifest(dir, &[entry], &[], &[], "2026-08-29T00:00:00Z")
        })
        .await;
        written.unwrap();
        assert_eq!(manifest_in(dir)["files"].as_array().unwrap().len(), 1);
        let warnings = warnings(&logs);
        let [warning] = warnings.as_slice() else {
            panic!("expected one warning, got {warnings:?}");
        };
        assert!(warning.contains(problem), "{warning}");
        assert!(warning.contains("entries are being dropped"), "{warning}");
    }
}

/// Nothing then says that a file is bad, so an incomplete read must not replace it.
#[tokio::test]
async fn files_an_unreadable_manifest_would_describe_count_as_good() {
    let scratch = scratch_dir("backup-unreadable-good");
    let dir = scratch.path();
    back_up_once(&FakeSource("[1,2,3]"), "github-main", dir).await;
    std::fs::write(dir.join("manifest.json"), UNREADABLE).unwrap();

    let outcome = back_up_once(&TruncatedSource, "github-main", dir).await;

    let reason = outcome.failure.unwrap();
    assert!(reason.contains("the last good snapshot stays"), "{reason}");
    let raw = std::fs::read_to_string(dir.join("raw/github-main.json")).unwrap();
    assert_eq!(raw.replace(char::is_whitespace, ""), "[1,2,3]");
}

/// A link to itself can't be followed, whoever runs the test.
#[tokio::test]
async fn a_file_that_cannot_be_looked_at_counts_as_good() {
    let scratch = scratch_dir("backup-unknowable-good");
    let dir = scratch.path();
    std::fs::create_dir(dir.join("raw")).unwrap();
    let raw = dir.join("raw/github-main.json");
    std::os::unix::fs::symlink(&raw, &raw).unwrap();

    let outcome = back_up_once(&TruncatedSource, "github-main", dir).await;

    let reason = outcome.failure.unwrap();
    assert!(reason.contains("the last good snapshot stays"), "{reason}");
    assert!(raw.is_symlink());
}

#[test]
fn a_narrowed_run_merges_into_the_manifest_instead_of_replacing_it() {
    let scratch = scratch_dir("backup-manifest-merge");
    let dir = scratch.path();
    let entry = |path: &str| ManifestEntry {
        path: path.into(),
        items: Some(1),
        pages: None,
        bytes: 10,
        generated_at: String::new(),
        unusable: None,
    };

    touch(dir, "raw/pinboard.json");
    touch(dir, "raw/github-main.json");
    write_manifest(
        dir,
        &[entry("raw/pinboard.json"), entry("raw/github-main.json")],
        &[],
        &[],
        "2026-08-01T00:00:00Z",
    )
    .unwrap();
    // `backup pinboard` refreshes only one target; replacing the manifest would leave the
    // other's file undescribed behind a fresh timestamp.
    write_manifest(
        dir,
        &[entry("raw/pinboard.json")],
        &[],
        &[],
        "2026-08-29T00:00:00Z",
    )
    .unwrap();

    let m: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
    let files = m["files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "the untouched target is still described");
    let at = |path: &str| {
        files.iter().find(|f| f["path"] == path).unwrap()["generated_at"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(at("raw/pinboard.json"), "2026-08-29T00:00:00Z");
    assert_eq!(
        at("raw/github-main.json"),
        "2026-08-01T00:00:00Z",
        "an untouched file keeps its own, older timestamp"
    );
}

#[tokio::test]
async fn a_dry_run_reports_the_same_verdict_as_the_real_run() {
    let scratch = scratch_dir("backup-dry-verdict");
    let dir = scratch.path();

    // `--dry-run` validates a config before trusting the timer, so it must flag what the
    // real run flags.
    let dry = run_job(&TruncatedSource, "github-main", dir, WriteMode::DryRun)
        .await
        .unwrap();
    assert!(
        dry.failure.is_some(),
        "a dry run must surface the same verdict"
    );
    assert!(!dir.join("raw").exists(), "and still write nothing");

    let real = run_job(&TruncatedSource, "github-main", dir, WriteMode::Live)
        .await
        .unwrap();
    assert_eq!(dry.failure, real.failure);
}

/// A source whose normalization failed, so `run_job` goes on to remove the normalized half
/// an earlier unusable read left.
struct ShapeBrokenSource;

impl BackupSource for ShapeBrokenSource {
    async fn dump(&self) -> Result<BackupDump, SourceError> {
        Ok(BackupDump {
            raw: vec![page("", RawKind::Json, "[1]")],
            records: Err(anyhow::anyhow!("the response shape changed")),
            truncated: None,
        })
    }
}

#[tokio::test]
async fn a_stale_removal_never_costs_the_report_of_what_was_written() {
    let scratch = scratch_dir("backup-stale-removal");
    let dir = scratch.path();
    back_up_once(&TruncatedSource, "reddit-main", dir).await;

    let outcome = run_job(&ShapeBrokenSource, "reddit-main", dir, WriteMode::Live)
        .await
        .unwrap();

    // The raw half landed, so it is reported; an `Err` would leave the merged manifest
    // describing the previous run's file.
    assert!(
        outcome
            .written
            .iter()
            .any(|e| e.path == "raw/reddit-main.json"),
        "the written raw half is always reported"
    );
    assert!(outcome.failure.is_some(), "the shape break is reported");
    assert!(!dir.join("normalized/reddit-main.json").exists());
}

#[tokio::test]
async fn a_stale_removal_that_fails_reports_it_without_losing_the_write() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = scratch_dir("backup-stale-removal-fails");
    let dir = scratch.path();
    let normalized = dir.join("normalized");
    back_up_once(&TruncatedSource, "reddit-main", dir).await;
    // A read-only parent makes the unlink fail while leaving the file readable.
    std::fs::set_permissions(&normalized, PermissionsExt::from_mode(0o500)).unwrap();

    let outcome = run_job(&ShapeBrokenSource, "reddit-main", dir, WriteMode::Live)
        .await
        .unwrap();
    std::fs::set_permissions(&normalized, PermissionsExt::from_mode(0o700)).unwrap();

    assert!(
        outcome
            .written
            .iter()
            .any(|e| e.path == "raw/reddit-main.json"),
        "the raw half is still reported"
    );
    let reason = outcome.failure.expect("the removal failure is reported");
    assert!(reason.contains("removing stale"), "{reason}");
    // The file is still there, so its entry must not be dropped.
    assert!(outcome.removed.is_empty(), "{:?}", outcome.removed);
    scratch.close().unwrap();
}

#[test]
fn a_write_that_fails_partway_still_reports_the_files_it_replaced() {
    let scratch = scratch_dir("backup-partial-write");
    let dir = scratch.path();
    // Block the second file by putting a regular file where its directory must go.
    std::fs::create_dir_all(dir.join("raw")).unwrap();
    std::fs::write(dir.join("normalized"), "in the way").unwrap();

    let mut written = Vec::new();
    let err = write_files(
        dir,
        &[
            json_file("raw/pinboard.json", "[1]"),
            json_file("normalized/pinboard.json", "[]"),
        ],
        &mut written,
    )
    .unwrap_err();

    assert!(format!("{err:#}").contains("normalized"), "{err:#}");
    // The first file was replaced before the failure, so it is reported, or the merged
    // manifest keeps its old entry.
    assert_eq!(written.len(), 1);
    assert_eq!(written[0].path, "raw/pinboard.json");
}

#[test]
fn a_partial_file_stays_marked_after_a_later_clean_run_of_another_target() {
    let scratch = scratch_dir("backup-partial-flag");
    let dir = scratch.path();
    touch(dir, "raw/github-main.json");
    touch(dir, "raw/pinboard.json");
    let entry = |path: &str, unusable: Option<&str>| ManifestEntry {
        path: path.into(),
        items: Some(1),
        pages: None,
        bytes: 2,
        generated_at: String::new(),
        unusable: unusable.map(str::to_owned),
    };

    write_manifest(
        dir,
        &[entry(
            "raw/github-main.json",
            Some("stopped at the page cap"),
        )],
        &[],
        &strings(&["github[main]"]),
        "2026-08-01T00:00:00Z",
    )
    .unwrap();

    // A clean `backup pinboard` rewrites `complete`/`failed`, so only a per-entry flag
    // still marks github's file partial.
    write_manifest(
        dir,
        &[entry("raw/pinboard.json", None)],
        &[],
        &[],
        "2026-08-29T00:00:00Z",
    )
    .unwrap();

    let m: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(m["complete"], true, "this run had no failures");
    let github = m["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == "raw/github-main.json")
        .unwrap();
    assert_eq!(github["unusable"], "stopped at the page cap");
}

#[test]
fn probe_creates_nothing_and_reports_a_missing_directory() {
    let scratch = scratch_dir("backup-probe");
    let dir = scratch.path();

    probe_writable(dir).unwrap();
    assert_eq!(
        std::fs::read_dir(dir).unwrap().count(),
        0,
        "the probe file is removed"
    );

    // A missing directory is healthy, as `backup` creates it, but the probe must not: run
    // as root against the NixOS default, it would leave a root-owned
    // /var/lib/saved-bookmark-sync where systemd manages a symlink into /var/lib/private.
    let missing = dir.join("nested");
    assert_eq!(probe_writable(&missing).unwrap(), DirProbe::WillBeCreated);
    assert!(!missing.exists(), "the probe must not create it");

    // A typo'd path, whose parent is missing too, is a real failure.
    probe_writable(&dir.join("no/such/parent")).unwrap_err();
}

/// A link to itself can't be followed, whoever runs the test.
#[test]
fn a_parent_that_cannot_be_looked_at_is_not_called_missing() {
    let scratch = scratch_dir("backup-unknowable-parent");
    let parent = scratch.path().join("loop");
    std::os::unix::fs::symlink(&parent, &parent).unwrap();
    let error = check_backup_dir(&parent.join("backup")).unwrap_err();
    let error = format!("{error:#}");
    assert!(error.contains("checking"), "{error}");
    assert!(!error.contains("does not exist"), "{error}");
}

#[test]
fn a_directory_path_that_is_something_else_is_refused() {
    let scratch = scratch_dir("backup-not-a-dir");
    let file = scratch.path().join("file");
    std::fs::write(&file, "in the way").unwrap();
    let dangling = scratch.path().join("dangling");
    std::os::unix::fs::symlink(scratch.path().join("gone"), &dangling).unwrap();

    for path in [file, dangling] {
        for result in [check_backup_dir(&path), probe_writable(&path).map(drop)] {
            let err = result.unwrap_err();
            assert!(format!("{err:#}").contains("is not a directory"), "{err:#}");
        }
    }
}

#[test]
fn probe_refuses_a_directory_its_parent_would_not_let_backup_create() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = scratch_dir("backup-probe-parent");
    let parent = scratch.path().join("read-only");
    std::fs::create_dir(&parent).unwrap();
    std::fs::set_permissions(&parent, PermissionsExt::from_mode(0o500)).unwrap();
    let probed = probe_writable(&parent.join("backup"));
    std::fs::set_permissions(&parent, PermissionsExt::from_mode(0o700)).unwrap();

    let err = probed.unwrap_err();
    assert!(format!("{err:#}").contains("cannot be created"), "{err:#}");
    scratch.close().unwrap();
}

#[test]
fn a_non_array_json_body_may_not_replace_a_snapshot() {
    let bad = BackupFile {
        path: "raw/pinboard.json".into(),
        kind: RawKind::Json,
        body: "<html>maintenance</html>".into(),
        count: Count::Items(0),
    };
    check_writable(&bad).unwrap_err();

    let empty_html = BackupFile {
        path: "raw/hackernews-me-favorites.html".into(),
        kind: RawKind::Html,
        body: "   \n".into(),
        count: Count::Pages(1),
    };
    check_writable(&empty_html).unwrap_err();

    let good = BackupFile {
        path: "raw/pinboard.json".into(),
        kind: RawKind::Json,
        body: "[]".into(),
        count: Count::Items(0),
    };
    check_writable(&good).unwrap();
}
