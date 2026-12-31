# CLAUDE.md

`saved-bookmark-sync` is a Rust CLI that syncs saved and favorited items from Reddit,
GitHub and HackerNews to Pinboard and linkding; its `cleanup` subcommand normalizes the
bookmarks there. Don't duplicate [README.md](README.md), which covers what it does,
authentication and usage.

The rules below are the ones no test or lint catches for a new change. Each names the hazard
and where the full reason lives; the module docs (`//!`) describe everything else.

## Commands

Run all tooling through the Nix dev shell so versions match the flake:

```sh
nix flake check                              # every check but those that need the internet or, on macOS, a Linux VM; CI's `flake` job
nix develop --command cargo build
nix develop --command cargo test
nix develop --command cargo test <name>      # single test
PROPTEST_CASES=10000 nix develop --command cargo test  # property tests past test_support::proptest_config's 64 cases
nix build .#checks.aarch64-darwin.<name> -L  # one check: package, network-tests, clippy, docs, dependencies (cargo-deny and cargo-machete), text (formatting, spelling, the Nix files, the workflows), nixos-module
nix build .#checks.aarch64-linux.linkding -L  # the linkding VM test, its API and our client (nix/tests/linkding.nix), which `nix flake check` skips on macOS
nix build .#checks.aarch64-linux.module -L  # likewise the VM test of the NixOS module's secrets, and of its units taking turns (nix/tests/module.nix)
nix develop --command cargo fmt
nix fmt                                      # formats the Nix files (nixfmt, via nixfmt-tree)
nix develop --command cargo mutants --in-diff <diff>  # mutation-tests the lines a diff file changes
nix develop --command cargo llvm-cov         # test coverage: CI fails below the share of lines that its `coverage` job names
nix develop --command cargo deny --locked check advisories  # known security holes: needs the internet, so CI's `lint` job
nix develop --command zizmor .github/        # likewise the audits of the workflows that ask GitHub, with a GH_TOKEN
```

**CI's `gate` job passes only if the others do**, and master requires it: a new job that must
pass goes in its `needs`, not in the ruleset. An exception to a check goes where the tool
reads it, as narrowly as it can be and with its reason: a word in `_typos.toml`, a dependency
cargo-machete can't see used in `ignored` under `[package.metadata.cargo-machete]`, an
advisory `ignore` in `deny.toml`.

**Prefer a lint to a rule here.** A rule that can be checked mechanically goes in
`Cargo.toml`'s `[lints.clippy]`, `clippy.toml` (`disallowed-methods`, `-types`, `-macros`),
a test or a CI check, with `#[expect(..., reason = "...")]` at a legitimate exception;
CLAUDE.md keeps only what none of those can catch; these house rules are checked already:

- Command output goes through [`src/stdout.rs`](src/stdout.rs) and messages through `log`:
  `print_stdout`, `print_stderr`, and `disallowed-methods` on `io::stdout` and `io::stderr`.
- The command line is parsed by `cli::parse_with`: `disallowed-methods`.
- A failure doesn't pass for "nothing there": `disallowed-methods` on `Result::ok` and
  `Result::unwrap_or_default`, which misses `if let Ok`, `let Ok(..) else`, `unwrap_or`,
  `flatten` over results and `Path::exists`. Where the run goes on, `log_context::ok_or_warn`.
- Clients start from `http::client_builder()` (timeouts, h2 pings, no proxy in a test):
  `disallowed-methods`, which misses `Client::default()` and `ClientBuilder::default()`.
- A test's directory comes from `test_support::scratch_dir`: `disallowed-methods`.
- An environment variable is read through `secrets::env_var`, which a test fakes with
  `FakeSecretEnv`: `disallowed-methods`, which can't see clap's own `env` reads, so a test
  parses with `test_support::parse_cli`, which drops them.
- Clap binds no `env` but `SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE`, so no secret skips its
  `SecretSpec`: `cli::tests::clap_reads_only_the_hook_variable`.
