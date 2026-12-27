//! What an import warns of: the choices of a [`Mapping`] that a later `cleanup` would undo,
//! or by which it would take a user's bookmarks for its own.

use super::mapping::{is_same_tag, Date, Mapping, Sharing};
use crate::config::{
    Account, Config, GitHubAccount, HackerNewsAccount, NoteField, NoteTarget, RedditAccount,
    WriteSettings,
};
use crate::github::cleanup::GISTS;
use crate::github::GitHubConfig;
use crate::hackernews::HackerNewsConfig;
use crate::jobs::source_label;
use crate::reddit::model::RedditConfig;
use crate::settings::{DestinationTiers, SourceTiers};
use crate::timefmt::DateOpts;

impl Mapping {
    /// What `cleanup` will undo or take differently later on, for a move from a destination
    /// with the tiers `from` to one with `to`.
    pub fn warnings(
        &self,
        config: &Config,
        from: &DestinationTiers,
        to: &DestinationTiers,
    ) -> Vec<String> {
        let mut warnings: Vec<String> = self.note_warning().into_iter().collect();
        let (respelled, renamed): (Vec<_>, Vec<_>) = self
            .rename
            .iter()
            .partition(|(old, new)| is_same_tag(old, new));
        for (old, new) in &renamed {
            if self.public != Sharing::Never && old.starts_with('.') && !new.starts_with('.') {
                warnings.push(format!(
                    "`{old}` is private on Pinboard, and as `{new}` it shows on a shared bookmark"
                ));
            }
        }
        for source in SourceTags::all(config) {
            for (_, new) in &respelled {
                warnings.extend(source.warning_respelled(new));
            }
            for tag in self.drop.iter().chain(renamed.iter().map(|(old, _)| *old)) {
                warnings.extend(source.warning_without(tag));
            }
            for (setting, tag) in self.new_tags() {
                if !respelled.iter().any(|(_, new)| *new == tag) {
                    warnings.extend(source.warning_with(setting, tag));
                }
            }
            for (old, new) in &renamed {
                if source.is_subreddit(old, new) {
                    warnings.push(format!(
                        "`cleanup reddit` removes `{new}` again from what is saved from that \
                         subreddit"
                    ));
                }
            }
        }
        warnings.extend(self.date_warning(config, from, to));
        warnings
    }

    fn date_warning(
        &self,
        config: &Config,
        from: &DestinationTiers,
        to: &DestinationTiers,
    ) -> Option<String> {
        let on_linkding = DatedAccount::all(config, to);
        let on_pinboard = DatedAccount::all(config, from);
        let redated: Vec<String> = on_linkding
            .into_iter()
            .zip(on_pinboard)
            .filter(|(linkding, pinboard)| {
                linkding.dates.use_post_date
                    && (self.date == Date::Now || linkding.dates != pinboard.dates)
            })
            .map(|(linkding, _)| linkding.label)
            .collect();
        if redated.is_empty() {
            return None;
        }
        let redated = redated.join(", ");
        Some(match self.date {
            Date::Now => {
                format!("`cleanup` may date back what {redated} saved, as `use_post_date` is on")
            }
            Date::Keep => format!(
                "`cleanup` may change the dates of what {redated} saved, as its `use_post_date`, \
                 `post_date_max_age_days` or `cleanup_stale_to_now` differs from Pinboard's"
            ),
        })
    }

