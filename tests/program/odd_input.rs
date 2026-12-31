//! What the program makes of arguments, files and an environment it can't use. No run here
//! connects to anything, so these tests need no network.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use crate::support::{Output, SECRET, Scratch, set_mode};

const NOT_TEXT: &[u8] = b"MADEUPSECRET \xff";

fn not_text() -> &'static OsStr {
    OsStr::from_bytes(NOT_TEXT)
}

/// What is printed without reading any setting.
const PRINTING: [&str; 5] = [
    "--help",
    "man",
    "completions bash",
    "config example",
    "config check empty.toml",
];

const DOCTOR_WITHOUT_ANYTHING: &str = "\
✗ pinboard — missing Pinboard token (set a `[[pinboard]]` entry's `token`, `token_env` or `token_file`)
- reddit — no accounts configured
- github — no accounts configured
- hackernews — no accounts configured
";

#[test]
fn without_a_command_it_explains_itself_on_stderr() {
    let scratch = Scratch::new();
    let finished = scratch.run("");
    assert_eq!(finished.code, Some(2));
    assert_eq!(finished.stdout, "");
    let help = scratch.run("--help").succeeded();
    assert_eq!(finished.stderr, help.stdout);
}

#[test]
fn an_argument_it_does_not_take_is_named() {
    let scratch = Scratch::new();
    for (args, error) in [
        ("bogus", "error: unrecognized subcommand 'bogus'"),
        (
            "doctor --bogus",
            "error: unexpected argument '--bogus' found",
        ),
        ("sync reddit --limit some", "error: invalid value 'some'"),
    ] {
        let finished = scratch.run(args);
        finished.assert_refused(2, "For more information, try '--help'.");
        assert!(finished.stderr.starts_with(error), "{}", finished.stderr);
    }
}

#[test]
fn an_argument_that_is_not_text_is_refused_without_quoting_it() {
    let scratch = Scratch::new();
    for args in [
        [OsStr::new("doctor"), OsStr::new("--config"), not_text()].as_slice(),
        &[
            OsStr::new("sync"),
            OsStr::new("reddit"),
            OsStr::new("--reddit-cookie"),
            not_text(),
        ],
    ] {
        let finished = scratch.program(args).run();
        finished.assert_refused(2, "For more information, try '--help'.");
        let error = "error: invalid UTF-8 was detected in one or more arguments\n";
        assert!(finished.stderr.starts_with(error), "{}", finished.stderr);
    }
}

#[test]
fn a_config_it_cannot_use_is_an_error_that_says_where() {
    let scratch = Scratch::new();
    std::fs::create_dir(scratch.path("folder.toml")).unwrap();
    scratch.write("unreadable.toml", "");
    set_mode(&scratch.path("unreadable.toml"), 0);
    scratch.write("binary.toml", NOT_TEXT);
    scratch.write(
        "broken.toml",
        format!("[[pinboard]]\ntoken = \"u:{SECRET}\n"),
    );
    scratch.write(
        "mistyped.toml",
        format!("[[pinboard]]\ntokn = \"u:{SECRET}\"\n"),
    );
    scratch.write("old.toml", format!("[pinboard]\ntoken = \"u:{SECRET}\"\n"));
    for (file, error) in [
        (
            "missing.toml",
            "reading config file missing.toml: No such file or directory (os error 2)",
        ),
        (
            "folder.toml",
            "reading config file folder.toml: Is a directory (os error 21)",
        ),
        (
            "unreadable.toml",
            "reading config file unreadable.toml: Permission denied (os error 13)",
        ),
        (
            "binary.toml",
            "reading config file binary.toml: stream did not contain valid UTF-8",
        ),
        (
            "broken.toml",
            "parsing config: line 2, column 24: invalid basic string, expected `\"`",
        ),
        (
            "mistyped.toml",
            "parsing config: line 2, column 1: unknown field `tokn`, expected one of `name`, \
             `token`, `token_env`, `token_file`, `rate_limit_secs`, `public`, `toread`, `limit`, \
             `use_post_date`, `post_date_max_age_days`, `cleanup_stale_to_now`, \
             `merge_duplicates`, `override`; in `pinboard`",
        ),
        (
            "old.toml",
            "parsing config: line 1, column 1: `[pinboard]` is now a list, one entry per \
             account: write `[[pinboard]]`; in `pinboard`",
        ),
    ] {
        for args in [
            format!("--config {file} doctor"),
            format!("config check {file}"),
        ] {
            let finished = scratch.run(&args);
            finished.assert_refused(1, &format!("ERROR {error}"));
        }
    }
}

#[test]
fn an_empty_config_is_one_without_accounts() {
    let scratch = Scratch::new();
    scratch.write("empty.toml", "");
    let doctor = scratch.run("--config empty.toml doctor");
    assert_eq!(doctor.code, Some(1), "{doctor:#?}");
    assert_eq!(doctor.stdout, DOCTOR_WITHOUT_ANYTHING);

    let needs_account = "requires a --config with at least one configured account";
    scratch
        .run("--config empty.toml sync --all")
        .assert_refused(1, &format!("ERROR --all {needs_account}"));
    scratch
        .run("--config empty.toml cleanup --all")
        .assert_refused(1, &format!("ERROR cleanup --all {needs_account}"));
}

#[test]
fn the_example_config_is_one_it_accepts() {
    let scratch = Scratch::new();
    let example = scratch.run("config example").succeeded();
    scratch.write("example.toml", example.stdout);
    let checked = scratch.run("config check example.toml").succeeded();
    assert_eq!(
        checked.stdout,
        "example.toml: OK (1 reddit, 1 github, 1 hackernews account(s); 1 pinboard, 1 linkding \
         destination(s))\n"
    );
    assert_eq!(checked.stderr, "");
}

