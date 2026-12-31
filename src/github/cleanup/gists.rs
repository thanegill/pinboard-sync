//! `cleanup github`'s gist pass: each gist moves to `gist.github.com/<owner>/<id>`, and
//! what `sync github` wrote of it is refreshed, under the repo pass's ownership rules.

use std::collections::{BTreeSet, HashMap, HashSet};

use url::Url;

use super::{html_quotes, is_word_or_current, retag};
use crate::bookmark::{is_no_title, AccountState, Bookmark, BookmarkStore};
use crate::cleanup_pass::{run_pass, CleanupPass, Plan};
use crate::config::own_then_configured;
use crate::github::gists::{gist_root_id, is_gist_host, GistConfig, GitHubGist, FILES};
use crate::github::{GitHubClient, GitHubConfig};
use crate::htmltext::{blockquote, collapse_whitespace, is_lone_blockquote};
use crate::source::SourceError;
use crate::tags::{TagCase, Tags};
use crate::timefmt::DateOpts;

/// Plan every gist bookmark in the live view, after the repo pass's writes, unless the
/// running account has `gists = false`. `configured` is as for the repos.
///
/// The starred gists are read once and planned from; only a gist not among them is looked
/// up alone. A failed read fails the pass before any plan, so it can't make every gist look
/// reached, and a halt there comes back as itself.
pub(super) async fn run<S: BookmarkStore + AccountState>(
    store: &S,
    client: &GitHubClient,
    dates: DateOpts,
    configured: &[GitHubConfig],
) -> Result<(), SourceError> {
    if !client.config.gists.enabled {
        return Ok(());
    }
    let gist_bookmarks = store.snapshot(|bookmark| is_gist_host(&bookmark.url));
    let starred = if gist_bookmarks
        .iter()
        .any(|bookmark| gist_root_id(&bookmark.url).is_some())
    {
        client.starred_gists().await?
    } else {
        HashMap::new()
    };
    let pass = GistCleanupPass {
        client,
        starred,
        configs: gist_configs(&client.config, configured, store.tag_case()),
        tag_case: store.tag_case(),
        html_quotes: html_quotes(&gist_bookmarks),
    };
    run_pass(store, &gist_bookmarks, "github gists", dates, &pass)
        .await
        .into_result()
}

/// The tags every gist synced under `cfg` carries: the first non-empty `gist_tags` entry,
/// and the first that `tags` lack. No single tag will do: the default `gist_tags` are the
/// account's `tags` plus `github-gist`, which all accounts share, and `github-star` also
/// marks a hand-saved gist tagged like a star. Two, not every entry, so a tag added to
/// `gist_tags` later still reaches older gists. With every entry also in `tags` the first
/// is the sole marker, and a gist tagged like a star counts.
pub(super) fn markers(cfg: &GitHubConfig, tag_case: TagCase) -> BTreeSet<String> {
    let mut gist_tags = cfg.gists.tags.iter().filter(|tag| !tag.is_empty());
    let first = gist_tags.clone().next();
    let is_a_stars = |tag: &str| cfg.tags.iter().any(|own| tag_case.is_same(own, tag));
    let own = gist_tags.find(|tag| !is_a_stars(tag));
    let markers = first.into_iter().chain(own);
    markers.cloned().collect()
}

/// One account's gist config, with the [`markers`] of the gists it synced.
struct MarkedGistConfig {
    markers: BTreeSet<String>,
    config: GistConfig,
}

impl MarkedGistConfig {
    /// Whether a bookmark tagged `tags` is synced under this config.
    fn syncs(&self, tags: &Tags, tag_case: TagCase) -> bool {
        let mut markers = self.markers.iter();
        markers.all(|marker| tag_case.has(tags, marker))
    }
}

/// The gist configs of `own`, then `configured`: one per set of [`markers`], the client's
/// own where they share one, and none without a marker. Sets that differ in case are two, as
/// base tags are to [`super::star_configs`].
fn gist_configs(
    own: &GitHubConfig,
    configured: &[GitHubConfig],
    tag_case: TagCase,
) -> Vec<MarkedGistConfig> {
    let mut configs: Vec<MarkedGistConfig> = Vec::new();
    for cfg in own_then_configured(own, configured) {
        let markers = markers(cfg, tag_case);
        if !markers.is_empty() && !configs.iter().any(|seen| seen.markers == markers) {
            configs.push(MarkedGistConfig {
                markers,
                config: cfg.gists.clone(),
            });
        }
    }
    configs
}

/// Re-shapes one gist-root bookmark: its canonical URL, and the notes, title, tags and date
/// the tool owns of it. A deleted or refused gist keeps its URL.
struct GistCleanupPass<'a> {
    client: &'a GitHubClient,
    /// The starred gists, keyed by id, from [`GitHubClient::starred_gists`].
    starred: HashMap<String, GitHubGist>,
    /// One per distinct set of marker tags, from [`gist_configs`].
    configs: Vec<MarkedGistConfig>,
    tag_case: TagCase,
    /// From [`html_quotes`].
    html_quotes: HashSet<Url>,
}

