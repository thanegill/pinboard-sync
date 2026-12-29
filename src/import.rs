//! `import`: a Pinboard account's bookmarks copied into a linkding, for moving from one to
//! the other. It only adds, through [`sync::write_in_turn`], and keeps no record of its own:
//! each run reads both sides, so running it again goes on where the last one stopped, and
//! reports what the two hold differently. What goes where is the [`mapping`]'s to say.

pub mod mapping;
mod warnings;

use std::collections::{HashMap, HashSet};

use anyhow::{bail, Context, Result};
use log::{debug, error, info, warn};
use url::Url;

use crate::bookmark::{Bookmark, WriteMode};
use crate::cli::ImportCmd;
use crate::config::Config;
use crate::destination::{Destination, DestinationClient, OpenDestination, TokenFlag};
use crate::jobs::AllRun;
use crate::linkding::{over_limit, url_identity, HeldByUrl, LinkdingBookmark, LinkdingClient};
use crate::log_context::{naming_destination, naming_destination_sync, on_destination};
use crate::pinboard::PinboardClient;
use crate::preview::INDENT;
use crate::source::BookmarkDraft;
use crate::stdout::outln;
use crate::sync::{self, LaterRuns};
use mapping::{Mapping, Sharedness};

pub async fn run_import(cmd: ImportCmd, config: &Config) -> Result<()> {
    let from = Destination::select(config, Some(&cmd.from), None)?;
    let to = Destination::select(config, Some(&cmd.to), None)?;
    let ([from @ Destination::Pinboard { .. }], [to @ Destination::Linkding { entry, defaults }]) =
        (from.as_slice(), to.as_slice())
    else {
        bail!(
            "`import` copies Pinboard into linkding only: `--from` takes the name of a \
             `[[pinboard]]` entry, and `--to` that of a `[[linkding]]` one"
        );
    };
    let mapping = entry
        .import_mapping(&cmd.mapping.settings()?, defaults)
        .context("how to map the fields")?;
    let quote_style = entry.quote_style.or(defaults.quote_style);
    let (from_label, to_label) = (from.label(), to.label());
    naming_destination_sync(&to_label, || {
        info!("importing from {from_label}, each field so:");
        for line in mapping.lines(quote_style.unwrap_or_default()) {
            info!("  {line}");
        }
        for warning in mapping.warnings(config, &from.tiers(), &to.tiers()) {
            warn!("{warning}");
        }
    });
    let (export, to) = futures::future::try_join(
        on_destination(&from_label, async {
            let DestinationClient::Pinboard(client) = from.client(TokenFlag::NotTaken)? else {
                bail!("not a Pinboard account");
            };
            Export::read(&from_label, &client).await
        }),
        on_destination(&to_label, to.open(TokenFlag::NotTaken)),
    )
    .await?;
    import(export, to, &mapping, WriteMode::from(cmd.dry_run)).await
}

/// What a Pinboard account holds.
pub struct Export {
    pub label: String,
    pub bookmarks: Vec<Bookmark>,
    /// How many more it has, whose URLs can't be read.
    pub unreadable: usize,
}

impl Export {
    /// An empty answer is an error: it is no import, though one of nothing would succeed.
    async fn read(label: &str, client: &PinboardClient) -> Result<Self> {
        let listed = client.all_and_unreadable().await;
        let (bookmarks, unreadable) = listed.context("listing its bookmarks")?;
        if bookmarks.is_empty() && unreadable == 0 {
            bail!(
                "Pinboard answered that the account has no bookmarks, so there is nothing to import"
            );
        }
        info!("{} bookmark(s)", bookmarks.len() + unreadable);
        Ok(Self {
            label: label.to_owned(),
            bookmarks,
            unreadable,
        })
    }
}