    fn note_warning(&self) -> Option<String> {
        let warning = match (self.note, self.note_field) {
            (NoteTarget::Both, NoteField::Notes) => {
                "the entry's own `note_field` is `notes`: `cleanup` keeps only that copy of a note \
                 up to date, and the one in `description` stays as imported"
            }
            (NoteTarget::Both, NoteField::Description) => {
                "the entry's own `note_field` is `description`: `cleanup` keeps only that copy of \
                 a note up to date, and the one in `notes` stays as imported"
            }
            (NoteTarget::Description, NoteField::Notes) => {
                "the entry's own `note_field` is `notes`: `cleanup` will move there from \
                 `description` the notes that say what `sync` would write today. The others stay, \
                 and `cleanup` may write the tool's own beside one, or, with `merge_duplicates` \
                 on, refuse to merge its bookmark into another"
            }
            (NoteTarget::Notes, NoteField::Description) => {
                "the entry's own `note_field` is `description`: `cleanup` will move there from \
                 `notes` the notes that say what `sync` would write today. The others stay, and \
                 with `merge_duplicates` on, `cleanup` may refuse to merge the bookmark of one \
                 into another"
            }
            (NoteTarget::Notes, NoteField::Notes)
            | (NoteTarget::Description, NoteField::Description) => return None,
        };
        Some(warning.to_owned())
    }
}

/// The tags one source account writes, and those its cleanup goes by.
#[derive(Default)]
struct SourceTags {
    source: &'static str,
    label: String,
    /// Those `cleanup github` knows its own bookmarks by, with what each marks.
    markers: Vec<(String, &'static str)>,
    tags: Vec<String>,
    prefixes: Vec<String>,
    /// Those of `prefixes` whose other tags its cleanup removes from what it saved.
    replaced_prefixes: Vec<String>,
    subreddit_prefix: String,
    /// The one `cleanup hackernews --link-discussions` looks for.
    link_tag: String,
}

fn starts_with_prefix(tag: &str, prefix: &str) -> bool {
    !prefix.is_empty() && tag.to_lowercase().starts_with(&prefix.to_lowercase())
}

impl SourceTags {
    fn all(config: &Config) -> Vec<Self> {
        let reddit = config.reddit.iter().map(|account| {
            let tags = RedditConfig::from(account);
            Self {
                source: RedditAccount::SOURCE,
                label: source_label(Some(account)),
                tags: [tags.tags, vec![tags.comment, tags.nsfw]].concat(),
                subreddit_prefix: tags.subreddit_prefix.clone(),
                prefixes: vec![
                    tags.subreddit_prefix,
                    tags.author_prefix,
                    tags.flair_prefix,
                    tags.media_prefix,
                ],
                ..Self::default()
            }
        });
        let github = config.github.iter().map(|account| {
            let tags = GitHubConfig::resolve(Some(account), &config.defaults.github);
            let mut written = tags.tags.clone();
            let mut prefixes = vec![tags.lang_prefix.clone(), tags.author_prefix.clone()];
            let mut markers = crate::github::cleanup::markers(&tags);
            if tags.gists.enabled {
                written.extend(tags.gists.tags);
                prefixes.extend([tags.gists.lang_prefix, tags.gists.author_prefix]);
            } else {
                markers.retain(|(_, marked)| *marked != GISTS);
            }
            Self {
                source: GitHubAccount::SOURCE,
                label: source_label(Some(account)),
                markers,
                tags: written,
                replaced_prefixes: prefixes.clone(),
                prefixes,
                ..Self::default()
            }
        });
        let hackernews = config.hackernews.iter().map(|account| {
            let tags = HackerNewsConfig::from(account);
            Self {
                source: HackerNewsAccount::SOURCE,
                label: source_label(Some(account)),
                tags: [tags.tags, vec![tags.comment]].concat(),
                prefixes: vec![tags.author_prefix, tags.special_prefix],
                link_tag: tags.link_tag,
                ..Self::default()
            }
        });
        reddit.chain(github).chain(hackernews).collect()
    }

    /// What this source's cleanup knows by `tag`.
    fn marked_by(&self, tag: &str) -> Option<&'static str> {
        let mut markers = self.markers.iter();
        let marker = markers.find(|(marker, _)| is_same_tag(marker, tag));
        marker.map(|(_, marked)| *marked)
    }

    fn writes(&self, tag: &str) -> bool {
        self.tags.iter().any(|own| is_same_tag(own, tag))
            || self.prefixes.iter().any(|own| starts_with_prefix(tag, own))
    }

    fn is_link_tag(&self, tag: &str) -> bool {
        !self.link_tag.is_empty() && is_same_tag(&self.link_tag, tag)
    }