- reqwest uses native-tls with ALPN, since Reddit's edge 403s rustls's TLS fingerprint and
  a ClientHello with no ALPN (#78): `deny.toml` bans the `rustls` crate, and
  `http::net_tests::client_hello_offers_alpn_h2_and_http1` checks the ALPN.

## Cleanup

**A failed lookup is not a failed run**: `cleanup` runs on a timer, and one dead URL must
not wedge it in a failed state. `PassOutcome::into_result` is the one place the exit code is
decided; its doc gives the majority rule and why.

**A target whose occupant moves away is safe only through all three of `write_order`, the
`propagate_refusals` fixpoint, and the write loop marking a failed move's URL occupied and
re-closing that fixpoint.** Each has its own test; drop one and the others no longer protect
the record left behind. A ring of moves has no safe order, so it is refused, merging or not
(`HoldBacks::refuse_rings`).

**With merging off, the default, `cleanup` deletes only the old copy of a bookmark it
moved, and writes over none but the one it is changing.** So whatever a merge would absorb
is left alone before the fixpoint (`HoldBacks::leave_duplicates_alone`), no write goes to
a URL whose bookmark is still there (`may_write_over`), and a move is sent so that one
saved at its target meanwhile stays (`BookmarkStore::apply_move`). A new way to delete or
overwrite must ask `AccountState::on_duplicate`; the property test
`no_bookmark_is_lost_or_written_over` holds the driver to it. With merging on,
`a_merge_loses_no_text_and_settles` holds it to losing nothing the run read; one saved
meanwhile where another moves to is written over. A bookmark whose whole note Pinboard
can't take is left alone, merging or not (`note_cuts`).

**`Plan::Skipped` means no lookup was made.** A new pass returns it only for a bookmark it
never asked the source about, never for one the source answered; otherwise an unreachable
source looks healthy (`Plan`'s doc).

**`fit` and `post_add` must share `fitted_note`**, so the cleanup driver diffs a plan
exactly as Pinboard will store it; a note cut differently from how the store cuts it is
rewritten every run (`BookmarkStore::fit`, `PinboardClient::measured`). The one exception is
a blank title: `post_add` sends the address in its place and `fit` doesn't show it, or every
untitled bookmark would be rewritten for that alone (`PinboardClient::add_params`).

**`cleanup github` refreshes only what the tool wrote**: notes in `github_note`'s shape, the
base, language and owner tags of bookmarks with a configured account's base tag (by that
account's tag config), the title while it is still `owner/repo`, blank or its address, and
the star date while the title and notes are both still the tool's (`github::cleanup::run`).
Never widen that: a repo root may be another source's bookmark, like an HN story, or one a
rename merged a star into. A synced star's or gist's lone `<blockquote>` is the tool's
whatever it says; a Markdown quote, which only linkding stores and a user may have typed,
only while it is the current description (`github::cleanup::html_quotes`).

**A linkding bookmark is written by id, never re-added.** linkding has no conditional write,
so `linkding::cleanup` makes the read of a bookmark the last request before its PATCH or
DELETE, retries included, with the one merged into read just before a DELETE, and declines
(`WriteOutcome::Declined`) rather than lose something. A new check goes in `look`, before
those reads, so that every try makes it.
What a merge doesn't carry is checked up front by `BookmarkStore::absorb_objection`, so a
dry run shows it: a field `Bookmark` drops that a user can fill in belongs there.

**A tag of the tool's own is looked for by `BookmarkStore::tag_case`**, never with `==`,
`Tags::has` or `starts_with`: linkding ignores case and keeps the spelling it was given
first, and Pinboard takes two spellings for two tags.

**A note is converted only when it is what the source says today** (`CleanupPass::own_note`),
in whichever style or field. A field is cleared only when its text is stored whole in the
other in the same PATCH (`LinkdingClient::cleared_by`), so a new shape of note goes in
`own_note`, never in a looser comparison.

## Sources and sync

**A dedup key must survive cleanup's canonicalization**, or sync re-adds what cleanup moved
([`src/keys.rs`](src/keys.rs)). `HackerNewsKeys` keys a Reddit or GitHub article through
`RedditKeys` / `GitHubKeys`, so a change to either, or a new rewrite in `cleanup reddit` or
`cleanup github`, needs a matching key test, HN included. `cleanup reddit` compares URLs
by `RedditKeys::path_key`, which tells apart two spellings of one post: don't give it
`sync`'s key, which doesn't.

**To add a source**, implement `Source` ([`src/source.rs`](src/source.rs)), add its account
array and `config::Account` impl to `config.rs`, and implement `SourceAccount`
([`src/jobs.rs`](src/jobs.rs)), the one trait `sync`, `backup` and `doctor` use.

**linkding overwrites on a POST whose URL it holds**, by its own idea of the same URL, with
no way to ask it not to. Every new bookmark goes through `LinkdingClient::add`, which
checks `clash_key` first; that must match at least whatever linkding's `normalize_url`
does. [`src/linkding/url_pairs.json`](src/linkding/url_pairs.json) holds both to that, the
VM test reading linkding's, so a spelling found to differ goes there.

**`import` warns of what `cleanup` will undo**, from its own list of the tags each cleanup
writes, removes or goes by (`SourceTags` in
[`src/import/warnings.rs`](src/import/warnings.rs)). A cleanup that changes one of those, or
how it moves notes or dates bookmarks, needs the same there and a case in
[`src/commands/net_tests/imported.rs`](src/commands/net_tests/imported.rs).

## Secrets, errors and the hook

**A secret is read only through a `SecretSpec`**, not `secrets::env_var`, and never from a
variable no config names: one read by default stands in for every account. A new secret key
goes in `Config::check_secret_settings`, and its `*_file` in `secretFiles` in
[`nix/module.nix`](nix/module.nix), which passes each as a systemd credential's *path*,
keeping values out of the unit environment.

**A message names the setting a secret came from, never its value**
(`secrets::ConfiguredSecret`). A response body goes into an error only through
`http::error_with_body` and into the log only through `http::log_body_at_debug`, each given
the client's secrets to `http::redact`; Pinboard text goes through
`pinboard::redacted_error`, which also strips the token's percent-encoded form and any
`auth_token=` value, so a new Pinboard error path must use it.

**A message doesn't start with the destination or source account it is about**: the logger
does that ([`src/log_context.rs`](src/log_context.rs)), the destination first. Run new work
on one inside `log_context::naming_destination` or `on_destination`, or `naming_source`;
`DestinationClient` and `SourceClient` panic outside them in a debug build, but a client used
directly doesn't. The sentence itself names the service only where it states that service's
limit, rule or behaviour ("over linkding's 2048 characters", "GitHub rate limit exhausted"),
not as the place ("reading posts/all").

**Never put a request URL with a query into a message**: Pinboard's `auth_token` rides in
it, and `reqwest::Error` prints the URL in `Display` and `Debug`. `RetryingClient::send`
strips it; a new error path must too.

**`cleanup` entry points return `Result<(), SourceError>`, not `anyhow::Result`**:
flattening loses `Halt::Reauth`, so `hook::handle_source_err` never fires the hook.

**`cleanup`, `sync --all` and `backup --all` read `SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE`
themselves** (`hook::on_auth_failure_from_env`): [`nix/module.nix`](nix/module.nix) sets
`onAuthFailure` only in the unit environment, never the generated TOML, so dropping one of
those lookups leaves that timer's hook dead.

**A Reddit 403 is classified by its body, not its status alone** (`reddit::reddit_body`,
`reddit::edge_page`): the edge's "blocked by network security" page arrives with a valid
cookie (#78), so it must not fire the hook.

## Gotchas

- **The package build skips `net_tests`, and the check `network-tests` runs them**: some have
  short time limits, on which a busy host that builds the package shouldn't fail. So a test
  that needs a socket goes in a `net_tests` module, and one outside must stay hermetic. The
  check's sandbox has a loopback but no internet and no name lookup, so a test reaches only
  a server it starts. On macOS the connections take ports from the whole machine, so
  [`flake.nix`](flake.nix) runs those tests in two halves there; run single tests while
  working, or the same halves. Reproduce a build-only proptest failure with
  `PROPTEST_RNG_SEED=1 nix develop --command cargo test`.
- **[`tests/program`](tests/program/main.rs) starts the built program**, on Linux against
  every service, through a proxy that knows their hosts: a new host goes in its `HOSTS`. Its
  `net_tests` need a socket too, and `support::Scratch` is its `scratch_dir`.
- **No paused clock under a real socket**: `start_paused` auto-advances whenever the runtime
  idles on I/O, so a timer live during a request fires early, unless that firing is what the
  test expects. Run the fetch inside `http::recording_waits` and send a client's new pause
  through `http::sleep`; otherwise a `net_tests` case against a dead port sleeps the real
  ~2.5-minute `CONNECT_BACKOFF`.
- **Nix sees only git-tracked files**: when dev-shell `cargo` passes but `nix flake check`
  says `file not found`, `git add` the new file, or add it to
  [`nix/package.nix`](nix/package.nix)'s fileset if it is outside `src/` and `tests/`.