/// Write to `to` what it lacks of the bookmarks in `from`.
pub async fn import(
    from: Export,
    to: OpenDestination,
    mapping: &Mapping,
    mode: WriteMode,
) -> Result<()> {
    let to_label = to.label;
    let DestinationClient::Linkding(client) = to.client else {
        bail!("{to_label} is no linkding");
    };
    let store = DestinationClient::Linkding(client.for_import(mapping.note));
    let work = async {
        let DestinationClient::Linkding(client) = &store else {
            bail!("{to_label} is no linkding");
        };
        let read = from.bookmarks.len() + from.unreadable;
        let plan = Plan::new(client, mapping, from.bookmarks, &client.held_by_url());
        plan.log();
        plan.log_new(mapping, mode);
        let mut done = Done {
            already_there: plan.already_there,
            differing: plan.differing.len(),
            failed: from.unreadable + plan.refused.len(),
            ..Done::default()
        };
        if mode.is_dry_run() {
            outln!("{to_label}:");
            plan.preview(client);
            let to_write = plan.new.iter().map(|draft| draft.bookmark.url.clone());
            done.written = to_write.collect();
        } else {
            let report = sync::write_in_turn(&store, &plan.new, mode, LaterRuns::ReachAll).await;
            done.failed += report.tally.failed;
            done.left = report.tally.left;
            done.written = report.written.into_iter().collect();
            // Saved there during the run, by another program or by a write that failed
            // halfway, as linkding saves a bookmark before its tags.
            done.already_there += report.already_there.len();
            let (differing, uncompared) = plan.compare_late(client, &report.already_there).await;
            log_differing(&differing);
            done.differing += differing.len();
            done.uncompared = uncompared;
        }
        info!("{}", plan.summary(&done, read, &from.label, mapping, mode));
        if done.failed + done.left + done.uncompared > 0 {
            info!("once that is put right, run the same import again for the rest");
        }
        Ok((done.failed, done.left))
    };
    let (failed, left) = naming_destination(&to_label, work).await?;
    let mut run = AllRun::default();
    if !mode.is_dry_run() {
        run.record_unwritten(&to_label, failed, left);
    }
    run.finish()
}

/// What came of an import, by the number of bookmarks.
#[derive(Default)]
struct Done {
    /// Those written, or in a dry run to write.
    written: HashSet<Url>,
    already_there: usize,
    /// Those of `already_there` not kept as they would be written.
    differing: usize,
    /// Those of `already_there` of which that isn't known.
    uncompared: usize,
    failed: usize,
    left: usize,
}

