# Changelog

All notable changes to this project are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

To upgrade from 0.7.0, go through the **Breaking** entries below, run `config check` on the
new config, and then `doctor`, which reads every account: `config check` doesn't notice one
with no credential.

### Added

- Several Pinboard accounts, one `[[pinboard]]` entry each. `sync`, `cleanup`, `backup`
  and `doctor` cover them all; `--destination NAME` narrows `sync` and `cleanup` to one,
  and `backup pinboard NAME` a backup.
- `sync`, `cleanup`, `backup` and `doctor` cover linkding: a `[[linkding]]` entry per user,
  with its `url`, token, and `note_field`, `quote_style` and `page_copies` for how to write.
  After a change to one of the first two, `cleanup` converts the tool's own notes. It needs
  linkding 1.45.0 or newer, except for `backup`.
- `import --from NAME --to NAME` copies a Pinboard account's bookmarks into a linkding,
  leaving those it already has. The entry's `import` table, or a flag, changes what goes
  where.
- `[defaults.pinboard]` and `[defaults.linkding]`, for settings every entry of one shares.
- A destination entry's `override` beats the sources' own settings, for every source or
  for one: `override = { public = false, github = { public = true } }`.
- `token_env`, `cookie_env` and `username_env` name the environment variable an account's
  secret is in, and `username_file` a file holding the username.
- The NixOS module loads every `*_file` in `settings` as root, so a root-only secret works.
- `sync` names, with `-v`, the bookmark it left an item out for, if that is at another URL.
- Each release has a program for ARM Linux and for Macs with Apple silicon too.

### Changed

- **Breaking:** the tool is renamed from `pinboard-sync` to `saved-bookmark-sync`. Change:
  - the command, the release file, and the flake input's URL.
  - `PINBOARD_SYNC_*` variables to `SAVED_BOOKMARK_SYNC_*`, in a hook's command too. The
    old ones are ignored without a warning.
  - `pinboard_sync` in `RUST_LOG` to `saved_bookmark_sync`.
  - on NixOS, `pinboard-sync` in `services`, in `nixosModules` and in the names of the
    units, also those ending in `-cleanup` and `-backup`.
  - what reads `/var/lib/pinboard-sync`: the state directory is
    `/var/lib/saved-bookmark-sync`. The next backup writes a whole new snapshot there. To
    keep the old folder's files, run this as root after deploying and before that backup:

    ```sh
    mv -T /var/lib/private/pinboard-sync /var/lib/private/saved-bookmark-sync &&
      rm /var/lib/pinboard-sync
    ```
- **Breaking:** the config's `[pinboard]` table is a list: write `[[pinboard]]`, or
  `settings.pinboard = [ { ... } ]` in the NixOS module. The old form is an error.
- **Breaking:** no secret is read from the environment unless the config names the
  variable. For `PINBOARD_TOKEN`, `REDDIT_USERNAME`, `REDDIT_COOKIE`, `GITHUB_TOKEN` and
  `HN_USERNAME`, set the account's `token_env`, `cookie_env` or `username_env`; for their
  `_FILE` forms, its `*_file`.
- **Breaking:** setting one secret both inline and by `*_file` is an error.
- **Breaking:** the NixOS units don't start if a `*_file` in `settings` is missing. For a
  secret you load with your own `LoadCredential`, give the original file's path instead.
- **Breaking:** two GitHub accounts named like `personal` and `personal-gists` are a config
  error: rename one. Both backed up to `raw/github-personal-gists.json`, so one of the two
  snapshots was lost.
- **Breaking:** `on_auth_failure` in `[defaults.hackernews]` is a config error: remove it.
  It never ran, as nothing HackerNews is asked for needs a login.
- **Breaking:** `cleanup` leaves bookmarks that would end up at one URL alone, and reports
  them. To merge them as before, which deletes all but one, set `merge_duplicates = true` on
  the destination or pass `--merge-duplicates`.
- **Breaking:** `backup` refuses a flag for another user than the account whose files it
  would write: a username, or a Pinboard token, that isn't the account's. Give that user an
  entry of their own. If the account's own setting can't be read, it refuses the flag once
  the account has files in the backup directory.
- **Breaking:** with several accounts of a source, `backup` takes `--github-token`,
  `--reddit-username`, `--reddit-cookie` and `--hn-username` only beside an account's name.
  `sync <source> --all` and `backup <source> --all` refuse them then.
- **Breaking:** `tag_media_types` takes only `image` and `video`. Anything else is a config
  error; it was ignored.
- **Breaking:** the NixOS module refuses a `token` or `cookie` written in `settings`, which
  puts it in the world-readable Nix store. Use `*_file` or `*_env`, and replace that secret.
- **Breaking:** the NixOS module refuses `settings.backup.directory`, which it ignored: set
  `backup.directory`. It also refuses `sync` or `cleanup` with no enabled source account,
  whose every run failed, and a `backup.directory` with `..` in it.
- On NixOS, the timers' default times no longer coincide: `backup` runs daily at 00:10 and
  `cleanup` on Mondays at 00:20, both at midnight before. With systemd 258 or later, the
  units also run one at a time, whatever their schedules. A rebuild doesn't stop a run.
- The NixOS module warns of a source's `*_env` key when `environmentFile` isn't set.
- Every log line about a destination or a source's account starts with its name, such as
  `pinboard:` or `linkding[home]: github[work]:`.
- A dry run's listing has the destination as a heading.
- A failed run's last line names the accounts and destinations.
- An account with no name is `github`, no longer `github[default]`, in the log and in the
  `failed` list of a backup's manifest.
- When Pinboard refuses to list an account, as it does within five minutes of the last time,
  a run waits up to five minutes and goes on. It gave up after 30 seconds.
- `config check`, and the log line for a loaded config, also count the `[[pinboard]]` and
  `[[linkding]]` entries.
- A config error about a value names its key as well as its line.
- `doctor` prints `github[work]`, no longer `github [work]`.
- The `dedup_key` in a backup's `normalized` files is another for a Reddit post or comment,
  and for a favorited story whose article's URL has a query, a port, a capital in its path
  or a `#!` or `#/` route, or is a `youtu.be` link.

### Removed

- **Breaking:** the NixOS options `pinboardTokenFile`, `redditUsernameFile`,
  `redditCookieFile`, `githubTokenFile` and `hnUsernameFile`: set the `*_file` key in
  `settings`.

### Fixed