#[test]
fn a_broken_dotenv_fails_a_run_and_nothing_that_only_prints() {
    let scratch = Scratch::new();
    scratch.write("empty.toml", "");
    let printed = PRINTING.map(|args| scratch.run(args).succeeded());
    let cannot_parse = "line 2 can't be parsed: look for a missing `=`, a key that doesn't start \
                        with a letter or `_` or has anything but letters, digits, `_` and `.`, an \
                        unquoted space, a quote or `${` left open, or an unknown `\\` escape";
    for (file, second_line, error) in [
        (".env", b"TOKEN \"MADEUPSECRET".as_slice(), cannot_parse),
        ("../.env", b"TOKEN \"MADEUPSECRET", cannot_parse),
        (
            ".env",
            b"TOKEN=MADEUPSECRET\xff",
            "line 2: stream did not contain valid UTF-8",
        ),
        (
            ".env",
            b"TOKEN=MADEUPSECRET\0",
            "line 2 has a NUL byte, which no variable can hold",
        ),
    ] {
        scratch.write(file, [b"FINE=1\n", second_line, b"\n"].concat());
        let path = scratch.path(file).canonicalize().unwrap();
        scratch
            .run("--config empty.toml doctor")
            .assert_refused(1, &format!("ERROR loading {}: {error}", path.display()));
        for (args, before) in PRINTING.iter().zip(&printed) {
            assert_eq!(scratch.run(args), *before, "{args}");
        }
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn a_dotenv_in_the_folder_above_is_read() {
    let scratch = Scratch::new();
    scratch.write("empty.toml", "");
    scratch.write("../.env", "SAVED_BOOKMARK_SYNC_CONFIG=empty.toml\n");
    let finished = scratch.run("doctor");
    let loaded = "INFO  loaded config empty.toml: ";
    assert!(finished.stderr.contains(loaded), "{}", finished.stderr);
}

#[test]
fn a_variable_that_is_not_text_is_named_and_not_quoted() {
    let scratch = Scratch::new();
    let run_with = |variable: &str, args: &str| {
        let program = scratch.program(args.split_whitespace());
        program.env(variable, not_text()).run()
    };

    run_with("SAVED_BOOKMARK_SYNC_CONFIG", "doctor").assert_refused(
        1,
        "ERROR the environment variable SAVED_BOOKMARK_SYNC_CONFIG is not valid UTF-8",
    );

    let hook = run_with("SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE", "sync github");
    hook.assert_refused(2, "For more information, try '--help'.");
    let error = "error: the environment variable SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE is not \
                 valid UTF-8\n";
    assert!(hook.stderr.starts_with(error), "{}", hook.stderr);

    scratch.write("token.toml", "[[pinboard]]\ntoken_env = \"TOKEN\"\n");
    let token = run_with("TOKEN", "--config token.toml doctor");
    assert_eq!(token.code, Some(1), "{token:#?}");
    assert_eq!(token.stdout, DOCTOR_WITHOUT_ANYTHING);
    let warning = "WARN  pinboard: a `[[pinboard]]` entry's `token_env` names one that can't be \
                   read: the environment variable TOKEN is not valid UTF-8\n";
    assert!(token.stderr.contains(warning), "{}", token.stderr);

    scratch.write("empty.toml", "");
    let unrelated = run_with("UNRELATED", "--config empty.toml doctor");
    assert_eq!(unrelated, scratch.run("--config empty.toml doctor"));
}

#[test]
fn a_reader_that_leaves_early_changes_nothing_else() {
    let scratch = Scratch::new();
    scratch.write("empty.toml", "");
    for args in PRINTING
        .iter()
        .chain(&["--config empty.toml doctor", "bogus"])
    {
        let read = scratch.run(args);
        let run_unread = |output| {
            let program = scratch.program(args.split_whitespace());
            program.unread(output).run()
        };
        let stdout_closed = run_unread(Output::Stdout);
        assert_eq!(stdout_closed.code, read.code, "{args}: {stdout_closed:#?}");
        assert_eq!(stdout_closed.stderr, read.stderr, "{args}");

        let stderr_closed = run_unread(Output::Stderr);
        assert_eq!(stderr_closed.code, read.code, "{args}: {stderr_closed:#?}");
        assert_eq!(stderr_closed.stdout, read.stdout, "{args}");
    }
}

#[test]
fn a_backup_folder_it_cannot_write_is_refused_before_anything_is_read() {
    let scratch = Scratch::new();
    scratch.write(
        "linkding.toml",
        format!("[[linkding]]\nurl = \"https://links.invalid\"\ntoken = \"{SECRET}\"\n"),
    );
    scratch.write("file", "kept");
    std::fs::create_dir(scratch.path("locked")).unwrap();
    set_mode(&scratch.path("locked"), 0o500);
    let files = scratch.files();
    for (folder, error) in [
        (
            "file",
            "backup directory file exists but is not a directory",
        ),
        (
            "locked",
            "creating backup temp file in locked: Permission denied (os error 13)",
        ),
        (
            "locked/new",
            "creating locked/new: Permission denied (os error 13)",
        ),
        (
            "no/such",
            "backup directory no/such cannot be created: no does not exist",
        ),
    ] {
        scratch
            .run(&format!(
                "--config linkding.toml backup linkding --out {folder}"
            ))
            .assert_refused(1, &format!("ERROR {error}"));
    }
    assert_eq!(scratch.files(), files);
    assert_eq!(std::fs::read(scratch.path("file")).unwrap(), b"kept");
}