    /// Whether `old` is this source's tag for the subreddit `new`: its cleanup takes a tag
    /// named like the subreddit for an old spelling of that one.
    fn is_subreddit(&self, old: &str, new: &str) -> bool {
        !self.subreddit_prefix.is_empty()
            && is_same_tag(old, &format!("{}{new}", self.subreddit_prefix))
    }

    /// What comes of an import that spells one of this source's tags as `tag`. linkding takes
    /// the two for one, and so for the rest `cleanup` leaves the new spelling.
    fn warning_respelled(&self, tag: &str) -> Option<String> {
        let mut markers = self.markers.iter();
        let (marker, marked) = markers.find(|(marker, _)| is_same_tag(marker, tag))?;
        (marker != tag).then(|| {
            format!(
                "spelled `{tag}`, not `{marker}`, `cleanup github` may no longer know the {marked} \
                 {} saved, and leaves their titles, tags and dates as they are",
                self.label
            )
        })
    }

    /// What comes of an import that leaves `tag` out.
    fn warning_without(&self, tag: &str) -> Option<String> {
        let Self { source, label, .. } = self;
        if let Some(marked) = self.marked_by(tag) {
            return Some(format!(
                "without `{tag}`, `cleanup github` no longer knows the {marked} {label} saved, and \
                 leaves their titles, tags and dates as they are"
            ));
        }
        if self.is_link_tag(tag) {
            return Some(format!(
                "without `{tag}`, `cleanup hackernews --link-discussions` doesn't find the \
                 bookmarks to link"
            ));
        }
        let puts_back = self.writes(tag);
        puts_back.then(|| format!("`cleanup {source}` may put `{tag}` back, as {label} writes it"))
    }

    /// What comes of an import that gives bookmarks `tag`, by `setting`.
    fn warning_with(&self, setting: &str, tag: &str) -> Option<String> {
        let Self { source, label, .. } = self;
        if let Some(marked) = self.marked_by(tag) {
            return Some(format!(
                "`{setting}` gives bookmarks `{tag}`, by which `cleanup github` knows the {marked} \
                 {label} saved: it may rewrite the title, tags and date of your own"
            ));
        }
        if self.is_link_tag(tag) {
            return Some(format!(
                "`{setting}` gives bookmarks `{tag}`, by which `cleanup hackernews \
                 --link-discussions` knows those to look up and link"
            ));
        }
        let mut replaced = self.replaced_prefixes.iter();
        let bare_subreddit_prefix = self.subreddit_prefix.trim_end_matches(':');
        let is_removed = replaced.any(|own| starts_with_prefix(tag, own))
            || !bare_subreddit_prefix.is_empty()
                && is_same_tag(tag.trim_end_matches(':'), bare_subreddit_prefix);
        is_removed.then(|| {
            format!(
                "`cleanup {source}` may remove `{tag}`, which `{setting}` gives bookmarks, from \
                 what {label} saved, as it does any such tag it doesn't write itself"
            )
        })
    }
}

/// A source account, and how `cleanup` dates what it saved.
struct DatedAccount {
    label: String,
    dates: DateOpts,
}

impl DatedAccount {
    /// Every one configured, for a destination with `tiers`.
    fn all(config: &Config, tiers: &DestinationTiers) -> Vec<Self> {
        fn of<A: Account>(
            accounts: &[A],
            config: &Config,
            tiers: &DestinationTiers,
        ) -> Vec<DatedAccount> {
            let dated = |account| DatedAccount {
                label: source_label(Some(account)),
                dates: SourceTiers::new(WriteSettings::default(), Some(account), config)
                    .on(tiers)
                    .dates()
                    .opts(),
            };
            accounts.iter().map(dated).collect()
        }
        let mut all = of(&config.reddit, config, tiers);
        all.extend(of(&config.github, config, tiers));
        all.extend(of(&config.hackernews, config, tiers));
        all
    }
}

#[cfg(test)]
mod tests;