- `sync hackernews` no longer skips a story whose article differs from a saved one only in
  the query, such as `?id=1` and `?id=2`, the case of its path, the port or a `#!` route. The
  first runs add the skipped ones they come across; `sync hackernews --limit all` adds all,
  and brings back favorites you deleted, so look at its `--dry-run` first. An article you
  saved yourself under another such spelling is added once more.
- `sync hackernews` no longer takes a saved link to one comment within a discussion, such as
  `item?id=42#101`, for the discussion.
- `cleanup hackernews --link-discussions` no longer links the discussion of another page of
  the same site.
- `sync` no longer adds a Reddit post or comment beside another link to it, such as
  `redd.it/<id>` or a permalink with no title or an old one.
- `sync hackernews` no longer takes two Reddit share links, such as `/r/rust/s/AbC` and
  `/r/rust/s/abc`, for one.
- `cleanup reddit` no longer gives a comment linked as `/comments/<post>//<comment>/` the
  note, tags and date of its post. What an earlier run wrote there, such as the post's text
  or author tag, stays: remove it by hand.
- `sync hackernews` and `backup hackernews` warn of favorites Algolia doesn't return, which
  were left out with nothing said, and `sync` reads on past a page of only those. If none
  comes back, the backup fails and the last good one stays.
- `sync github` and `backup github` fail when GitHub links to a next page in a way they
  can't read. They took the pages so far for the whole list.
- `sync reddit` and `backup reddit` read past an empty page of the saved listing that has
  more after it, and fail on an answer with no listing in it. Both passed for its end.
- A backup counts as incomplete, as one at the page cap does, when a source's pages lead
  back to one already read, or a Hacker News page to another site.
- A bookmark for which Pinboard answers `false` or `null` instead of a text, such as an empty
  title, no longer fails every command.
- `cleanup` can write a Pinboard bookmark that has no title, which Pinboard refuses: when it
  changes one, it gives it its address as title. Such a write failed on every run. A merge
  prefers a duplicate's real title to such an address, and `cleanup github` replaces it on a
  star or gist that `sync` wrote.
- `cleanup` waits `rate_limit_secs` before a delete on Pinboard too, as Pinboard asks, so a
  run that moves or merges many bookmarks takes longer.
- A redirect from Pinboard's API is an error. It was followed, which told the server it led
  to the token, and that server's answer to a write passed for Pinboard's.
- `sync` no longer overwrites a bookmark saved by hand while it was running.
- `sync` no longer loses the bookmarks a failing Pinboard didn't take: it retries a
  failure right after the next success, and after three in a row goes on only if Pinboard
  takes the newest one.
- `cleanup` no longer repeats a note's text when it merges two bookmarks whose notes differ
  only in their line ends, as after saving one in a browser.
- `cleanup` no longer drops a paragraph that repeats within a note, such as the closing
  fence of a code block, when it merges that bookmark into another.
- `cleanup` no longer writes over or deletes the wrong one of two Pinboard bookmarks whose
  URLs differ only in spelling, such as `/é/` and `/%C3%A9/`: it leaves both alone.
- `cleanup` leaves bookmarks that would move onto each other's URLs, such as two repos that
  swapped names, where they are and names them. One was lost if a write failed midway.
- `cleanup github` keeps a note `sync` wrote as it is once you add words after its homepage
  or its list of files. It replaced the note, words and all.
- `cleanup` changes a Pinboard bookmark under the spelling it was saved with, such as
  `https://example.com` with no slash. It could add a second one beside it.
- `cleanup` no longer replaces or empties a note that starts with a link to its own GitHub
  repo or Reddit post, if that link has a `?` or `#` part.
- `cleanup` leaves a Pinboard bookmark alone, and names it on every run, when its note is
  too long for Pinboard's API. Any change, even of a tag, cut off the end of the note.
- `cleanup hackernews` leaves a bookmark alone when its note has no room for the `HN Link:`
  line. It moved a story to its article, or dropped the `find-hn` tag, without the line.
- `cleanup github` keeps the query and fragment of a GitHub page that is no repo, such as
  `github.com/topics/rust?l=go`. Without them, two such bookmarks became one URL.
- `cleanup reddit` leaves bookmarks on Reddit's other sites alone, such as
  `developers.reddit.com`. It moved them to `old.reddit.com`, where the pages don't exist.
- `cleanup hackernews` keeps the title of a story that Hacker News gives none for. It wrote
  `HN: story by <user>` over it.
- `cleanup hackernews` leaves a link to a comment within a discussion page alone, such as
  `item?id=42#101`. It moved the bookmark to the story's article.
- `doctor` fails for a backup directory that is something else, such as a file, or that
  `backup` couldn't create.
- A `backup` that is killed, or finds the disk full, no longer leaves a manifest saying the
  snapshot is complete: `complete` is false from the start of a run until its end.
- `backup` no longer overwrites a good snapshot with an incomplete read, such as one that
  stopped at a page cap, or one in an unknown shape. That read goes in `incomplete/` beside
  it, or nothing is written.
- `backup` fails, and keeps the last snapshot, when an account that had bookmarks answers
  with none. The error says how to accept it if you did delete them all.
- An empty `SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE`, or `--on-auth-failure ""`, leaves the hook
  to the config in every command. `sync` and `backup` ran no hook with it.
- The auth-failure hook's shell is stopped after 60 seconds. A hook that hung kept the run
  going for good. A program the shell started may go on, except on NixOS.
- The release's Linux binary runs on any x86_64 distribution. It needed a library from the
  Nix store, so it started almost nowhere.
- `backup` removes the temporary files that killed runs left in its directory.
- A `.env` with a NUL byte in a value is an error that names its line. Every command crashed
  and showed the value, `--help` included.
- `--help` no longer shows the hook command that the environment sets, which can hold a
  secret.
- `backup` warns when it can't read the last `manifest.json`. It dropped the other targets'
  entries with nothing said.
- A Reddit cookie with characters that no header can hold is an error that names the setting
  it came from.
- `sync hackernews` no longer adds an item beside a link to it with leading zeros, such as
  `item?id=0042`, and `cleanup hackernews` handles that link as any other.
- An environment variable that isn't valid UTF-8 is named in an error or a warning. It
  passed for one that isn't set, so a `.env` could replace it, and the config it named was
  left out.
- A redirect to Reddit's login page asks for a new cookie, and runs the hook, when its
  address has characters that aren't ASCII too. It passed for one that leads nowhere.
