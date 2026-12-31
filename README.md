# saved-bookmark-sync

> **AI Disclosure:** This project falls under [Level 5: Bots coded, human understands
> completely](https://www.visidata.org/blog/2026/ai/). Exact model used varies by commit
> and is in the commit message. This is disclosed as useful context for anyone depending
> on, auditing, or forking this code, not because I think it lowers the bar on the
> quality. Reach out or report bugs the way you would for any other project.

A Rust CLI that copies what you save on the web into [Pinboard](https://pinboard.in), a
[linkding](https://linkding.link) server, or both, then tidies the bookmarks there. It
reads:

- **Reddit**: your saved posts and comments.
- **GitHub**: your starred repositories and starred gists.
- **HackerNews**: your favorited stories and comments.

Each run reads a source, skips what each destination already has, and writes the rest.
The destinations are the only state, with no local database, so runs are idempotent and
safe to schedule.

## Install

With Nix, which also installs bash/zsh/fish completions, the man page and the example
config (`share/saved-bookmark-sync/config.example.toml`):

```sh
nix build            # ./result/bin/saved-bookmark-sync
nix run . -- --help
```

Each [release](https://github.com/thanegill/saved-bookmark-sync/releases) has the program as
one file, to be made executable with `chmod +x`:

- **`x86_64-linux`** and **`aarch64-linux`** (ARM) run on any distribution. They need the CA
  certificates most have installed (the `ca-certificates` package).
- **`aarch64-darwin`** is for Macs with Apple silicon and macOS 14 or newer. It isn't signed
  by Apple, so macOS blocks it if a browser downloaded it, but not after `curl` or
  `gh release download`. To allow a file that you got from this repo's release page, run
  `xattr -d com.apple.quarantine` on it, or start it once and then choose Open Anyway in
  System Settings → Privacy & Security.

Or with Cargo, which needs OpenSSL and pkg-config on Linux:

```sh
cargo build --release
```

## Authentication

Every command that touches Pinboard needs your Pinboard API token (`username:TOKEN`,
from your [settings](https://pinboard.in/settings/password)). Each source adds its own:

- **Reddit** needs your **username** and a **`reddit_session` cookie**, since Reddit has
  no self-serve API and its edge blocks cookieless requests. Copy `reddit_session` from
  your browser's DevTools (Application → Cookies → reddit.com); its bare value and
  `reddit_session=<value>` both work. It lasts about a year. When it expires the run
  exits non-zero and runs the [auth-failure hook](#auth-failure-hook).
- **GitHub** needs a **personal access token**. It only reads: your starred repos and
  gists, and in `cleanup` each repo and gist they name. A classic token needs no scope
  (add `repo` to include private repos you starred). A fine-grained token needs the
  account permission **Starring: read**.
- **HackerNews** needs only your **username**; favorites are public.

**linkding** needs the server's address and an **API token**, from its Settings →
Integrations. It must be 1.45.0 or newer, as an older one ignores the date of a new bookmark:
`doctor` and every command that writes there stop at one that says so, or that fails to
answer. `backup` takes any.

### Where secrets come from

A token, cookie or username is set in the [config](#config-file), in one of three ways:

```toml
[[pinboard]]
token_file = "/run/secrets/pinboard-token"   # the path of a file holding it

[[github]]
name = "work"
token_env = "WORK_GITHUB_TOKEN"              # the environment variable holding it

[[reddit]]
username = "you"                             # or the value itself
cookie_file = "/run/secrets/reddit-cookie"
```

| Table | Key, each also as `<key>_env` and `<key>_file` | Secret |
| --- | --- | --- |
| `[[pinboard]]` | `token`: Pinboard API token (`user:TOKEN`), one per account | yes |
| `[[linkding]]` | `token`: linkding API token, one per user | yes |
| `[[reddit]]` | `username`: Reddit user whose saved items to read | no |
| `[[reddit]]` | `cookie`: `reddit_session` cookie, bare or as `reddit_session=…` | yes |
| `[[github]]` | `token`: GitHub personal access token | yes |
| `[[hackernews]]` | `username`: HackerNews user whose favorites to read | no |

Setting a key two ways is an error. No variable is read unless a `<key>_env` names it, so
one can't stand in for the wrong account. A `.env` in the working directory or above it is
loaded first, for the variables the environment doesn't set. There, put a value with a `$`
in single quotes: in double quotes or none, `$` starts a variable's name, which is replaced
by that variable's value, or dropped if it isn't set. Values are trimmed. A flag
(`--pinboard-token`, `--github-token`, …) beats the config, but other users of the machine
can see it in the process list.

Two variables are always read: `SAVED_BOOKMARK_SYNC_CONFIG`, the path to the config file
(same as `--config`), and `SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE`.

### Auth-failure hook

A shell command run when a source needs re-authentication (an expired Reddit cookie, a
GitHub 401), on `sync`, `cleanup` and `backup`. It runs via `/bin/sh -c` (or `sh` from
`PATH` when there is no `/bin/sh`) with `SAVED_BOOKMARK_SYNC_AUTH_ERROR` and
`SAVED_BOOKMARK_SYNC_EVENT` set. It resolves `--on-auth-failure` (on `sync` and
`backup`; `cleanup` has none) or `$SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE`, then the
account's `on_auth_failure`, then `[defaults.<source>]`, then `[hooks]`. HackerNews needs
no login, so neither its accounts nor `[defaults.hackernews]` take the key. The hook does
not run for a rate limit, which only waiting clears, nor for Reddit's "blocked by network
security" page, which refuses the request whatever cookie it carries.

The run waits for the hook, and stops its shell after 60 seconds. A program that the shell
started may go on, except on NixOS, where it ends with the unit. The hook has the run's
whole environment, so it can also read any secret that is in there, such as one from a
`.env`.

## Usage

The examples assume `SAVED_BOOKMARK_SYNC_CONFIG` names a config with your accounts.
`saved-bookmark-sync <command> <source> --help` lists every flag, and
`saved-bookmark-sync man` prints the man page.

```sh
saved-bookmark-sync sync reddit
saved-bookmark-sync sync github work                # one named account
saved-bookmark-sync sync hackernews --hn-username you   # an account not in the config
saved-bookmark-sync sync reddit --dry-run           # preview without writing

saved-bookmark-sync cleanup reddit                  # URLs → configured domain, tags, NSFW, titles
saved-bookmark-sync cleanup github                  # canonicalize repo + gist URLs, follow renames
saved-bookmark-sync cleanup hackernews              # rewrite HN item URLs to the linked article

saved-bookmark-sync import --from pinboard --to linkding   # copy Pinboard into linkding, once

saved-bookmark-sync doctor                          # check every account in the config

saved-bookmark-sync backup --all --out ~/snapshots/saved-bookmark-sync
saved-bookmark-sync backup pinboard --out DIR       # just the Pinboard accounts
saved-bookmark-sync backup linkding --out DIR       # just the linkding accounts
saved-bookmark-sync backup reddit main --out DIR    # just one source account
```

The per-run settings (`--limit`, `--toread`, `--public`, `--use-post-date`,
`--post-date-max-age-days`, `--cleanup-stale-to-now`) are flags or config keys, never
environment variables, and resolve in [this order](#config-file). A boolean flag alone
means `true`, and `--toread=false` turns off a config-set `true`.

A flag a command shares with its subcommand, such as `--dry-run`, `--out`,
`--merge-duplicates` or a `cleanup` date flag, can go on either side:
`cleanup --dry-run reddit` equals `cleanup reddit --dry-run`. Giving it on both sides is an
error, as is giving `--config` twice at any level. `-v` adds up wherever it appears:
`-v sync reddit -v` logs at trace.

**Exit status** is 0 on success and non-zero on failure. `sync` fails when a write or an
account fails, `import` when a bookmark couldn't be imported, `doctor` when any check
fails, and `backup` when any target fails.
`cleanup` fails when a write fails, when a merge couldn't be checked, when a source stops
the pass (a dead credential, a rate limit, a block), when a destination is given up on, or
when most of its lookups fail. A blocked Reddit `/api/info` falls back to the saved listing
instead (see [Troubleshooting](#troubleshooting)). A few failed lookups only log a warning,
so one dead URL can't fail a scheduled run for good, and neither a refused rewrite nor a
duplicate left alone fails the run.

### Logging

Progress goes to **stderr** at `info` (counts per account, source and run), so stdout
stays clean for output like `--dry-run` listings. A line about a destination or a source's
account starts with its name, also when there is only one, so a line found on its own tells
where it happened. A line about both names the destination first:

```text
INFO  linkding[home]: github[main]: fetched 10, 2 new after dedup
ERROR reddit[alice]: saved listing returned 502 Bad Gateway
ERROR pinboard: adding bookmark https://github.com/o/r: posts/add failed: item is invalid
```

The listing a dry run prints on stdout has a heading per destination instead, such as
`linkding[home]:`, also when there is only one.

`-v` is debug, `-vv` trace and `-vvv` adds dependency logs; `RUST_LOG` (for example
`RUST_LOG=saved_bookmark_sync=debug`) overrides `-v`. An error quotes at most 300 bytes
of a server's response, on one line. Debug level logs the whole body, with the Pinboard
token, GitHub token and Reddit cookie redacted. Under the NixOS service the log is in the
journal (`journalctl -u saved-bookmark-sync`). To debug a unit (`saved-bookmark-sync`,
`saved-bookmark-sync-cleanup` or `saved-bookmark-sync-backup`), set `RUST_LOG` in its
environment, for example:

```nix
systemd.services.saved-bookmark-sync-cleanup.environment.RUST_LOG = "saved_bookmark_sync=debug";
```

## What `sync` does

Each saved item becomes one bookmark:

| Source | URL | Title | Tags (defaults) |
| --- | --- | --- | --- |
| Reddit | the `old.reddit.com` permalink | post/comment title | `reddit`, `subreddit:<sub>`, `reddit-comment`, `nsfw`, `author:reddit:<u>`, `reddit-flair:<f>`, `type:image`/`type:video` |
| GitHub | the repo URL | `owner/repo` | `github-star`, `lang:<language>`, `author:github:<owner>` |
| GitHub gist | `gist.github.com/<owner>/<id>` | the description, else the first filename | `github-star`, `github-gist`, `lang:<language>` per file language, `author:github:<owner>` |
| HackerNews | the article (or HN permalink) | story title | `hackernews`, `hackernews-comment`, `author:hackernews:<u>`, `hackernews:show-hn` (and `ask-hn`/`tell-hn`/`launch-hn`) |

A favorited HN story is bookmarked as its article, with the discussion in the notes; a
favorited comment keeps its HN permalink. A gist's notes quote its description and list
its files; `gists = false` on a `[[github]]` account skips gists. Dedup is by URL, so an
item already bookmarked, under any Reddit subdomain or from elsewhere, is left alone.
For an article, `http` or `https`, a trailing slash, the order of the query, tracking
parameters such as `utm_source`, and a `#part` of the page make no difference. Any other
does, such as `?id=1` and `?id=2`, a port, or the case of the path. But of a YouTube
video's query only the id counts, a repo's own page ignores its query, and case makes no
difference on GitHub or Reddit, except in a Reddit share link (`/s/<id>`). A Reddit post
or comment is known by its id, so a `redd.it` link to it, or one with another title, is
the same. Reddit caps any listing at about 1000 items.

`--limit` (or `limit` in the config) takes `auto`, `all` or a number. `auto`, the
default, stops reading a source at the first page with nothing new, so a caught-up run
reads one page per source (one each for HN stories and comments, and for GitHub stars
and gists). `all` reads every page. A number `N` caps the run at N new bookmarks and
reads every page; `0` is rejected. New items are written oldest first, so an interrupted
`auto` run is finished by the next one. When three writes in a row fail because the
destination isn't working, `sync` tries the newest item. If that is written, it goes on
with the rest; if not, it writes no more to that destination and the run fails. `auto` has
known limits, and `sync <source> --limit all` reads past them:

- An older item you deleted from a destination is not added back.
- `sync` retries a failed write once, right after the next one that succeeds. If that fails
  too, later runs don't reach the item once a page's worth of newer ones is written. The
  log names it.
- A run that adds items older than a page a destination already has, such as a first
  `--limit all`, isn't finished by the next `auto` run if it is cut short, since that one
  can stop at the page. Its error says to use `--limit all` again. With a number, run it
  again with the same one.
- A page whose items every destination already has stops the read, even when older items
  below it are missing. That happens on a first sync whose newest items you saved by
  hand or with another tool, or when such items move above an unwritten one.
- GitHub doesn't document the order of starred gists, so they are assumed newest first.
  Under 100 gists fit on one page, where order doesn't matter.
- After you remove a numeric `limit`, the older items it held back aren't read.

`backup`, `doctor` and `cleanup github` with `use_post_date` always read every page.

### Syncing to linkding

```toml
[[linkding]]
url = "https://links.example.com"
token_file = "/run/secrets/linkding-token"
```

Once an entry is in the config, `sync` writes to it beside every `[[pinboard]]` one, and
the first run fills it with everything the sources list. If you want your Pinboard bookmarks
in it, start with [the guide below](#moving-from-pinboard-to-linkding) before you add the
entry. To see what `sync` alone would write, stop the scheduled runs, add the entry, and run
`sync --all --destination linkding --dry-run`.

- **A bookmark linkding already has is left alone**, archived ones included. linkding
  itself would replace its title, notes and tags, so `sync` reads the whole account again
  just before its first write and skips every URL linkding counts as the same, which
  ignores the host's case, a trailing slash and the order of the query. If one is saved
  there while the writes are going on, `sync` can only report that it was replaced.
- **A bookmark saved without its tags**, when linkding fails halfway through, is an error. It
  names the tags if linkding works again during the run, and otherwise says that they may be
  missing. Check the bookmark and add them by hand: the next `sync` finds it there and says
  nothing.
- **Notes** go in linkding's Markdown notes, with quotes as `>` lines. `note_field =
  "description"` puts them in the plain text under the title, and `quote_style = "html"`
  keeps `<blockquote>`. linkding doesn't render a fenced code block inside a quote. After
  a change to either, `cleanup` [converts the notes](#on-linkding) already there.
- **`public`** marks the bookmark as shared, and **`toread`** as unread. Both are off by
  default. Sharing does nothing until the user turns it on in linkding's settings; it is
  then with the server's other users, or, with public sharing on too, with anyone, logged
  in or not.
- **Saving pages.** linkding isn't asked to fetch titles, nor to save a copy of each page;
  `page_copies = true` lets it, if its own settings have it on. Its Internet Archive
  setting can't be held back this way: when on, it applies to every bookmark `sync` adds, and
  to each whose URL `cleanup` changes.
- **Limits.** A title over 512 characters is cut, and so is a tag over 64, such as one made
  from a long Reddit flair; the log names the tag. A longer one that a bookmark in linkding
  already has stays whole. With a `[[linkding]]` entry, a tag or prefix over 64 in a source's
  own settings is a config error, as `cleanup` knows some bookmarks by those. A bookmark with
  a URL over 2048 can't be stored, nor can one whose address linkding thinks invalid, such as
  a host with an underscore or a bare `http://intranet/x` (its `LD_DISABLE_URL_VALIDATION`
  turns that off). On PostgreSQL, linkding also fails (500) on some shorter URLs, from about
  1,000 characters, when the query holds many that it encodes, such as `/`. Each counts as a
  failed write.

### Moving from Pinboard to linkding

`import` copies every bookmark of a `[[pinboard]]` entry into a `[[linkding]]` one, whether
or not `sync` has already written some there. It changes nothing on Pinboard, so both can
stay in use until you have checked the result. It goes in this direction only.

Most of these steps read all of Pinboard, which it allows once every five minutes. One started
too soon waits, up to five minutes, and says so.

With the NixOS module, see [On NixOS](#on-nixos) for how to do steps 1 and 2 and run the
commands.

1. Stop the scheduled `sync` and `cleanup` runs before you add the `[[linkding]]` entry. An
   import leaves alone what `sync` has already written to linkding, so that would stay
   without the titles, notes and tags you gave it on Pinboard. If one has already run, see "If
   `sync` filled linkding first" below. Don't save anything in linkding until step 7 either:
   it replaces a bookmark that something else saves at the same moment, as
   [above](#syncing-to-linkding).
2. Add the entry, and back up both to a directory of its own:

   ```sh
   saved-bookmark-sync backup --all --out ~/bookmarks-before-import
   ```

   Keep this copy, and don't back up to that directory again, which would replace it.
3. Check two settings in linkding. With its Internet Archive setting on, it asks for a
   snapshot of every imported page. With sharing on, public bookmarks are visible at once.
4. Clean up both, so that they spell URLs alike. A bookmark that can't get its new URL
   because another has it stays under the old one, and the import copies both. To import
   fewer of these, [merge them](#duplicates) first, which deletes all but one of each it can
   merge. See what would change:

   ```sh
   saved-bookmark-sync cleanup --all --merge-duplicates --dry-run
   ```

   Read the `absorb` lines, one for each bookmark a merge would delete, and the `title` ones:
   a bookmark at a Hacker News item's URL gets that item's title, even over one you wrote.
   Only the new title is shown; the old one is in the backup from step 2. Then:

   ```sh
   saved-bookmark-sync cleanup --all --merge-duplicates
   ```

   To keep all duplicates, use `--merge-duplicates=false` in both commands, as
   `merge_duplicates` in the config can turn merging on.

   Put back the titles you want before step 5. One stays if the `url` line moved its bookmark
   to the article. On a bookmark still at Hacker News, such as an Ask HN post or a comment, the
   next `cleanup` would replace it again, so add it to the note instead, which `cleanup` keeps.
5. See what the import would do, and change [the mapping](#choosing-what-goes-where) until
   it is right, as a later import doesn't change what an earlier one wrote:

   ```sh
   saved-bookmark-sync import --from pinboard --to linkding --dry-run
   ```

   A dry run exits 0 once it has read both sides, whatever it lists, so go by its log.
6. Import, and check. The second command should have nothing left to write.

   ```sh
   saved-bookmark-sync import --from pinboard --to linkding
   saved-bookmark-sync import --from pinboard --to linkding --dry-run
   ```

   Compare the number read with the number of bookmarks Pinboard's site shows. An answer
   that is empty or breaks off fails the import, but a complete one that lacks some
   bookmarks can't be told from a smaller account.

   Then deal with each bookmark named as failed, left out or different, and run both again
   until you are content with what is left. One left out has, to linkding, the same URL as
   another. Its title, note and tags aren't copied, though the run exits 0, so copy what you
   want of them by hand. Once `sync` runs again, it may write a missing one itself, without
   what you had changed on Pinboard.

   Also open a few long or hand-written notes in linkding. It shows its notes as Markdown, so
   characters such as `*` and `#` can change how they look.
7. Start the scheduled runs again. `sync` and `cleanup` now treat the imported bookmarks as
   they did on Pinboard.
8. When you no longer need Pinboard, stop the scheduled runs again and save nothing in
   linkding meanwhile: an import would replace a bookmark a run saves there after the import
   has listed what linkding holds.

   One more import copies what was saved on Pinboard since. It also brings back every bookmark
   that was deleted in linkding, or merged into another there, and that Pinboard still has, as
   the tool keeps no record of those. So do the dry run of step 5 first, and delete on
   Pinboard too what you don't want back. Then run both commands of step 6, and
   `backup --all` with another new directory as `--out`.

   What you edited on Pinboard since, on a bookmark linkding already has, isn't copied. The
   log names it as different, unless you only removed a tag. Copy by hand what you want.

   Remove the `[[pinboard]]` entry, and start the runs again. Without the entry, `sync`,
   `cleanup` and `backup` leave Pinboard alone, and nothing is deleted there.

An import makes one request for each bookmark. 3,000 took 15 seconds with linkding on the
same computer, and about 7,800 took 7 minutes on a busy server; over a network, add the time
of a new connection for each.

- **What goes where** is in [the table below](#choosing-what-goes-where). The config's
  `public`, `toread`, `limit` and date settings are for `sync` and don't apply.
- **A bookmark linkding already has is left alone**, as in `sync`. The log names each that
  differs, with the fields, so you can decide which side is right. It compares with what
  the mapping in use would write, so after you change the mapping and run it again, only
  bookmarks still missing follow the new one, and the others show as different.
- **If `sync` filled linkding first**, stop the scheduled runs and follow the steps up to the
  dry run of step 5, so that there is a backup and both sides spell URLs alike. Its log names
  the bookmarks that differ, but not which side is newer. Delete in linkding those you want as
  they are on Pinboard, keep those you edited in linkding, and go on with step 6. A deleted
  one loses what only linkding has: your edits, extra tags, whether it is archived, the text
  field (`notes` or `description`) not imported to, and its saved page copies and uploaded
  files, which the backup doesn't have.
- **Different dates** are likely on every bookmark an earlier `sync` wrote to both, as it
  dates one when it writes it, unless `use_post_date` is on. Those that differ in nothing
  else that is compared are counted in one line, and named each with `-v`. If Pinboard's
  date matters to you, delete the bookmark in linkding and import again, with the same loss.
- **After an interruption**, run it again. It keeps no state: it reads both sides and writes
  what is still missing, oldest first.
- **Notes** are written as `sync` writes them, in `quote_style`, so `cleanup` still knows
  its own. Your own notes keep their text. One with several quotes, or text right beside a
  quote, keeps its `<blockquote>`, which linkding renders too. A note `sync` had cut to fit
  Pinboard stays cut.
- **What can't be stored** is named, and fails the run: see the limits under
  [Syncing to linkding](#syncing-to-linkding). Two Pinboard URLs that are one to linkding,
  such as with and without a trailing slash, become one bookmark: the older is imported and
  the other named, which doesn't fail the run. An entry whose URL can't be read is named too,
  and counts as failed. A dry run finds all of these but two: an address linkding itself
  thinks invalid, which every `javascript:`, `mailto:` and `file:` bookmark is, and one too
  long for the index of linkding's PostgreSQL, which answers 500.
- **URLs** are written as a browser spells them: with a `/` after a bare host, without `:443`
  or `:80` where that is the default, and with a host in another alphabet as `xn--…`.
- **A tag over 64 characters** is cut to its first 64, and the log names it and the bookmark,
  in a dry run too. To choose a shorter name instead, use `rename_tags` before you import.
- **Duplicates** that `cleanup` left alone on Pinboard are imported each under its own URL,
  and `cleanup` leaves them alone on linkding too, until you let it
  [merge them](#duplicates).
- **Private tags.** Pinboard shows a tag starting with `.` only to you, and linkding can't
  hide one. A public bookmark with such a tag keeps it and is imported as not shared, and
  the log names it.
- **Dates.** A bookmark with no date on Pinboard gets the time of the import, and the log
  names it.

The last line adds up to what was read:

```text
INFO  linkding: read 4210 from pinboard: 3120 written, 1085 already there (12 of them different), 1 left out as the same URL, 4 failed, 0 not tried; of the 3120 written, 2 not shared for a private tag
```

#### Choosing what goes where

With nothing set, each Pinboard field goes to its counterpart as it is. The `import` table
of the `[[linkding]]` entry changes that, and a flag beats its key for one run:

| Pinboard | linkding | Key | Flag | Values, the default first |
| --- | --- | --- | --- | --- |
| `href` | `url` | | | always as it is, but spelled as a browser would |
| `description` | `title` | | | always as it is |
| `extended` | `notes`, `description` | `note_field` | `--note-field` | the entry's own `note_field`; `notes`, `description`, `both` |
| `tags` | `tag_names` | `drop_tags` | `--drop-tag TAG` | none; a list |
| | | `rename_tags` | `--rename-tag OLD=NEW` | none; a table |
| | | `add_tags` | `--add-tag TAG` | none; a list |
| `time` | `date_added` | `date` | `--date` | `keep`; `now` for the time of the import |
| `shared` | `shared` | `public` | `--public` | `keep`, `never`, `always` |
| `toread` | `unread` | `toread` | `--toread` | `keep`, `never` |
| | `tag_names` | `toread_tag` | `--toread-tag TAG` | none; a tag for what is to read |

```toml
[[linkding]]
url = "https://links.example.com"
token_file = "/run/secrets/linkding-token"
import = { public = "never", toread = "never", toread_tag = "toread", drop_tags = ["old"], rename_tags = { js = "javascript" }, add_tags = ["imported"] }
```

```sh
saved-bookmark-sync import --from pinboard --to linkding --dry-run \
  --public never --toread never --toread-tag toread \
  --drop-tag old --rename-tag js=javascript --add-tag imported
```

- `[defaults.linkding]` takes the table too. Each key comes from the flag, else the entry,
  else the defaults. A list or table is never combined with another: `--add-tag` replaces the
  whole of `add_tags`, and `--add-tag ''` empties it.
- A tag matches whatever its case, as in linkding. A tag is renamed once, so two can swap
  names. Contradictions, such as a tag both dropped and added, are errors, which
  `config check` finds too.
- `public = "always"` also shares what is private on Pinboard. The import counts those, and
  a dry run marks each. Whatever the setting, a bookmark that ends up with a tag starting
  with `.` isn't shared. A tag with a comma counts as the several linkding makes of it.
- Every run starts by printing the mapping, and warns of a choice `cleanup` would undo or
  react to: notes put elsewhere than the entry's `note_field`, a tag dropped, renamed or
  added that a source's `cleanup` writes, removes or goes by, `date = "now"` with
  `use_post_date` on, or kept dates where `cleanup` dates differently than on Pinboard.
  `cleanup reddit` also removes a tag named like the subreddit, such as `rust` on a post in
  r/rust, for its own `subreddit:rust`. Even when told to merge duplicates, `cleanup` doesn't
  merge two that disagree about being public, which a different `public` for `sync` can lead
  to.
- linkding isn't asked to fetch titles. It takes whatever the page now says, such as `404 Not
  Found`, as the title, and fills in the description as well. To refresh some bookmarks
  afterwards, select them in linkding and use "Refresh from website", which has the same
  effects.

#### On NixOS

The [module](#running-as-a-nixos-service) doesn't put the command on `PATH`, and the config it
generates names copies of your secrets that exist only while its service runs. So for the
guide's commands, install the command and write a config of your own.

For steps 1 and 2, turn both timers off in the rebuild that adds the entry, or in an earlier
one. Stopping them with `systemctl stop` lasts only until a rebuild or a reboot. The backup
timer can stay on, as it only reads.

```nix
services.saved-bookmark-sync = {
  sync.enable = false;
  cleanup.enable = false;
  settings.linkding = [
    {
      url = "https://links.example.com";
      token_file = config.sops.secrets.linkding-token.path;
    }
  ];
};
# The same version as the service runs.
environment.systemPackages = [ config.services.saved-bookmark-sync.package ];
```

Then, in a root shell (`sudo -i`), create a config only root can read, and open it:

```sh
install -m 600 /dev/null /root/saved-bookmark-sync.toml
$EDITOR /root/saved-bookmark-sync.toml
```

Write everything in `settings` there as [TOML](#config-file), the source accounts included, as
`cleanup --all` and `backup --all` use them. Leave out accounts with `enable = false`, and the
`enable` key itself. Give each `*_file` its original path, such as
`/run/secrets/pinboard-token`, never the secret itself.

Check the file, and run each command of the guide in the root shell with it:

```sh
saved-bookmark-sync config check /root/saved-bookmark-sync.toml
saved-bookmark-sync --config /root/saved-bookmark-sync.toml import --from pinboard --to linkding --dry-run
```

The check doesn't notice a setting you left out, such as `tags` or `reddit_domain`, and
`cleanup` then goes by the default. So look for unexpected changes in the dry run of step 4.

If `settings` has `*_env` keys, keep them, and have systemd read your `environmentFile` for
each command, as it does for the service. That keeps the values out of the shell's history:

```sh
systemd-run --pty --pipe --wait --property=EnvironmentFile=/run/secrets/saved-bookmark-sync-env \
  saved-bookmark-sync --config /root/saved-bookmark-sync.toml import --from pinboard --to linkding --dry-run
```

In step 7, copy to `settings` what you changed in the file, and turn the timers back on in a
rebuild. For step 8, turn them off again the same way, and first bring the file up to date
with `settings`. Delete it after step 8.

## What `cleanup` does

`cleanup` repairs the bookmarks already on Pinboard and linkding: URLs, tags and titles.
It touches only bookmarks it recognizes as that source's, rewrites one only when a field
changes, and takes `--dry-run` to preview. `cleanup --all` runs github, reddit and
hackernews in turn over each destination's bookmarks.

**It leaves duplicates alone unless told to [merge them](#duplicates)**, so by default it
deletes nothing but the old copy of a bookmark it moved. Don't edit or save bookmarks on
Pinboard while it runs: it writes what it read at the start, so an edit to one it is changing
is lost, and one saved at the old URL of a bookmark it is moving can be deleted. One saved at
the URL a bookmark is moving to stays with merging off, and is written over with merging on.

**Some rewrites are refused** and reported, leaving the bookmark and any duplicate
untouched. Cleanup won't write over a bookmark it couldn't read this run. When it merges, it
won't merge bookmarks that disagree about being public, or one whose notes the merged record
has no room for, or whose tags would crowd out the note already there. A bookmark it
couldn't read is tried again next run; resolve the others by hand.

**Two bookmarks whose URLs differ only in spelling are left alone**, as with `/é/` and
`/%C3%A9/`, or a host in capitals. Where Pinboard lists both, a change to one could reach
the other. `cleanup` names both on every run; delete one by hand.

**Long notes are cut, but not yours.** Pinboard's API carries the note in the request URL,
so a note too long for it is cut, with a marker, when written (and logged). Tags and other
fields are always sent whole, which leaves the note less room; when they leave none, the
note is cut to Pinboard's own limit or dropped. All of it together may take about 8,000
bytes, but Pinboard's website can save a longer note. `cleanup` leaves such a bookmark
alone, its tags and URL too, and names it on every run, `--dry-run` included, as long as it
would change anything there. Shorten the note by hand to have it cleaned up. Only a note
that `sync` wrote, and `cleanup` writes anew, may still be cut.

`cleanup` doesn't rewrite a note already stored cut, and cuts it no further unless `sync`
wrote it. If Pinboard still rejects a `cleanup` write as too long, nothing is written or
deleted for that bookmark and it counts as refused; `--dry-run` can't foresee this. `sync`
retries a new bookmark with a shorter note instead. A bookmark too long even with no note
is never sent: `sync` fails it, and `cleanup` refuses it before writing anything, which
`cleanup --dry-run` shows (`sync`'s dry run can't).

**A Pinboard bookmark with no title gets its address as one** when `cleanup` changes
something else about it, as Pinboard requires a title. The log says so; `--dry-run` doesn't.
When a bookmark whose title is only its address moves, the old address goes: Pinboard gets the
new one as title, and linkding none, for which it shows the address.

- **Reddit**: moves each Reddit bookmark to your `reddit_domain` (default
  `old.reddit.com`), unwrapping `over18` redirects. One on a site of Reddit's that isn't
  the forum, such as `developers.reddit.com`, is left alone. A bookmark already on some
  `[[reddit]]` account's domain stays there, with that account's tag settings, and with
  merging on, a post stored on several collapses onto the first listed. It normalizes tags
  (every `tags` entry and a correctly-cased `subreddit:<sub>`, dropping legacy duplicates)
  and tags comments `reddit-comment`. Through Reddit's `/api/info`, which needs the
  cookie, it tags `over_18` posts `nsfw`, replaces placeholder titles, fills the empty
  note of a post with what `sync` would write, also on a bookmark you saved by hand, and
  adds the author, flair and media tags `sync` writes, each only when no tag with that
  prefix exists yet. A comment is tagged from its own entry, never its post's. With
  `--no-nsfw --no-titles` and no `use_post_date`, it skips `/api/info` and needs no cookie.
- **GitHub** (needs the GitHub token): canonicalizes repo URLs to
  `https://github.com/<owner>/<repo>` (https, lowercase host, no `.git`, trailing slash,
  query or fragment), leaving deeper links like `/issues` alone, and follows renames and
  transfers through the API. A bookmark on Pinboard whose URL differs only in the host's
  capitals stays as it is spelled. It refreshes only what `sync github` wrote: notes when
  empty or in sync's shape; base, `lang:` and owner tags on bookmarks carrying an
  account's first non-empty `tags` entry (`github-star`), with that account's settings;
  the title while it is still `owner/repo`, blank or the bookmark's address; and, under
  `use_post_date`, the running account's star date while title and notes are still the
  tool's. So a repo saved by hand or by `sync hackernews` keeps its title, tags and date.
  A repo gone (404), blocked (DMCA 451, ToS 403) or behind SSO the token can't use keeps
  only the URL fix, with a warning for the last two. With a query or fragment its URL stays
  too, as it may be a page that is no repo, such as `github.com/topics/rust?l=go`.

  Gists get the same treatment in a second pass, unless the running account has
  `gists = false`. Each is canonicalized to `https://gist.github.com/<owner>/<id>`,
  owner-less links included. Its tags, and its title while sync's, are refreshed only
  when it carries an account's markers: the first `gist_tags` entry and the first one
  `tags` lacks (`github-star` and `github-gist` by default), so a hand-saved gist tagged
  `github-star` keeps its title and tags. When every `gist_tags` entry is also in
  `tags`, the first alone is the marker, so a hand-saved gist with that tag counts as
  synced. Under `use_post_date` a gist is re-dated by `gist_post_date` while its title
  and notes are still the tool's. A deleted gist keeps its URL.
- **HackerNews**: rewrites favorited story bookmarks on `news.ycombinator.com/item?id=…`
  to the linked article, re-deriving title, `HN Link:` notes and tags; comments keep their
  permalink. The title Hacker News gives replaces the bookmark's, also one you edited by
  hand, and a comment's becomes `HN: Comment by <user>`. A link to a comment within a page
  (`item?id=1#2`) is left alone. It needs only the destinations' tokens.
  `--link-discussions` goes the other way: for each article bookmark you tagged with the
  marker (`find-hn`, or `--tag-link` / `tag_link`), it looks the URL up on HN and, if
  there is a discussion, adds an `HN Link:` line and swaps the marker for the HN base
  tags. A bookmark whose note leaves no room for that line on Pinboard is left alone, with
  a warning on every run.

`cleanup reddit` also moves, re-tags and (under `use_post_date`) re-dates an HN story
that links a Reddit post, and `cleanup github` canonicalizes and follows renames for one
linking a repo. `sync hackernews` still recognizes those, except a renamed repo's: a
sync reading that far back re-adds the story at the old URL, and the next
`cleanup github` merges it back, or with merging off leaves it there.

### Duplicates

Each service keeps one bookmark per URL, so when `cleanup` would move one to a URL another
has (an HN story whose article you also bookmarked, a repo starred under its old and new
names), one of them has to go. By default none does:

- The bookmark at the new URL is still cleaned up. The other is left exactly as it is, under
  its old URL.
- When several would move to a URL nothing has, one moves and the others are left. The next
  `sync` finds the one that moved, so it doesn't add another.
- One that would move to the URL of a bookmark left alone stays too.

Each run logs them, `--dry-run` lists them too, and the run doesn't fail:

```text
INFO  pinboard: hackernews: leaving https://news.ycombinator.com/item?id=42 alone: it is a duplicate of https://example.com/x
INFO  pinboard: hackernews: 1 bookmark(s) left alone because of duplicates, each logged above; see `merge_duplicates`
```

`merge_duplicates = true` in a `[[pinboard]]` or `[[linkding]]` entry, or in
`[defaults.pinboard]` or `[defaults.linkding]`, has `cleanup` merge them there, on scheduled
runs too. `--merge-duplicates` does it for one run on every destination it covers, and
`--merge-duplicates=false` turns it off for one. Tags are unioned, notes concatenated, and
the bookmark already there keeps its title, date and to-read state, but takes the other's
title when its own is blank or only its address. **The absorbed bookmark is then deleted**,
and when the merge adds nothing, that delete is all it does. So read the `absorb <url>` lines
first, one per bookmark a merge would delete:

```sh
saved-bookmark-sync cleanup --all --merge-duplicates --dry-run
```

Merging or not, bookmarks that would swap URLs, as after two repos swapped names, or move
in a longer ring, are refused and stay, and so is any that would merge into one of them,
or that waits for one that stays. Every run names them. One would have to be written over
another, which a failed write would lose.

With merging off:

- The log lines come back on every run, as the tool keeps no record of what it told you.
- Moving a bookmark on Pinboard takes a write and then a delete. If the delete fails, so does
  the run, and the copy at the old URL stays until you delete it or merge.
- A bookmark you save on Pinboard during the run, where another is to move, is kept, and so is
  the other. With merging on, it is written over.
- If Pinboard doesn't answer a move at first, the next try can't tell its own first write from
  such a bookmark, so the old copy stays. The log says so.
- Of several on linkding, the one left behind may have saved page copies or uploaded files.
  It can't be merged later, as that would lose them. With merging on from the start, `cleanup`
  picks the one to keep by that.

### On linkding

- **A bookmark keeps its identity.** Moving one to a new URL changes only the URL, so its
  page copies, date and everything else stay. The one of `notes` and `description` that
  `note_field` doesn't name is never written, except to clear it when the note moves out.
- **Archived bookmarks** are cleaned up like any other. When an archived and an active one
  merge, the active one's title, note, date and unread state lead, and the result is active.
  With merging off, an archived one at the new URL keeps it, and of several moving to a free
  one, an active one moves.
- **A merge is refused** when the bookmark it would delete has saved page copies or uploaded
  files, or text in the field `cleanup` doesn't write, such as a description linkding
  fetched. The tool's own note there is merged like any other. When several move to a new URL
  and one of them can take in the rest without such a loss, that one is kept. Merge the
  others by hand.
- **A merge waits for a page copy** linkding has yet to finish of the bookmark that is kept,
  since linkding ends one by saving the bookmark as it was before. The next run merges them.
  If the log names the same bookmark on every run, the copy is stuck: remove it in linkding.
- **Changes made meanwhile win.** Each bookmark is read again just before it is changed or
  deleted, and before a failed write is tried again, and left for the next run if it was
  edited. Before a delete, so is the one it was merged into. linkding offers no way to rule
  out an edit in the instant between those reads and the write. Its bulk action "Refresh from
  website" also saves a bookmark as it was before, and nothing shows that it is running, so
  don't use it during a `cleanup`.
- **An outage ends the run on that linkding** after a few failures in a row, or five minutes
  lost to failures in all, and the others are still cleaned up. So does a refused token. The
  next run picks up what is left. Once linkding has taken one write, a failed one isn't tried
  again until the next run, so a few bookmarks it never takes don't hold up the rest.
- **A `>` quote that isn't the current description is yours.** On a star or a gist it could be
  either, so `cleanup github` leaves such a note alone, and with it a star's date and a
  gist's title. So a description `sync` saved with `quote_style = "markdown"`, the default,
  doesn't follow later changes on GitHub. One saved as `<blockquote>` does, but with that
  setting only until the next `cleanup`, which writes it as `>`. With `quote_style = "html"`
  it keeps following them, as on Pinboard.
- **A changed `note_field` or `quote_style` converts the tool's own notes:** those that say
  exactly what `sync` would write today. Every other stays as it is and where it is: one you
  added to, or one whose source has since been edited or deleted. With text in both fields
  nothing is moved between them, but a note in the one in use still has its quotes changed.
  A dry run shows each conversion:

  ```console
  $ saved-bookmark-sync cleanup --all --destination linkding --dry-run
  [dry-run] https://github.com/o/repo
            notes -> > A fast tool
            move the note from notes to description
  ```

  Here `note_field` is now `"description"`: `notes ->` is the note, whichever field it is in.
- **URLs that differ only as linkding ignores**, by the host's case, a trailing slash or the
  order of the query, count as the same, so `cleanup` doesn't change one into the other.
  Where the target is held under a rarer spelling, such as `https://example.com:443/`,
  nothing is merged or moved there.
- **A tag counts whatever its case**, as linkding holds each in one spelling. So a star tagged
  `GitHub-Star` there is one of `sync github`'s, and keeps that spelling. `cleanup github`
  refreshes all it would of any other, a note that is only a `<blockquote>` and, with
  `use_post_date`, the date included. Prefixes match the same way, so your own
  `Lang:Learning` on a star is replaced like `lang:learning`. On Pinboard only
  `github-star`, spelled as configured, marks a star.
- **A tag linkding adds itself**, by the auto-tagging rules in its settings, is left on. When
  all `cleanup` would change is to remove a tag, it asks linkding whether the rules add it,
  and linkding then loads the bookmarked page. After three such questions fail, it leaves
  those tags on.
- If the Internet Archive setting is on, linkding asks for a new snapshot of a moved URL.

### Several accounts of one source

`cleanup` runs as one account per source: the one named, else the first (each source's
first under `cleanup --all`). Its dating settings apply to the whole source, and its tag
settings can rewrite what another account's `sync` wrote:

- **HackerNews** adds the running account's tags to every favorited comment and text
  post. Keep tag settings the same across HackerNews accounts.
- **GitHub** uses the settings of the account whose base tag a star carries (the running
  account's when two share one), so accounts sharing `github-star` add their tags to
  each other's stars, and cleanup run as an account whose prefix starts another's
  (`lang:` and `lang:work:`, on linkding whatever their case) drops the other's prefixed
  tags. On linkding, base tags that differ only in case count as shared, but with both
  accounts' prefixes, so one account's cleanup can replace a tag under the other's. Gists
  behave the same by their `gist_tags` markers. Give each account its own base tag and a
  first `gist_tags` entry no other account holds (never `github-gist`), or the same tag
  settings.
- **Reddit** shapes a bookmark with the tags of the account whose `reddit_domain` it is
  on, the running account's when several share a domain, so accounts sharing a domain
  add their tags to each other's bookmarks. Give each account its own `reddit_domain`,
  or the same tag settings.

## What `backup` does

`backup` only reads. It snapshots every service to a directory, so your data doesn't
depend on Pinboard or the sources keeping it. It also keeps what `sync` drops: every API
field, not only the few `sync` uses, and, in each source's snapshot, the full text of
notes Pinboard stores cut.

```
<dir>/raw/pinboard.json                      # posts/all with meta=yes, every field
<dir>/raw/pinboard-work.json                 # the same for a `[[pinboard]]` named "work"
<dir>/raw/linkding.json                      # every bookmark that isn't archived
<dir>/raw/linkding-archived.json             # every archived one
<dir>/raw/reddit-main.json                   # every saved.json page envelope
<dir>/raw/github-personal.json               # every /user/starred entry
<dir>/raw/github-personal-gists.json         # every /gists/starred entry
<dir>/raw/hackernews-me.json                 # every Algolia response
<dir>/raw/hackernews-me-favorites.html       # the scraped favorites pages
<dir>/normalized/<same stems>.json           # the same items as domain bookmarks
<dir>/manifest.json                          # run timestamp, version, per-file counts
```

- `raw/` and `normalized/` come from one read, so they describe the same moment. `raw/`
  keeps every field but isn't byte-for-byte: a service's pages are merged into one file,
  which sorts object keys. Pages of items flatten into one array (GitHub, Pinboard,
  linkding); anything else is one element per page (Reddit, Algolia). HackerNews
  favorites are HTML pages joined behind marker comments.
- linkding's saved page copies, favicons and preview images aren't in the snapshot, only
  the bookmarks. They are read until two reads in a row find the same ones, up to five
  times, after which the backup fails and the last snapshot stays. From the third read
  on, each request asks for a whole list, which the server must start answering within a
  minute.
- `normalized/` has one shape for every service: `url`, `title`, `note`, `tags`,
  `timestamp`, `public`, `read_later` and the source's `dedup_key`, plus `archived` for
  linkding, whose `note` is its notes, or its description when it has none.
- Each run replaces the last snapshot in place, with no history or pruning; point a
  backup tool (git, borg, Time Machine) at the directory for that. Files are written
  atomically at mode 0600, and a body that doesn't parse never overwrites a good file.
  Run one backup at a time per directory.
- `manifest.json` is written last, and has `complete: false` while a run is going, so a
  killed one leaves it so. If a target fails it stays false and lists the `failed`
  targets. Each file's entry has its own `generated_at` and counts `items`, or `pages`
  for page envelopes. A narrowed run such as `backup pinboard` updates only its own
  entries. A file that isn't a trustworthy snapshot gets an `unusable` reason. One with no
  entry, as a killed or failed run can leave, is unchecked, and is kept like a good one.
- Each source stops at a page cap against runaway paging. Hitting it fails the target, and
  so do pages that lead back to one already read, a Hacker News page that leads to another
  site, and favorites of which Algolia returns none. Such a read never replaces a good
  snapshot: it goes in `<dir>/incomplete/`, with the same layout, until the target's next
  good run deletes it. With no good snapshot yet, it is written in the usual place. An answer
  in a shape the tool doesn't know fails the target too. It is kept the same way where it
  could be read to the end, and otherwise nothing is written.
- An account that suddenly has no bookmarks at all fails its target and keeps its last
  snapshot, since a service's fault looks the same. If you did empty it, delete the
  `normalized/` file the error names and run the backup again.
- The directory comes from `--out DIR` or `[backup].directory`, with no default, and an
  empty one is an error. `backup <target>` runs one service or account, and `--all` every
  Pinboard account plus every configured account. With `[[linkding]]` entries and no
  `[[pinboard]]` one, `--all` leaves Pinboard out. Backing up a source needs no Pinboard
  token. `--dry-run` prints the file plan but still fetches everything.

**Restoring.** No command writes a snapshot back. It is for you to read, or a script:

- `raw/pinboard.json` is the JSON of Pinboard's API. Pinboard takes files at
  [settings → import](https://pinboard.in/settings/import/), but it isn't tested whether
  that takes this one.
- `raw/linkding.json` and `raw/linkding-archived.json` hold the fields that linkding's API
  takes for a new bookmark, one element each.
- `normalized/` is the easiest to convert, being the same for every service, but holds less.
- A Reddit, GitHub or HackerNews snapshot is a record of what you saved. None of them takes
  such a list back.

Check `manifest.json` first. `complete: true` is only about the targets of the last run; it
says nothing about the others. For those, or when it is false, rely on a file only if it has
an entry with no `unusable` reason, whose `bytes` is the file's size and whose
`generated_at` is the same as for the target's other files.

## What `doctor` does

`doctor` checks every Pinboard account, every `[[linkding]]` entry, the backup directory
(when one is configured) and every configured account, by fetching each source. It
prints a ✓ or ✗ line per check and exits non-zero if any failed. It checks only the
accounts in the config, so an account given only by flags isn't checked. With
`[[linkding]]` entries and no `[[pinboard]]` one, it leaves Pinboard out. Right after another
run it can wait up to five minutes for Pinboard, and says so.

## Config file

A TOML file passed with `--config` (or `$SAVED_BOOKMARK_SYNC_CONFIG`) holds an array of
accounts per source, a `[[pinboard]]` entry per Pinboard account and a `[[linkding]]` entry
per linkding user to write to, and optional `[hooks]`, `[backup]` and
`[defaults.<source or destination>]` tables. `saved-bookmark-sync config example` prints
every key with its default and a note on it, so start from it. Its source is
[`src/config.example.toml`](src/config.example.toml).

```sh
saved-bookmark-sync config example > saved-bookmark-sync.toml
$EDITOR saved-bookmark-sync.toml
saved-bookmark-sync config check saved-bookmark-sync.toml
saved-bookmark-sync --config saved-bookmark-sync.toml sync --all --dry-run
```

```toml
[[pinboard]]
token_file = "/run/secrets/pinboard-token"
use_post_date = true          # for every source...
override = { public = false, github = { public = true } }

[defaults.reddit]
use_post_date = false         # ...but not for reddit accounts...

[[reddit]]
name = "main"
username = "you"
cookie_file = "/run/secrets/reddit-cookie"
use_post_date = true          # ...except this one

[[github]]
name = "personal"
token_file = "/run/secrets/github-token"

[[hackernews]]
username = "you"
```

Every key is optional but a `[[linkding]]` entry's `url`, and an unknown key is an
error. The first of these that sets a value wins:

1. the flag
2. the destination's `override` for the source (`github = { … }` above)
3. the destination's `override`
4. the source's account
5. `[defaults.<source>]`
6. the `[[pinboard]]` or `[[linkding]]` entry
7. `[defaults.pinboard]` or `[defaults.linkding]`
8. the built-in default

So a source's own settings beat a destination's plain ones, and `override` is how a
destination insists. It takes `public`, `toread`, `limit`, `use_post_date`,
`post_date_max_age_days` and `cleanup_stale_to_now`. The auth-failure hook is a source's
alone: flag → account → `[defaults.<source>]` → `[hooks]`.
[`merge_duplicates`](#duplicates) is a destination's alone, since the bookmarks merged can be
from several sources: flag → entry → `[defaults.<destination>]`.

**Several destinations.** `sync`, `cleanup`, `backup --all` and `doctor` cover every
`[[pinboard]]` and `[[linkding]]` entry. `--destination NAME` narrows `sync` or `cleanup`
to one, and `backup pinboard NAME` or `backup linkding NAME` a backup. An entry with no
`name` is called `pinboard` or `linkding`. If one can't be read, the others are still
written and the run then fails, naming it. Each entry needs its own token, for its own
account. With several `[[pinboard]]` entries, `--pinboard-token` is accepted only beside a
destination's name. With only `[[linkding]]` entries, every command leaves Pinboard out.

**Selecting accounts.** A command uses the account named, else the first of that source:

```sh
saved-bookmark-sync --config ./config.toml sync github personal   # one named account
saved-bookmark-sync --config ./config.toml sync github --all      # every github account
saved-bookmark-sync --config ./config.toml sync --all             # every account, every source
saved-bookmark-sync --config ./config.toml cleanup --all          # github, reddit, then hackernews
```

An account's selector is its `name`, else its `username` (Reddit and HackerNews), so
`username = "alice"` is `sync reddit alice`; a GitHub account needs a `name`. At most
one account per source may lack a selector, and no two selectors may make the same
backup filename (`a.b` and `a/b`, `Alice` and `alice`, `default` and no selector, or, for
GitHub, whose gists get a file of their own, `personal` and `personal-gists`). A username
from a flag, a variable or a file doesn't count.

A credential or username flag is for one account. With several of the source, `backup`
takes it only beside an account's name, and `<source> --all` not at all. `backup`
refuses one that is known to be another user's than the account's, whose files it would
write. When the account's own user can't be read, it refuses the flag if the account has
files in the directory already, and else warns. An entry that sets no user takes any. A
GitHub token or Reddit cookie doesn't say whose it is, so be sure to name the right
account.

**Tags are config-only**; there are no tag flags. Setting `tags` replaces the default
list, so include the base tag yourself. Setting a prefixed or conditional tag to `""`
disables it. A tag or prefix with whitespace or a comma is rejected, and values placed
in a prefix are slugged (`Jupyter Notebook` → `lang:jupyter-notebook`). `reddit_domain`
is a bare host, with no scheme, path or port.

**Dating by the source post date.** With `use_post_date`, a bookmark is dated to when
the item was posted (Reddit `created_utc`, HackerNews `created_at`) or starred (GitHub).
A gist has no star date, so `gist_post_date` picks `now` (the default), `created` or
`updated`. `cleanup reddit` reads the date from `/api/info` and so needs the cookie;
`cleanup github` reads the star list. `post_date_max_age_days` (default 30) bounds how
far back: an older post gets "now" from `sync`, while `cleanup` keeps the bookmark's
date unless `cleanup_stale_to_now` re-dates it to now, at most once per cap period. A
cap of `0` with `cleanup_stale_to_now` is rejected. When the source gives no date, the
bookmark's date is left alone.

## Utility commands

- `config example` prints the commented template above; it is built into the binary, so
  it always matches the version you run.
- `config check <file>` validates a config as a run would: unknown keys, bad values,
  whitespace or commas in tags, a malformed `reddit_domain`, account names that are the
  same or make the same backup file, a secret set two ways and a `*_env` that isn't a
  variable's name. It opens no `*_file` path and contacts no service; `doctor` does that.
  An error exits non-zero and names the key, plus the line for a syntax or type error,
  never the value, except a tag that two keys of `import` contradict each other over:

  ```console
  $ saved-bookmark-sync config check saved-bookmark-sync.toml
  saved-bookmark-sync.toml: OK (1 reddit, 0 github, 1 hackernews account(s); 1 pinboard, 0 linkding destination(s))
  $ saved-bookmark-sync config check typo.toml
  ERROR parsing config: line 3, column 1: unknown field `tokn`, expected one of `token`, …
  ```

- `completions <shell>` prints a script for `bash`, `zsh`, `fish`, `elvish` or
  `powershell`. Re-run it after upgrading, and reload the shell (`compinit` for zsh):

  ```sh
  saved-bookmark-sync completions bash > ~/.local/share/bash-completion/completions/saved-bookmark-sync
  saved-bookmark-sync completions zsh > ~/.zfunc/_saved-bookmark-sync     # any dir on $fpath
  saved-bookmark-sync completions fish > ~/.config/fish/completions/saved-bookmark-sync.fish
  ```

- `man` prints a roff man page: `saved-bookmark-sync man | man -l -`.

## Running as a NixOS service

The flake exports `nixosModules.saved-bookmark-sync` (alias `nixosModules.default`). It
renders `settings` to a TOML file in the Nix store, so keep secrets out of it, and runs
each timer as a hardened `DynamicUser`:

```nix
{
  imports = [ inputs.saved-bookmark-sync.nixosModules.default ];

  services.saved-bookmark-sync = {
    enable = true;
    settings = {
      pinboard = [ { token_file = config.sops.secrets.pinboard-token.path; } ];
      reddit = [
        {
          username = "you";
          cookie_file = config.sops.secrets.reddit-cookie.path;
        }
        { enable = false; name = "alt"; }      # configured but skipped
      ];
    };
    # sync.schedule = "*:0/30";               # sync timer; default every 30 minutes
    cleanup.enable = true;                   # cleanup --all on its own timer…
    # cleanup.schedule = "Mon *-*-* 00:20:00";  # …default Mondays at 00:20
    backup.enable = true;                    # backup --all on its own timer…
    # backup.schedule = "*-*-* 00:10:00";   # …default every day at 00:10
    # backup.directory = "/var/lib/saved-bookmark-sync/backup";  # default location
  };
}
```

An account with `enable = false` stays configured but is left out of the runs.
`backup.directory` must stay under the `StateDirectory` (`/var/lib/saved-bookmark-sync`),
the only place the `DynamicUser` can write. The snapshot is readable by root only, since
the state directory is under the 0700 `/var/lib/private`, so fetch it with a root job.

The units run one at a time: one that is due while another runs waits for it, with
systemd 258 or later. A `systemctl start` of one waits too, and returns when that unit's
own run is over; `systemctl list-jobs` shows what is waiting. If you set schedules of your
own, keep them more than five minutes apart: Pinboard lists all bookmarks only once in five
minutes, and a run that starts sooner waits up to that long. A rebuild doesn't stop a run
that is going. A unit that hangs holds up the other two. There is no limit by default, as a
first `cleanup` can take hours; to set one, give the unit a `TimeoutStartSec`, such as
`systemd.services.saved-bookmark-sync.serviceConfig.TimeoutStartSec = "2h"`. The time it
waits for another unit doesn't count, but a wait for Pinboard does.

systemd reads each account's `*_file` as root and hands the unit a private copy
(`LoadCredential`), so a root-only secret works, and its value stays out of the store and
the unit's environment. A file that doesn't exist fails the unit before it starts. To run a
command by hand, see [On NixOS](#on-nixos).

With one env file for every secret, set `environmentFile` to its path and name each
variable in `settings`, such as `pinboard = [ { token_env = "PINBOARD_TOKEN"; } ]`. The
module requires a token, from one of the two, for every `pinboard` and `linkding` entry,
and refuses a token or cookie written in `settings` itself.

`onAuthFailure` sets the [auth-failure hook](#auth-failure-hook) for every unit. The
hook runs inside the unit's sandbox: its `PATH` has only the service defaults, so call
other programs by store path (`${lib.getExe pkgs.curl}`), and only IPv4/IPv6 sockets
work, so `systemctl`, `logger` and desktop notifiers fail. A host without `/bin/sh`
needs a package providing `bin/sh` on each unit's `path`.

## Troubleshooting

- **Start with `doctor`**, which checks every account in the config, and `config check`
  for the config. Add `-v` to see response bodies.
- **Reddit cookie expired**: the run exits non-zero and the hook fires. Copy a fresh
  `reddit_session` (see [Authentication](#authentication)).
- **"blocked by network security"**: Reddit's edge refuses some requests even with a
  valid cookie ([#78](https://github.com/thanegill/saved-bookmark-sync/issues/78)). No
  hook fires, since a new cookie won't help. When it blocks `/api/info`
  ([#89](https://github.com/thanegill/saved-bookmark-sync/issues/89)), `cleanup reddit`
  reads the account's saved listing instead, which needs its `username`. A post in the
  listing gets every fix; a comment gets its tags when it is listed, and its NSFW and
  title fixes when its thread is. Other bookmarks get only URL and tag normalization.
  The run exits 0 with one warning saying how many bookmarks took each path. It fails if
  the listing can't be read or no username is set, and a refused cookie still fires the
  hook.
- **"Pinboard lists the bookmarks once in five minutes"**: a run that starts too soon after
  another waits up to that long and goes on. If Pinboard still refuses then, or asks for a
  longer wait, the run fails.
- **GitHub SSO or blocked-repo warnings**: the repo gets only its URL fix. For SSO,
  authorize the token for that organization.
- **A refused cleanup rewrite** leaves the bookmark and its duplicate as they are, for
  you to resolve by hand. A bookmark refused because its source couldn't be read is
  retried on the next run.
- **"leaving … alone" on every `cleanup`**: two bookmarks belong at one URL. Delete one, or
  [let `cleanup` merge them](#duplicates).
- **Behind a proxy**: set `HTTPS_PROXY` to its address, and every `https://` request goes
  through it. If it makes certificates of its own, set `SSL_CERT_FILE` on Linux to a PEM
  file with its root certificate. macOS trusts what is in the keychain instead.

## Roadmap

- **Tag bundles**, which need Pinboard's API v2 (a 2021 draft, not yet deployed).
- **Prune mode**, opt-in and dry-run first, removing bookmarks a source no longer has.
- **More sources**: RSS/Atom, Mastodon bookmarks, Lobsters.
- **A `--format json` run summary** and a general post-run hook.

## Development

Run everything through the Nix dev shell so versions match the flake:

```sh
nix flake check        # builds the package, runs all tests and every other check that needs no internet
nix develop --command cargo test
nix develop --command cargo fmt
nix fmt                # formats the Nix files
```

[CLAUDE.md](CLAUDE.md) lists more commands and describes the architecture.