/// A bookmark linkding has other than it would be written, and in which fields.
type Difference = (Url, Vec<&'static str>);

/// What an import does with each bookmark it read.
#[derive(Debug, Default)]
struct Plan {
    /// Oldest first, as [`sync::prepare_new_drafts`] has them: `sync` reads its sources from
    /// the newest on, and would stop at one an interrupted import had written.
    new: Vec<BookmarkDraft>,
    already_there: usize,
    /// Those of `already_there` not kept as they would be written.
    differing: Vec<Difference>,
    /// Those linkding can't keep beside another of the import, which comes second.
    doubles: Vec<(Url, Url)>,
    refused: Vec<(Url, String)>,
    /// Those of `new` not shared for a tag Pinboard shows only to its owner.
    held_back: HashSet<Url>,
    /// Those of `new` shared though private on Pinboard.
    exposed: HashSet<Url>,
    /// Those of `new` that are to keep a date Pinboard doesn't give.
    undated: Vec<Url>,
}

impl Plan {
    fn new(
        to: &LinkdingClient,
        mapping: &Mapping,
        mut bookmarks: Vec<Bookmark>,
        held: &HeldByUrl,
    ) -> Self {
        let mut taken: HashMap<String, Url> = HashMap::new();
        let mut plan = Self::default();
        bookmarks.sort_by_key(|bookmark| bookmark.timestamp);
        for bookmark in bookmarks {
            let key = url_identity(bookmark.url.as_str());
            let is_undated = mapping.keeps_dates() && bookmark.timestamp.is_none();
            let (bookmark, sharedness) = mapping.apply(bookmark);
            // First, or a second run would take it for there by a twin written in the first.
            if let Some(mut why) = over_limit(&bookmark) {
                if held.get(&bookmark.url).is_some() {
                    why += "; linkding already has it, and it is left as it is";
                }
                plan.refused.push((bookmark.url, why));
            } else if let Some(first) = taken.get(&key) {
                plan.doubles.push((bookmark.url, first.clone()));
            } else if let Some(there) = held.get(&bookmark.url) {
                taken.insert(key, bookmark.url.clone());
                plan.already_there += 1;
                plan.differing.extend(difference(to, bookmark, there));
            } else {
                taken.insert(key.clone(), bookmark.url.clone());
                match sharedness {
                    Some(Sharedness::HeldBack) => {
                        plan.held_back.insert(bookmark.url.clone());
                    }
                    Some(Sharedness::Exposed) => {
                        plan.exposed.insert(bookmark.url.clone());
                    }
                    None => {}
                }
                if is_undated {
                    plan.undated.push(bookmark.url.clone());
                }
                plan.new.push(BookmarkDraft {
                    bookmark,
                    dedup_key: key.into(),
                });
            }
        }
        plan
    }

    fn log(&self) {
        log_differing(&self.differing);
        for (url, first) in &self.doubles {
            warn!("{url} is left out: to linkding it is the same URL as {first}");
        }
        let new = self.new.iter().map(|draft| &draft.bookmark.url);
        for url in new.filter(|url| self.held_back.contains(*url)) {
            warn!(
                "{url} is imported as not shared: linkding would show its private tags, those \
                 starting with `.`"
            );
        }
        for url in &self.undated {
            warn!("{url} has no date on Pinboard, so it gets the time of the import");
        }
        for (url, why) in &self.refused {
            error!("{url} can't be imported: {why}");
        }
    }

    fn log_new(&self, mapping: &Mapping, mode: WriteMode) {
        let count = |is_so: fn(&Bookmark) -> bool| {
            let drafts = self.new.iter();
            drafts.filter(|draft| is_so(&draft.bookmark)).count()
        };
        let exposing = if mapping.exposes_private() {
            format!(" ({} of them private on Pinboard)", self.exposed.len())
        } else {
            String::new()
        };
        info!(
            "{} bookmark(s) to write, {} public{exposing} and {} unread{}",
            self.new.len(),
            count(|b| b.public),
            count(|b| b.read_later),
            if mode.is_dry_run() { " (dry run)" } else { "" }
        );
    }

    /// Print each new bookmark, with what a sync, which writes them all alike, leaves out, and
    /// warn of its cut tags, which can be renamed only before the import.
    fn preview(&self, to: &LinkdingClient) {
        for BookmarkDraft { bookmark, .. } in &self.new {
            to.warn_cut_tags(bookmark);
            sync::preview_draft(&to.fit_new(bookmark.clone()));
            let shared = if self.exposed.contains(&bookmark.url) {
                "yes, though private on Pinboard"
            } else if self.held_back.contains(&bookmark.url) {
                "no, for a private tag"
            } else {
                yes_or_no(bookmark.public)
            };
            outln!("{INDENT}shared: {shared}");
            outln!("{INDENT}unread: {}", yes_or_no(bookmark.read_later));
        }
    }

    /// How linkding now has those of `new` at `urls`, which it turned out to hold, and how
    /// many of them couldn't be compared.
    async fn compare_late(&self, to: &LinkdingClient, urls: &[Url]) -> (Vec<Difference>, usize) {
        if urls.is_empty() {
            return (Vec::new(), 0);
        }
        if let Err(e) = to.all().await {
            warn!(
                "{} bookmark(s) saved there during the run can't be compared: {e:#}",
                urls.len()
            );
            return (Vec::new(), urls.len());
        }
        let held = to.held_by_url();
        let mut differing = Vec::new();
        let mut uncompared = 0;
        let late = self.new.iter().map(|draft| &draft.bookmark);
        for bookmark in late.filter(|bookmark| urls.contains(&bookmark.url)) {
            if let Some(there) = held.get(&bookmark.url) {
                differing.extend(difference(to, bookmark.clone(), there));
            } else {
                warn!(
                    "{} was saved there during the run, and is gone",
                    bookmark.url
                );
                uncompared += 1;
            }
        }
        (differing, uncompared)
    }

    /// The last line, whose numbers add up to `read`.
    fn summary(
        &self,
        done: &Done,
        read: usize,
        from: &str,
        mapping: &Mapping,
        mode: WriteMode,
    ) -> String {
        let written = done.written.len();
        let verb = if mode.is_dry_run() {
            "to write"
        } else {
            "written"
        };
        let uncompared = match done.uncompared {
            0 => String::new(),
            count => format!(", {count} not compared"),
        };
        let of_written = |urls: &HashSet<Url>| {
            let urls = urls.iter();
            urls.filter(|url| done.written.contains(*url)).count()
        };
        let exposing = if mapping.exposes_private() {
            let exposed = of_written(&self.exposed);
            format!(", {exposed} shared though private on Pinboard")
        } else {
            String::new()
        };
        format!(
            "read {read} from {from}: {written} {verb}, {} already there ({} of them \
             different{uncompared}), {} left out as the same URL, {} failed, {} not tried; of \
             the {written} {verb}, {} not shared for a private tag{exposing}",
            done.already_there,
            done.differing,
            self.doubles.len(),
            done.failed,
            done.left,
            of_written(&self.held_back)
        )
    }
}

const fn yes_or_no(is_so: bool) -> &'static str {
    if is_so {
        "yes"
    } else {
        "no"
    }
}