- `cleanup github` reports a repo whose address in GitHub's answer can't be read, and leaves
  its bookmark alone. It could write that address into the note.
- `sync` and `cleanup` warn of a date of a star or gist, and of a Hacker News item, that they
  can't read. They went on without it with nothing said.
- `sync`, `cleanup` and `doctor` fail when a source's pages lead back to one already read, or
  a Hacker News "More" link can't be followed. `sync` saved the pages so far, and later runs
  never came back for the rest.

## [0.7.0] - 2026-11-11

### Added

- `sync github` also syncs starred gists, on by default (`gists = false` turns it off),
  tagged like stars plus `github-gist`. Their tags and date have their own keys:
  `gist_tags`, `gist_tag_lang_prefix`, `gist_tag_author_prefix` and `gist_post_date`. The
  token needs no new permission.
- `cleanup github` moves gist bookmarks to `gist.github.com/<owner>/<id>` and refreshes
  the ones `sync github` wrote.
- GitHub stars get an `author:github:<owner>` tag; `tag_author_prefix = ""` turns it off.
- `cleanup reddit` adds the author, flair, media and comment tags `sync` writes to
  bookmarks that have no tag of that kind.
- `config check <file>` validates a config without contacting any service.
- A warning when an environment setting (`$GITHUB_TOKEN`, `$REDDIT_COOKIE_FILE`, ...)
  applies to several accounts of one source, since it outranks each account's own value.

### Changed

- **Breaking:** a flag given at two levels, such as `sync --dry-run reddit --dry-run` or
  `--config A sync reddit --config B`, is an error. Give each flag once.
- **Breaking:** a config is rejected, by `config check` too, when two accounts of a source
  would share a backup file name (two unnamed accounts, or names like `a.b` and `a/b`),
  when a `reddit_domain` isn't a bare host, when a configured tag or prefix has a comma,
  or when `[backup].directory` is blank.
- **Breaking:** `post_date_max_age_days = 0` with `cleanup_stale_to_now` is refused, in
  the config or from `cleanup`'s flags, and the error names where each half was set.
- **Breaking:** the flake is built with flake-parts. Its `flake-utils` input is now
  `flake-parts`, so a `follows` on it fails, and its `nixosModules` can be imported as
  before but no longer called as functions.
- **Breaking:** four flags are renamed: `--max-age-days` to `--post-date-max-age-days`,
  `--stale-to-now` to `--cleanup-stale-to-now`, `--link-tag` to `--tag-link`, and
  HackerNews' `--username` to `--hn-username`. The old names are refused, and `--help`,
  the completions and messages use the new names.
- The next `cleanup github` adds `author:github:<owner>` to each synced star, once.
- A long note keeps about twice as much text before it is cut: the request URL may now run
  to just under Pinboard's 8201-byte limit. Only the note is ever cut.
- The next `cleanup reddit` rewrites each cut self-post note once, to keep more of it.
- `-v` adds up wherever it is given, so `-v sync -vv` is `-vvv`.
- An empty `--out` is an error. It used to fall back to `[backup].directory`.
- A token or username set by flag, environment variable or inline config is trimmed of
  surrounding whitespace, as one read from a `*_FILE` already was.
- An `--all` run's per-account errors and the `--on-auth-failure` hook's messages go
  through the logger, as `ERROR ...` and `INFO ...` lines.
- `sync --help` describes `--on-auth-failure` in one line, and `--help` puts environment
  variables in backticks.
- `sync <source> --all` with no account of that source names the source.

### Removed

- The flake no longer has `x86_64-darwin` outputs, which nixpkgs 26.11 dropped.

### Fixed