impl CleanupPass for GistCleanupPass<'_> {
    async fn plan(&self, bookmark: &Bookmark) -> Result<Plan, SourceError> {
        let Some(id) = gist_root_id(&bookmark.url) else {
            return Ok(Plan::Skipped);
        };
        let looked_up;
        let gist = match self.starred.get(&id) {
            Some(gist) => gist,
            None => match self.client.gist(&id).await? {
                Some(gist) => {
                    looked_up = gist;
                    &looked_up
                }
                None => return Ok(Plan::Unchanged),
            },
        };
        let syncing: Vec<&GistConfig> = self
            .configs
            .iter()
            .filter(|marked| marked.syncs(&bookmark.tags, self.tag_case))
            .map(|marked| &marked.config)
            .collect();
        let synced = !syncing.is_empty();

        let mut title = collapse_whitespace(&bookmark.title, " ");
        let mut note = bookmark.note.clone();
        let mut tags = bookmark.tags.clone();
        let is_users_quote =
            !self.html_quotes.contains(&bookmark.url) && !note_is_current(&bookmark.note, gist);
        let quoting_note = if is_users_quote { "" } else { &bookmark.note };
        let owns_title = synced
            && (is_no_title(&title, &bookmark.url)
                || title_is_tool_generated(&title, quoting_note, gist));
        let owns_note = !is_users_quote && note_is_tool_generated(&bookmark.note, gist, synced);
        if owns_note {
            note = gist.note();
        }
        if owns_title {
            title = gist.title();
        }
        if synced {
            tags = refresh_tags(tags, gist, &syncing, self.tag_case);
        }
        let timestamp = syncing
            .first()
            .filter(|_| owns_title && owns_note)
            .and_then(|cfg| gist.post_date(cfg.post_date));
        Ok(Plan::Bookmark(Bookmark {
            url: gist.canonical_url().unwrap_or_else(|| bookmark.url.clone()),
            title,
            note,
            tags,
            timestamp,
            public: bookmark.public,
            read_later: bookmark.read_later,
        }))
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "`plan` was answered before this is asked, and its answer kept, so nothing fails; \
                  `None` would leave the note as it is"
    )]
    async fn own_note(&self, bookmark: &Bookmark) -> Option<String> {
        let id = gist_root_id(&bookmark.url)?;
        if let Some(gist) = self.starred.get(&id) {
            return Some(gist.note());
        }
        let gist = self.client.gist(&id).await.ok()??;
        Some(gist.note())
    }
}

/// `note` split from the `Files:` line [`gist_note`](crate::github::gists::gist_note) ends
/// it with: after a blank line, or the whole note for a gist with no description. Not split
/// from one with words of the user's in it: the list must be `gist`'s current one, or each
/// entry a current filename or free of whitespace.
fn split_files_line<'n>(note: &'n str, gist: &GitHubGist) -> (&'n str, Option<&'n str>) {
    let filenames: Vec<&str> = gist.filenames().collect();
    let is_a_list = |files: &str| {
        is_word_or_current(files, [filenames.join(", ").as_str()])
            || files
                .split(", ")
                .all(|name| is_word_or_current(name, filenames.iter().copied()))
    };
    match note.rsplit_once(&format!("\n\n{FILES}")) {
        Some((body, files)) if is_a_list(files.trim()) => (body, Some(files.trim())),
        _ => match note.strip_prefix(FILES) {
            Some(files) if is_a_list(files.trim()) => ("", Some(files.trim())),
            _ => (note, None),
        },
    }
}

/// `note` without its `Files:` line ([`split_files_line`]).
fn without_files_line<'n>(note: &'n str, gist: &GitHubGist) -> &'n str {
    split_files_line(note, gist).0
}

/// Whether a gist's `note` is the tool's, so a rebuild may replace it: empty, or the
/// description in a `<blockquote>`, with or without a `Files:` line. On a `synced` gist any
/// lone `<blockquote>` and file list count, so an upstream edit still refreshes; elsewhere
/// the quote may be the user's and the list must be the current one.
fn note_is_tool_generated(note: &str, gist: &GitHubGist, synced: bool) -> bool {
    let (body, files) = split_files_line(note, gist);
    let current_files = gist.filenames().collect::<Vec<_>>().join(", ");
    if !synced && files.is_some_and(|files| files != current_files) {
        return false;
    }
    (synced && is_lone_blockquote(body.trim())) || note_is_current(note, gist)
}

/// Whether `note`, less its `Files:` line, is empty or the current description quoted.
fn note_is_current(note: &str, gist: &GitHubGist) -> bool {
    let body = without_files_line(note, gist).trim();
    let description = gist
        .description
        .as_deref()
        .map(str::trim)
        .filter(|description| !description.is_empty());
    body.is_empty() || description.is_some_and(|description| body == blockquote(description))
}

/// Whether a synced gist's `title` is still one sync gave it: empty, its current title, a
/// filename, or the description its `note` quotes, from before an upstream edit.
fn title_is_tool_generated(title: &str, note: &str, gist: &GitHubGist) -> bool {
    let title = title.trim();
    let quoted = without_files_line(note, gist)
        .trim()
        .strip_prefix("<blockquote>")
        .and_then(|rest| rest.strip_suffix("</blockquote>"))
        .map(|description| collapse_whitespace(description, " "));
    title.is_empty()
        || title == gist.title()
        || gist.filenames().any(|filename| filename == title)
        || quoted.is_some_and(|description| description == title)
}

/// Refresh a synced gist's language and owner tags under each of `configs`, keeping its
/// other tags and ensuring each config's `gist_tags`, as the repo pass does for a star.
fn refresh_tags(
    existing: Tags,
    gist: &GitHubGist,
    configs: &[&GistConfig],
    tag_case: TagCase,
) -> Tags {
    let prefixes: Vec<&str> = configs
        .iter()
        .flat_map(|cfg| [cfg.lang_prefix.as_str(), cfg.author_prefix.as_str()])
        .collect();
    let additions = configs.iter().flat_map(|cfg| {
        let mut tags = Tags::default();
        tags.push_all(&cfg.tags);
        tags.push_all(&gist.derived_tags(cfg));
        tags.to_vec()
    });
    retag(existing, &prefixes, additions, tag_case)
}

#[cfg(test)]
mod tests;