/// Name each of `differing`, but only count those that differ in the date alone: `sync` dates
/// a bookmark when it writes it, so after one to both, that can be every one.
fn log_differing(differing: &[Difference]) {
    if differing.is_empty() {
        return;
    }
    let (by_date, otherwise): (Vec<_>, Vec<_>) = differing
        .iter()
        .partition(|(_, fields)| *fields == ["date"]);
    for (url, fields) in otherwise {
        info!(
            "{url} is already there and left as it is, but differs in: {}",
            fields.join(", ")
        );
    }
    if let Some((url, _)) = by_date.first() {
        info!(
            "{} already there differ in the date alone, of what is compared, and are left as \
             they are, such as {url}",
            by_date.len()
        );
        for (url, _) in &by_date {
            debug!("{url} differs in the date alone");
        }
    }
    info!(
        "an import never changes what is already there: a mapping changed since an earlier one \
         shows as such a difference, and is only for new bookmarks"
    );
}

/// The fields in which `there` isn't as `bookmark`, already mapped, would be written, if any.
/// A tag only `there` has is no difference, since linkding may have added it itself.
fn difference(
    to: &LinkdingClient,
    bookmark: Bookmark,
    there: &LinkdingBookmark,
) -> Option<Difference> {
    let wanted = to.fit_new(bookmark);
    let lacks_a_tag = wanted.tags.iter().any(|tag| {
        let tag = tag.to_lowercase();
        !there
            .tag_names
            .iter()
            .any(|held| held.to_lowercase() == tag)
    });
    let (notes, description) = to.note_fields(&wanted.note);
    // linkding trims its texts.
    let is_text = |wanted: &str, there: &str| wanted.trim() == there.trim();
    let has_note = notes.is_none_or(|note| is_text(note, &there.notes))
        && description.is_none_or(|note| is_text(note, &there.description));
    let date = crate::timefmt::parse_rfc3339(&there.date_added);
    let fields: Vec<_> = [
        ("title", !is_text(&wanted.title, &there.title)),
        ("note", !has_note),
        ("tags", lacks_a_tag),
        (
            "date",
            wanted.timestamp.is_some() && wanted.timestamp != date,
        ),
        ("public", wanted.public != there.shared),
        ("unread", wanted.read_later != there.unread),
    ]
    .into_iter()
    .filter_map(|(field, differs)| differs.then_some(field))
    .collect();
    (!fields.is_empty()).then_some((wanted.url, fields))
}

#[cfg(test)]
mod tests;

/// Tests that need a socket; the flake skips `net_tests` in the Nix build sandbox.
#[cfg(test)]
mod net_tests;