- `cleanup reddit` reads the account's saved listing when Reddit blocks `/api/info`
  ([#89](https://github.com/thanegill/saved-bookmark-sync/issues/89)), and warns how many
  bookmarks the listing covered. The account needs its `username`.
- `cleanup github` rewrites only what `sync github` wrote, keeping hand-written notes and
  the title, tags and date of other repo bookmarks, and refreshes every `[[github]]`
  account's stars with that account's tags.
- `cleanup` moves a bookmark off a URL before writing another over it, so a failed move no
  longer loses the bookmark, unless the moves form a cycle such as a swap.
- When Pinboard rejects a `cleanup` write as too long (`414`), `cleanup` writes nothing,
  deletes nothing, and counts it refused rather than failed.
- A `cleanup` merge no longer deletes a bookmark whose note the merged record has no room
  for. The bookmark stays and is counted refused.
- A bookmark whose other fields leave no room for its note is written with as much of the
  note as fits, or none. One too long even with no note is not sent: `sync` fails it with
  its size and the limit, and `cleanup` refuses it before any write, `--dry-run` included.
- `cleanup` no longer rewrites a bookmark on every run because its note was stored cut,
  nor cuts a whole note to append text that would be cut off anyway.
- `cleanup_stale_to_now` re-dates a stale bookmark at most once per cap period.
- `sync reddit` matches a save on any configured `reddit_domain`, so a mirror outside
  reddit.com no longer re-adds every save on every run, and no save is re-added after
  `cleanup` moves it, written twice, or re-added while stored as Reddit's `over18` page.
- `sync hackernews` no longer re-adds a favorite linking a Reddit or GitHub page after
  `cleanup` moves it to its canonical URL, nor adds a duplicate of one whose GitHub link
  differs from a bookmark only by a doubled slash.
- `cleanup reddit` cleans bookmarks on every `[[reddit]]` account's `reddit_domain`, with
  that account's tags, leaving each on its domain, and merges a post stored on two.
  Accounts sharing a domain no longer undo each other's tags.
- `cleanup reddit` writes the base and subreddit tags as `sync` does: no empty tag, no
  bare subreddit tag when `tag_subreddit_prefix = ""`, and every entry of `tags`.
- Reddit items by a `[deleted]` author no longer get an `author:reddit:[deleted]` tag.
- Commas are slugged like spaces in derived tags, as in `reddit-flair:help-question`.
- `cleanup` no longer decodes HTML entities in stored titles on every run, and Reddit
  titles keep literal text like `&amp;`.
- `cleanup github` skips a repo GitHub refuses with a lasting 403 (a ToS block or
  unauthorized SSO) instead of counting a failed lookup every run.
- `cleanup github` drops every `.git` from a repo URL in one run, in any case (`Repo.GIT`,
  `repo.git.git`), and `sync` no longer duplicates a repo bookmarked as `owner//repo`.
- `cleanup github` leaves `github.com/<owner>/.git`, and a repo named `.` or `..`, alone
  instead of moving it to the owner's profile or GitHub's home page.
- `backup --all` fires the `PINBOARD_SYNC_ON_AUTH_FAILURE` hook, as `sync --all` does.
- `backup --all`, `backup <source> --all` and `sync <source> --all` go on when one account
  can't be built, and count it as failed.
- `sync <source> <account> --all` and `backup <source> <account> --all` are refused. They
  used to ignore the account.
- A `sync --all` run where an account fails and bookmarks fail to write reports both.
- `cleanup <source>` checks the GitHub token, Reddit cookie or `--tag-link` before reading
  `posts/all`, so a bad one no longer spends that rate-limited call.
- A response cut off mid-body from Reddit, HackerNews favorites or a GitHub `403`/`429` is
  reported as a read error, not as a parse error, changed markup or an expired cookie.
- A Pinboard delete retried after a lost response no longer fails on `item not found`.
- A repeated tag is sent to Pinboard once, so it no longer takes room from a long note.
- Dates are sent to Pinboard in UTC at whole seconds, the format its API documents.
- The NixOS module passes a `%` in `onAuthFailure`, `backup.directory` or a secret path
  through to the service as written.
- A Reddit cookie with a stray `;` (`abc;`) or doubled quotes (`""abc==""`) is sent as the
  session, without the stray `;` or the quotes.
- A missing Reddit or HackerNews username or Pinboard token names every setting it can
  come from, `*_FILE` variables included.
- A bad `--tag-link` is reported as the flag's error, no longer one that starts `config:`.
- Output piped to a reader that exits early, such as `config example | head`, no longer
  makes the command panic.
- `cleanup hackernews --link-discussions`, `sync` and `backup` skip a HackerNews id that
  isn't a number, with a warning.
- An error for an empty response body no longer ends in a dangling `: `.
- Reddit no longer pauses after its last saved page when the page cap stops it.
- A malformed `.env` fails `sync`, `cleanup`, `doctor` and `backup`, naming its line,
  instead of being skipped silently.

### Security

- Error excerpts and `-v` body logs redact the GitHub token and the Reddit cookie, as they
  already redacted the Pinboard token.

## [0.6.0] - 2026-10-25

### Added

- `-v` logs the full response body when an error quotes one, with the Pinboard token
  redacted.
- `-v` logs which protocol (HTTP/1.1 or HTTP/2) each response came over, naming only the
  host.

### Changed

- **Breaking:** `limit` / `--limit` take `auto` (default), `all` or a positive number;
  `0` is rejected. Replace `limit = 0` with `"auto"`, or delete it.
- Under `auto`, `sync` stops reading each source at the first page with nothing new;
  `all` reads every page. See the README for the known limits; `--limit all` fills any
  gap.
- GitHub stars are fetched 100 per page instead of 30.
- Every HTTP client now offers HTTP/2 and uses it where the server supports it.
  ([#91](https://github.com/thanegill/saved-bookmark-sync/issues/91))

### Fixed

- HackerNews `sync` no longer fetches every favorites page on every run.
- A HackerNews favorites `429` is retried once, only for a `Retry-After` of 2 minutes or
  less; otherwise the run fails as rate-limited.
- Pinboard errors redact the API token and quote at most one 300-byte line of the
  response.
- `sync` writes each source's new items oldest first, so an interrupted backfill
  finishes on the next run.
- HTTP connects time out after 30 s, so an unreachable host fails a request in about
  5.5 minutes instead of 15.
- GitHub, Algolia and Reddit errors quote at most one 300-byte line of the response.
- Only the first non-empty `reddit_session` in a Reddit cookie is sent, and empty
  `reddit_session` pairs are dropped.
- A Reddit cookie of only quotes, whitespace, `;` or `=` counts as no cookie.
- Reddit cookie messages name the setting the cookie came from.
- GitHub 401 errors name the setting the token came from.
- The missing Reddit cookie and GitHub token errors list every setting each can come from.
- A server that goes silent mid-request now times out after 60 s instead of hanging.
- A dead HTTP/2 connection is closed within about 50 s, so the retry reconnects.
- A host that stops responding for longer than a full connect backoff is given up for
  the rest of the run, so later requests to it fail immediately.

## [0.5.2] - 2026-10-24

### Fixed

- A config file that fails to parse no longer prints its own contents. The error used to
  quote the offending line, so a typo on an inline `token = "..."` or `cookie = "..."`
  line wrote that credential to stderr and the journal. It now reports the line, column
  and what is wrong (for example `parsing config: line 4, column 24: invalid basic
  string`) without quoting the line, and a value of the wrong type is named by its type,
  not quoted back. If a failed run was logged before this fix, rotate any credential on
  the line that logged error quoted.
  ([#84](https://github.com/thanegill/saved-bookmark-sync/issues/84))
- A config value that fails validation is no longer printed either, so a credential
  pasted into a tag, `reddit_domain`, or an account `name` or `username` stays out of the
  error. The error names the field by its position instead, such as
  `` `reddit[1].tags[1]` must not contain whitespace ``,
  `` `reddit[0].reddit_domain` contains a `/` `` or
  `github[2] has the same account name as github[0]`. The inline `token` and `cookie`
  values also show as `<redacted>` in any debug print of the config.
  ([#84](https://github.com/thanegill/saved-bookmark-sync/issues/84))
- The sample `on_auth_failure` hook in `config example` no longer suggests
  `systemctl --user`, which can't work under the NixOS module: the unit runs as a
  `DynamicUser` with no user session and allows no Unix sockets. The sample now POSTs the
  error to an ntfy.sh topic with `curl`, and a note explains the module's limits, points
  at its `onAuthFailure` option for calling curl by its store path, and warns that ntfy.sh
  topics are public, so the topic name should be long and random.
  ([#88](https://github.com/thanegill/saved-bookmark-sync/issues/88))

## [0.5.1] - 2026-10-24

### Fixed

- Reddit sync, backup and cleanup work again. Since 2026-10-21 Reddit's edge has refused
  (403, "blocked by network security") a TLS 1.3 connection that does not offer ALPN,
  which this client never did. Every HTTP client now offers ALPN `http/1.1`. Nothing changes in
  the config or the cookie.
  ([#78](https://github.com/thanegill/saved-bookmark-sync/issues/78))
- A failed Pinboard request (DNS failure, refused connection, timeout) no longer logs the
  Pinboard API token. The error used to include the full request URL, whose `auth_token`
  query parameter is the token; it now names only the endpoint. If a failed run was
  logged before this fix, rotate the token.
- A short DNS or network outage no longer fails a run. A request that could not connect
  (name resolution failed, or the connection was refused or failed its TLS handshake) is
  now retried after 5s, 10s, 20s, 40s and 80s, about 2.5 minutes of waiting in all,
  instead of the usual few seconds. Retries for HTTP 429 and 5xx responses are unchanged.
- An outage that lasts longer than that long retry window costs it once per account and
  service in a run (and once for Pinboard), not once per request. After one request has
  used up the whole 2.5 minutes, later requests from that same client fall back to the
  usual short retries, so a long outage partway through `cleanup` no longer turns into
  hours of waiting.
- **The auth-failure hook now runs under the NixOS module.** The hook was spawned as
  `sh -c`, looking `sh` up on `PATH`, and the module's units get only the NixOS service
  defaults there (coreutils, findutils, grep, sed, systemd). Every hook failed with
  `No such file or directory`, and an expired credential went unreported. The hook now
  runs under `/bin/sh`, as `system(3)` does, so the caller's `PATH` no longer matters.
  On a host without `/bin/sh` (NixOS's bashless profile), it falls back to `sh` from
  `PATH`. (#77)
- **A Reddit 403 that is Reddit's "blocked by network security" page is now reported as a
  block, not an expired cookie,** and no longer runs the `--on-auth-failure` hook: the
  page arrives with a valid `reddit_session`, so the hook was asking for a credential that
  isn't the problem. The error now says Reddit's edge blocked the request and points at
  [#78](https://github.com/thanegill/saved-bookmark-sync/issues/78). A block on `cleanup
  reddit`'s `/api/info` lookup stops it before anything is written, as an expired cookie
  does, but without the hook. Any other 401/403 is still treated as an expired cookie,
  including Reddit's "whoa there, pardner" network-policy page, which it serves for a junk
  credential; that error now also says the host's IP may be blocked if the cookie is
  fresh.
- **A Reddit cookie given as a bare `reddit_session` value now works.** It used to be
  sent as is, and Reddit doesn't recognise a session without its name. A value that
  doesn't already name a `reddit_session` cookie, at its start or after a `;`, is now sent
  as `reddit_session=<value>`, including one ending in base64 `=` padding.
  `reddit_session=<value>` and a whole copied `Cookie` header carrying it are sent
  unchanged; surrounding whitespace and one pair of surrounding double quotes are
  stripped. Other cookies with no `reddit_session` among them are sent unchanged with a
  warning, since naming them would only garble the header. A value that sets no session,
  such as a bare `reddit_session=`, now counts as no cookie, as a blank one does, so
  `cleanup reddit` reports the cookie missing instead of sending an empty session; the
  `.env.example` placeholder is now blank.
- **Reddit's redirect to its login page is now reported as a cookie it didn't accept,**
  instead of being followed. Reddit sends it to a request without a session it accepts,
  such as one with no cookie. Following it can reach a login page that answers 403, which
  then read as a 403 on the saved listing or `/api/info`, indistinguishable from an edge
  block. The error now says Reddit didn't accept the session cookie, and the
  `--on-auth-failure` hook still runs. Any other redirect fails as an ordinary error
  without the hook.

## [0.5.0] - 2026-09-01

### Added

- A `backup` subcommand that snapshots **every service** — the Pinboard account and each
  configured Reddit/GitHub/HackerNews account — into one directory: `raw/` holds each
  API response with every field intact (captured as text before parsing, so nothing the typed read path
  drops is lost — Pinboard keeps `meta`/`hash`, GitHub keeps the ~75 repo fields `sync`
  ignores, HackerNews keeps Algolia's `points`/`num_comments` plus the scraped favorites
  HTML), `normalized/` holds the same items in one uniform bookmark shape across all four,
  and `manifest.json` records the run — carrying `complete: false` and the failed targets
  when a target failed, since its files are then left over from an earlier run. Both halves
  come from a single traversal, so they always describe the same instant; Pinboard's
  `posts/all` is fetched **once** and feeds both, because it is rate-limited to one call
  per five minutes.

  `backup <target> [account]` narrows a run and `--all` covers everything; the directory
  comes from `--out DIR` or `[backup].directory`. Backing up a source never contacts
  Pinboard, so those targets take no Pinboard token. Each run replaces the previous
  snapshot in place (no pruning, no run directories — point a real backup tool at it for
  history); every file is written atomically at mode 0600, and a body that isn't a JSON
  array is refused rather than allowed to overwrite a good snapshot. The NixOS module
  gains a `backup` timer (`services.pinboard-sync.backup.{enable,schedule,directory}`)
  running it under the hardened service, writing into the service's `StateDirectory` by
  default.
- `doctor` now checks that a configured `[backup].directory` is writable, probing by
  creating and removing a file rather than reading permission bits (which get
  `DynamicUser`, ACLs and read-only mounts wrong). A misconfigured `StateDirectory` shows
  up here instead of as a quiet failure in the journal at the next timer firing.
- NixOS module: per-credential `*File` options — `pinboardTokenFile`,
  `redditUsernameFile`, `redditCookieFile`, `githubTokenFile`, `hnUsernameFile`. Each
  points at a single secret path (e.g. one sops-nix secret per credential), loaded into
  the unit via systemd `LoadCredential` and read through the binary's `<VAR>_FILE` env
  var — so consumers no longer have to render a combined `environmentFile` template or
  hand-roll a `serviceConfig` override. `environmentFile` is now optional: set it,
  at least one `*File` option, or account-table `*_file` paths (the assertion still
  fires when a source has no credentials configured at all).
- `use_post_date`: date bookmarks by the **source post date** (Pinboard `dt`) instead
  of "now", for both `sync` and `cleanup`. Reddit uses the post's `created_utc`, HN the
  item's `created_at`, GitHub the **star date** (`starred_at`, via the `star+json`
  `/user/starred` response; `cleanup github` fetches the star list to map it, since the
  per-repo lookup omits it). An age cap `post_date_max_age_days` (default 30) bounds
  backdating: older posts use "now" on `sync` and keep their existing date on `cleanup`
  unless `cleanup_stale_to_now` is set. `cleanup reddit` now needs the cookie when
  `use_post_date` is on (the date comes from `/api/info`).
- A per-source default tier via a `[defaults.<source>]` config table: `use_post_date`,
  `toread`, `public`, `limit`, `on_auth_failure`, `post_date_max_age_days`, and
  `cleanup_stale_to_now` now resolve **CLI → account → `[defaults.<source>]` → global**.
  A new global `[pinboard].limit` is the bottom tier for the write cap.
- CLI flags for the per-run setting tier, each topping the ladder
  (**flag → account → `[defaults.<source>]` → `[pinboard]` global → built-in default**):
  `--limit`, `--max-age-days`, `--toread[=BOOL]`, `--public[=BOOL]`,
  `--use-post-date[=BOOL]` on `sync`, and `--max-age-days`, `--use-post-date[=BOOL]`,
  `--stale-to-now[=BOOL]` on `cleanup` (per source and `cleanup --all`). No environment
  variables — these are CLI- and config-only.

### Fixed

- **`cleanup hackernews` no longer destroys a separately saved article bookmark.** A
  favorited HN *story* is rewritten to the article it links to — but if that article was
  also bookmarked on its own, the rewrite landed on it with `replace=yes` and replaced the
  user's title, notes and tags with the generated ones. The guard that prevents exactly
  this for other collisions only knew about bookmarks in the pass's own slice, and an
  article URL is not an HN item URL, so it never saw them.
  `cleanup` now checks the target against **every** bookmark in the account. Since
  Pinboard holds one record per URL, a bookmark already sitting at the target joins the
  same field-merge that colliding rewrites already use: tags are unioned, the resident's
  note is kept **byte for byte** and extended only with what the incoming bookmarks add,
  and its title, date and to-read state survive — it is the record that stays at that URL.
  (Its title survives if it has one, and its date if that date parsed; an absorbed
  bookmark's `to-read` flag is discarded rather than OR'd in, so a merge can never set
  to-read on a record the user had already cleared — that last one only when a record
  *is* staying; bookmarks colliding onto a fresh URL still OR it.) So the article keeps the user's title, notes and tags, gains the generated
  `HN Link:` line and HN tags, and the now-redundant HN item bookmark is absorbed —
  one record, nothing lost, and the pass converges — with one exception: a merged note
  long enough that Pinboard's API rejects the request URL is stored truncated, and the
  next run no longer recognizes the truncated block, so that bookmark is rewritten every
  run and its note grows. The trim is now logged when it happens. Nothing changes when the article is
  not separately bookmarked: the usual rewrite still happens.

  The same protection covers a collision between two bookmarks the pass *did* plan — a
  renamed GitHub repo starred under both its old and new names, say. The one already
  stored at the target is the record that stays there, so it leads the merge and keeps its
  own date and to-read state, exactly as an unplanned bookmark at that URL does. It
  previously kept neither: the surviving record was silently backdated to the absorbed
  bookmark's date even with dating off, and picked up its to-read flag.

  Two cases are **refused** rather than merged, leaving both records exactly as they are
  and reporting the rewrite as left in place (now shown in `--dry-run` too, not only
  logged). A target whose record this pass *could not read* — its lookup failed, or a dead
  credential stopped the pass before reaching it — is left strictly alone, since what is
  stored there may be stale. And a bookmark whose public/private state differs from the
  record at the URL it is moving to is left where it is, in either direction: merging fuses
  their notes into one record, so it would have to either publish a private annotation or
  unshare a bookmark the user chose to share, and neither is this tool's call to make.
  Only the disagreeing bookmark is held back — the record it was heading for still gets its
  own cleanup, and any other bookmarks merging in still merge. When *nothing* is stored at
  the target there is no record to defer to, so the bookmarks moving there must agree with
  each other instead, and if they don't, none of them is written. Previously a public
  bookmark colliding with a private one onto a fresh URL was merged into a private record
  and then deleted — silently unshared, with the run reporting success. A refusal protects the held-
  back bookmark's own URL as well, so a second rewrite heading there can't overwrite the
  record the refusal just preserved. The same now applies when a rewrite *fails*: the
  record stranded at its old URL is marked occupied and the refusal is re-propagated, where
  before it was left open to being overwritten by a later rewrite — a silent loss of a
  bookmark that had merely failed to move. That protection only covers rewrites not yet
  written when the failure happens, which is why a failed write is still reported as a
  failure and not as a refusal.

  `cleanup --all` runs the three sources over one account in turn, and each of them
  writes. All three now share a **live** view of the account rather than one snapshot
  taken before the first ran, so a later source sees what an earlier one wrote instead of
  planning against state that no longer exists. `--dry-run` advances that view too — the
  preview shows the same set of changes the real run would make.
- **`cleanup` now fires the `--on-auth-failure` hook**, which previously only `sync` did.
  An expired credential during `cleanup` exited non-zero but ran no hook, so anyone using
  it to be told "re-copy your reddit_session" was silently not told when the expiry
  happened on the cleanup timer rather than the sync one. All three re-auth-capable reads
  are covered — Reddit's `/api/info` (the most common, since `reddit_session` cookies
  expire far more often than GitHub tokens), GitHub's per-repo lookup, and GitHub's star
  list under `use_post_date`. A rate limit still does **not** fire it: waiting, not a new
  credential, is what clears a quota. The hook resolves
  `PINBOARD_SYNC_ON_AUTH_FAILURE` → account → `[defaults.<source>]` → `[hooks]` — the
  same tiers `sync` uses, less its `--on-auth-failure` flag, which `cleanup` does not
  take. The env var matters most: the NixOS module passes `onAuthFailure` to the unit
  that way and never writes it into the generated config. Note that `cleanup --all` keeps
  going after a failure, so two dead credentials mean the hook runs twice — once per
  source, each with its own `PINBOARD_SYNC_AUTH_ERROR`. `sync --all` has always behaved
  this way; a hook that notifies should expect to be called more than once per run.
- Text posts no longer carry a **duplicated link in their notes**. A HackerNews text post
  (Ask HN, etc.) and a bodyless Reddit self-post both bookmark their own permalink, yet
  `sync` repeated that same URL in the notes (`HN Link: …` / the post's `url`). `sync` now
  omits it, and `cleanup` removes it from existing bookmarks (HackerNews by reshaping;
  Reddit self-posts whose notes are just a link back to their own permalink). Link posts
  keep their external URL.

### Changed

- **A GitHub rate limit is now recognised as one, and stops the pass instead of being
  spent one bookmark at a time.** GitHub answers both its primary and secondary rate
  limits with a `403` or `429` — the same statuses a permission denial uses — so this
  previously surfaced as `github repo returned 403 Forbidden: {…}` once per bookmark,
  reading like a token problem. It is now identified by its headers
  (`x-ratelimit-remaining: 0`, or a `retry-after`) and reported with the reset instant:
  `GitHub rate limit exhausted; it resets at 2026-08-30T15:00:00Z`. Since every remaining
  lookup would fail identically, `cleanup` stops there rather than spending a doomed
  request per bookmark — still writing the bookmarks it had already planned, and still
  exiting non-zero. No `--on-auth-failure` hook fires: waiting, not a new credential, is
  what clears a quota.
- **`cleanup` no longer fails the whole run because one bookmark could not be looked
  up.** A per-item lookup failure is logged and skipped, every other bookmark is still
  cleaned up, and the run exits zero. Previously any single failure made the run exit
  non-zero, so one permanently dead URL (a repo blocked under DMCA answers `451` forever)
  left a scheduled `pinboard-sync-cleanup.service` failed on every run, with no way to
  clear it. The run still exits non-zero when it genuinely could not sync: a bookmark that
  failed to **write** to Pinboard; an expired credential, which now stops the pass instead
  of burning one doomed request per bookmark, while still writing the plans it had already
  made; or lookups failing in the **majority**, which means an outage or a rate limit
  rather than one bad link. A single failed lookup never fails the run whatever the ratio,
  and bookmarks the source was never asked about count on neither side of it — so passes
  that skip most of what they are handed (`cleanup github` ignores deep links and gists)
  can't pad it into looking healthy.
- `cleanup github` treats a repo **blocked under the DMCA** (`451`) the same as a deleted
  one: the bookmark keeps its URL canonicalization and the block is reported as a warning
  rather than as a lookup error.
- A malformed response body now reports where it failed. The GitHub starred, HackerNews
  Algolia, and Pinboard `posts/all` reads decode the body text explicitly instead of via
  `reqwest`'s `json()`, so a proxy or interstitial page returned with a 200 surfaces a
  line and column rather than an opaque decode error.
- `--public` is now a value-taking flag: `--public` (= `true`) or `--public=false`.
  Previously it was a bare force-on switch that could not override a config-set `true`
  back to `false`; the new form can. `--limit` is likewise now an optional value (unset,
  rather than the old `0` sentinel, means "no per-run override").
- Bookmark **titles and notes are cleaned of raw HTML** before reaching Pinboard. Titles
  run through an HTML-strip + entity-decode pass for all three sources (so `&#x27;`/`&amp;`
  decode and stray markup is removed). Note bodies are wrapped in a literal `<blockquote>`,
  which Pinboard renders: HackerNews' raw Algolia HTML is converted to Markdown first,
  while Reddit text (already Markdown via `raw_json=1`) and GitHub repo descriptions are
  wrapped as-is. `cleanup` retrofits this shape onto existing bookmarks for every source —
  rebuilding titles and notes through the shared builders — since `cleanup` is the only
  path that reshapes already-saved bookmarks. Reddit *comment* bookmarks are left untouched
  (their bodies aren't refetched, so the parent post's text can't be misapplied).
- `cleanup --dry-run` output is now uniform across all three sources: the changed-field
  lines (`url`/`title`/`notes`/`tags`/`date`) print in one consistent order, and
  HackerNews now lists changed notes too. Internally the three per-source `cleanup` loops
  were unified behind a single driver ([`src/cleanup_pass.rs`](src/cleanup_pass.rs)) — no
  change to what gets written.
- `cleanup` compares a bookmark's date by **instant** rather than by its formatted string,
  so it no longer issues a redundant re-write when a stored date and the source date are
  the same moment written differently (e.g. a `+00:00` offset vs a trailing `Z`).
- A saved bookmark or fetched item whose **URL doesn't parse** is now skipped with a
  warning, so one malformed entry can't derail a `sync` or `cleanup` run.

## [0.4.0] - 2026-06-24

### Added

- Diagnostic logging via `log`/`env_logger`: the version on startup, configured
  account counts, the existing-bookmark count, per-source fetched/new counts, and a
  per-run summary. Logs go to stderr (stdout stays clean for generated output);
  `--verbose`/`-v` is now repeatable (`-v` debug, `-vv` trace, `-vvv` includes
  dependency logs) and `RUST_LOG` overrides the level filter.

### Fixed

- `414 URI Too Long` could still occur on long Reddit self-posts: the previous
  truncation budget (7000 bytes) was above Pinboard's actual, undocumented request-URL
  limit. The starting budget is now lower (4000 bytes) and, crucially, `posts/add`
  retries with a halved budget whenever Pinboard answers 414 — so it self-calibrates to
  the real limit instead of relying on a guessed constant.

## [0.3.3] - 2026-06-24

### Changed

- `sync` no longer aborts the whole run when a single bookmark fails to write (e.g. a
  URL Pinboard rejects): the failure is logged and skipped, the rest are still added,
  and the run exits non-zero if any failed. Source/account fetch failures already
  behaved this way.
- `cleanup` (all sources) is likewise resilient: a single bookmark that fails to look
  up or update is logged and skipped so the rest of the pass still runs, with a
  non-zero exit if any failed.

## [0.3.2] - 2026-06-24

### Changed

- Release automation now points the rolling `latest` tag and the matching `vX.Y.Z`
  tag at the same stamped release commit, so consumers tracking `latest` resolve to a
  tagged version.

## [0.3.1] - 2026-06-24

### Fixed

- `posts/add` no longer fails with `414 URI Too Long` on long Reddit self-posts: since
  the Pinboard API is GET-only, the `extended` (notes) field is now trimmed to keep the
  request URL within a safe byte budget, appending a truncation marker.

## [0.3.0] - 2026-06-24

### Added

- A `man` subcommand that prints a roff man page; the Nix package installs it.
- `[pinboard].rate_limit_secs` to tune the pause between Pinboard writes (default 3).
- A `toread` option to mark new bookmarks unread — `[pinboard].toread` as the default,
  overridable per account.
- A `doctor` subcommand that checks the Pinboard token and every configured account's
  credentials, exiting non-zero if any fail.

### Changed

- `[pinboard].public` is now overridable per account (like `toread`); the resolved
  value travels on each bookmark rather than the shared client.

## [0.2.1] - 2026-06-23

### Added

- Named NixOS module output `nixosModules.pinboard-sync`; `nixosModules.default` now
  aliases it.

### Changed

- Account selection falls back to an account's `username` when its `name` is unset,
  for Reddit and HackerNews (an explicit `name` still wins). GitHub has no username
  and is unchanged.
- The NixOS service groups its timers under `sync` and `cleanup`, each with `enable`
  and `schedule`. `sync.enable` defaults on and `sync.schedule` to every 30 minutes
  (`*:0/30`); `cleanup.enable` is opt-in and `cleanup.schedule` defaults to `weekly`.
- The NixOS service replaces the `mode`/`source`/`account` options with a per-account
  `enable` flag (default `true`) in `settings`: a disabled account stays in the
  declarative config but is pruned from the rendered TOML, so `sync --all` /
  `cleanup --all` skip it.

### Removed

- The `~/.pinboardrc` fallback for the Pinboard token. Supply the token via
  `--pinboard-token`, `PINBOARD_TOKEN` / `PINBOARD_TOKEN_FILE`, or `[pinboard]` in the
  config instead.
- The `PINBOARD_SYNC_CONFIG_FILE` indirection. The config is resolved from `--config`
  or `PINBOARD_SYNC_CONFIG` as a direct file path only.

### Fixed

- `--dry-run` / `--verbose` placed before the source subcommand (e.g.
  `sync --dry-run reddit`) are now honored instead of silently performing a real run.
- The NixOS timers now set `Persistent`, so a sync or cleanup run missed while the
  machine was off fires on next boot.

## [0.2.0] - 2026-06-23

A multi-source Pinboard sync with per-source cleanup.

### Added

- **Three sources**, each behind a generic `Source` port: **Reddit** (saved
  posts/comments via a `reddit_session` cookie + username), **GitHub** (starred
  repositories), and **HackerNews** (favorited stories/comments by username).
- **`sync <source> [account]`** and **`cleanup <source> [account]`**, selecting one
  account by name (or the first/only one). **`--all`** runs every account of a source,
  or every account of every source at the top level.
- **Concurrent fetches** across sources, with merged, URL-deduped, rate-limited
  sequential writes through a single shared Pinboard client; `posts/all` is fetched
  once per run.
- **TOML config** (`--config`, `$PINBOARD_SYNC_CONFIG`/`_FILE`): one `[pinboard]`
  destination, `[hooks]`, and per-source account arrays. All tags are config-driven
  (`tag_*` keys with built-in defaults); there are no tag CLI flags.
- **Secret resolution ladder**: CLI flag → `$VAR` → `$VAR_FILE` → config inline →
  config `*_file`, with the Pinboard token also falling back to `~/.pinboardrc`.
- **`cleanup github`**: canonicalizes repo URLs and refreshes renamed/moved repos,
  titles, and the language tag via the API.
- **`cleanup hackernews`**: rewrites HN item URLs to the linked article; optional
  `--link-discussions` adds the HN discussion link to article bookmarks carrying the
  configurable marker tag (`--link-tag`, default `find-hn`).
- **HackerNews batching** via the Algolia search API, so hundreds of favorites cost a
  couple of queries instead of one per item.
- **`completions <bash|zsh|fish>`** and **`config example`** utility subcommands,
  installed as artifacts by the Nix package.
- **NixOS module** (`nixosModules.default`): renders the non-secret config to the
  store, reads secrets from a systemd `environmentFile` (sops-nix), runs on a timer
  under a hardened `DynamicUser`.
- Input validation for config-supplied tags/prefixes (no whitespace), account-name
  uniqueness, and `reddit_domain` shape.

### Notes

- Tag bundles remain unimplemented pending the Pinboard API v2 (see the README
  Roadmap); the tool runs entirely on the live v1 API.

## [0.1.0] - 2026-06-22

The original Reddit-only release: sync your saved Reddit posts and comments to
Pinboard, with a cleanup pass over existing bookmarks. Superseded by 0.2.0, which
generalized the tool to multiple sources.

### Added

- **Reddit → Pinboard sync** of saved posts and comments, read from
  `old.reddit.com/user/<you>/saved.json` and `api/info.json` and authenticated by a
  `reddit_session` cookie + username (no OAuth).
- **Dedup against Pinboard** rather than relying on `--limit`, so runs are idempotent.
- **`cleanup` subcommand** that normalizes existing Reddit bookmarks (URLs, tags,
  titles).
- **Rich tagging**: a base `reddit` tag, `subreddit:<sub>` (lowercased except
  multi-word camelCase), `reddit-comment`, `nsfw`, and author / flair / media-type
  tags, plus comment thread links in the notes.
- **HTTP retry** with backoff for transient Reddit and Pinboard failures.
- **Ports/fakes architecture** with hermetic unit tests and wiremock integration
  tests for the Reddit and Pinboard clients.
- **NixOS module** with an `environmentFile` for secrets, and a secret-resolution
  ladder (CLI flag → `$VAR` → `$VAR_FILE` → `~/.pinboardrc`).

[Unreleased]: https://github.com/thanegill/saved-bookmark-sync/compare/v0.7.0...HEAD
[0.7.0]: https://github.com/thanegill/saved-bookmark-sync/releases/tag/v0.7.0
[0.6.0]: https://github.com/thanegill/saved-bookmark-sync/releases/tag/v0.6.0
[0.5.2]: https://github.com/thanegill/saved-bookmark-sync/releases/tag/v0.5.2
[0.5.1]: https://github.com/thanegill/saved-bookmark-sync/releases/tag/v0.5.1
[0.5.0]: https://github.com/thanegill/saved-bookmark-sync/releases/tag/v0.5.0
[0.4.0]: https://github.com/thanegill/saved-bookmark-sync/releases/tag/v0.4.0
[0.3.3]: https://github.com/thanegill/saved-bookmark-sync/releases/tag/v0.3.3
[0.3.2]: https://github.com/thanegill/saved-bookmark-sync/releases/tag/v0.3.2
[0.3.1]: https://github.com/thanegill/saved-bookmark-sync/releases/tag/v0.3.1
[0.3.0]: https://github.com/thanegill/saved-bookmark-sync/releases/tag/v0.3.0
[0.2.1]: https://github.com/thanegill/saved-bookmark-sync/releases/tag/v0.2.1
[0.2.0]: https://github.com/thanegill/saved-bookmark-sync/releases/tag/v0.2.0
[0.1.0]: https://github.com/thanegill/saved-bookmark-sync/releases/tag/v0.1.0
