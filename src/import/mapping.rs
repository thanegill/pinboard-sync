//! Which linkding field each Pinboard field goes to, and how: the `import` table of a
//! `[[linkding]]` entry, `[defaults.linkding]` behind it and the flags before it, each key
//! by itself. With none set, every field goes to its counterpart as it is.

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use clap::ValueEnum;
use serde::Deserialize;

use crate::bookmark::Bookmark;
use crate::config::{NoteField, NoteTarget, QuoteStyle, check_taggable};
use crate::linkding::MAX_TAG_CHARS;
use crate::tags::{TagCase, Tags};

/// The `import` table, or the flags.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportSettings {
    pub note_field: Option<NoteTarget>,
    pub public: Option<Sharing>,
    pub toread: Option<Unread>,
    /// Added to each bookmark Pinboard has as to read; "" for none.
    pub toread_tag: Option<String>,
    pub drop_tags: Option<Vec<String>>,
    /// The new name by the old one.
    pub rename_tags: Option<BTreeMap<String, String>>,
    pub add_tags: Option<Vec<String>>,
    pub date: Option<Date>,
}

/// Which bookmarks are shared.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Sharing {
    /// Those public on Pinboard
    #[default]
    Keep,
    /// None
    Never,
    /// Every one, also those private on Pinboard
    Always,
}

/// Which bookmarks are unread.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Unread {
    /// Those to read on Pinboard
    #[default]
    Keep,
    /// None
    Never,
}

/// What a bookmark is dated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Date {
    /// Its date on Pinboard
    #[default]
    Keep,
    /// The time of the import
    Now,
}

/// How a bookmark comes to be shared or not other than as the mapping or Pinboard had it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sharedness {
    /// The mapping shares it, but for a private tag.
    HeldBack,
    /// Shared, though private on Pinboard.
    Exposed,
}

/// The settings an import goes by, every one of them decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping {
    pub note: NoteTarget,
    /// The entry's, which `sync` and `cleanup` go by.
    pub(super) note_field: NoteField,
    pub(super) public: Sharing,
    pub(super) toread: Unread,
    pub(super) toread_tag: Option<String>,
    pub(super) drop: Vec<String>,
    pub(super) rename: BTreeMap<String, String>,
    pub(super) add: Vec<String>,
    pub(super) date: Date,
}

pub(super) fn is_same_tag(one: &str, other: &str) -> bool {
    TagCase::Ignored.is_same(one, other)
}

/// Error if `tag`, set by `setting`, is one linkding or Pinboard can't have.
pub fn check_new_tag(setting: &str, tag: &str) -> Result<()> {
    check_taggable(setting, tag)?;
    if tag.chars().count() > MAX_TAG_CHARS {
        bail!("{setting} must not be over linkding's {MAX_TAG_CHARS} characters");
    }
    Ok(())
}

impl Mapping {
    /// Each key from the first of `tiers` that sets it, a list or table whole. Errors on what
    /// contradicts itself or can't be stored.
    pub fn new(tiers: &[&ImportSettings], note_field: NoteField) -> Result<Self> {
        fn first<T: Clone>(
            tiers: &[&ImportSettings],
            pick: fn(&ImportSettings) -> Option<&T>,
        ) -> Option<T> {
            tiers.iter().find_map(|tier| pick(tier)).cloned()
        }
        let tags = |setting: &str,
                    check: fn(&str, &str) -> Result<()>,
                    pick: fn(&ImportSettings) -> Option<&Vec<String>>|
         -> Result<Vec<String>> {
            let mut tags = first(tiers, pick).unwrap_or_default();
            for (index, tag) in tags.iter().enumerate() {
                check(&format!("`{setting}[{index}]`"), tag)?;
            }
            tags.retain(|tag| !tag.is_empty());
            Ok(tags)
        };
        let mapping = Self {
            note: first(tiers, |t| t.note_field.as_ref()).unwrap_or_else(|| note_field.into()),
            note_field,
            public: first(tiers, |t| t.public.as_ref()).unwrap_or_default(),
            toread: first(tiers, |t| t.toread.as_ref()).unwrap_or_default(),
            toread_tag: first(tiers, |t| t.toread_tag.as_ref()).filter(|tag| !tag.is_empty()),
            drop: tags("drop_tags", check_taggable, |t| t.drop_tags.as_ref())?,
            rename: first(tiers, |t| t.rename_tags.as_ref()).unwrap_or_default(),
            add: tags("add_tags", check_new_tag, |t| t.add_tags.as_ref())?,
            date: first(tiers, |t| t.date.as_ref()).unwrap_or_default(),
        };
        mapping.check()?;
        Ok(mapping)
    }

    /// A tag is quoted only once every one is known to be one.
    fn check(&self) -> Result<()> {
        for (old, new) in &self.rename {
            check_taggable("an old name in `rename_tags`", old)?;
            check_new_tag("a new name in `rename_tags`", new)?;
        }
        if let Some(tag) = &self.toread_tag {
            check_new_tag("`toread_tag`", tag)?;
        }
        let mut renamed: Vec<&str> = Vec::new();
        for (old, new) in &self.rename {
            if old.is_empty() || new.is_empty() {
                bail!("`rename_tags` must not have an empty name; `drop_tags` removes a tag");
            }
            if self.drops(old) {
                bail!("`{old}` is in both `drop_tags` and `rename_tags`");
            }
            if renamed.iter().any(|other| is_same_tag(other, old)) {
                bail!("`rename_tags` has one tag twice, as case makes no difference");
            }
            renamed.push(old);
        }
        for (setting, tag) in self.new_tags() {
            if self.drops(tag) {
                bail!("`{setting}` gives bookmarks the tag `{tag}`, which `drop_tags` removes");
            }
        }
        Ok(())
    }

    fn drops(&self, tag: &str) -> bool {
        self.drop.iter().any(|dropped| is_same_tag(dropped, tag))
    }

    /// The tags it gives bookmarks, with the setting each is from.
    pub(super) fn new_tags(&self) -> impl Iterator<Item = (&'static str, &String)> {
        let renamed = self.rename.values().map(|tag| ("rename_tags", tag));
        let toread = self.toread_tag.iter().map(|tag| ("toread_tag", tag));
        let added = self.add.iter().map(|tag| ("add_tags", tag));
        renamed.chain(toread).chain(added)
    }

    /// Whether bookmarks private on Pinboard are shared.
    pub fn exposes_private(&self) -> bool {
        self.public == Sharing::Always
    }

    pub fn keeps_dates(&self) -> bool {
        self.date == Date::Keep
    }

    /// `bookmark` as linkding is to have it, and what is unexpected about its being shared or
    /// not. Pinboard shows a tag that starts with `.` to its owner alone, and linkding shows
    /// every tag of a shared bookmark, so one with such a tag isn't shared.
    pub fn apply(&self, mut bookmark: Bookmark) -> (Bookmark, Option<Sharedness>) {
        let renamed = |tag: &str| {
            let mut names = self.rename.iter();
            let new = names.find(|(old, _)| is_same_tag(old, tag));
            new.map_or(tag, |(_, new)| new).to_owned()
        };
        // linkding makes a tag with a comma several.
        let tags = bookmark.tags.iter().flat_map(|tag| tag.split(','));
        let tags = tags.filter(|tag| !tag.is_empty() && !self.drops(tag));
        let mut tags: Tags = tags.map(renamed).collect();
        if bookmark.read_later {
            tags.push_all(&self.toread_tag);
        }
        tags.push_all(&self.add);

        bookmark.read_later &= self.toread == Unread::Keep;
        if self.date == Date::Now {
            bookmark.timestamp = None;
        }
        let shares = match self.public {
            Sharing::Keep => bookmark.public,
            Sharing::Never => false,
            Sharing::Always => true,
        };
        let has_private_tag = tags.iter().any(|tag| tag.starts_with('.'));
        let sharedness = match (shares, has_private_tag, bookmark.public) {
            (true, true, _) => Some(Sharedness::HeldBack),
            (true, false, false) => Some(Sharedness::Exposed),
            (true, false, true) | (false, ..) => None,
        };
        bookmark.public = shares && !has_private_tag;
        bookmark.tags = tags;
        (bookmark, sharedness)
    }

    /// What it does with each field, by the names in the two APIs.
    pub fn lines(&self, quote_style: QuoteStyle) -> Vec<String> {
        let note = match self.note {
            NoteTarget::Notes => "notes",
            NoteTarget::Description => "description",
            NoteTarget::Both => "notes and description",
        };
        let quotes = match quote_style {
            QuoteStyle::Markdown => "quotes as Markdown",
            QuoteStyle::Html => "quotes as HTML",
        };
        let tagged = self.toread_tag.as_ref();
        let tagged = tagged.map_or_else(String::new, |tag| format!(", and tagged `{tag}`"));
        vec![
            "href -> url: as it is, but spelled as a browser would".to_owned(),
            "description -> title: as it is".to_owned(),
            format!("extended -> {note}: {quotes}"),
            format!("tags -> tag_names: {}", self.tag_changes()),
            match self.date {
                Date::Keep => "time -> date_added: as it is".to_owned(),
                Date::Now => "time -> date_added: the time of the import instead".to_owned(),
            },
            match self.public {
                Sharing::Keep => {
                    "shared -> shared: as it is, but not with a tag starting with `.`".to_owned()
                }
                Sharing::Never => "shared -> shared: never".to_owned(),
                Sharing::Always => "shared -> shared: always, so bookmarks private on Pinboard \
                                    are shared too, but not with a tag starting with `.`"
                    .to_owned(),
            },
            match self.toread {
                Unread::Keep => format!("toread -> unread: as it is{tagged}"),
                Unread::Never => format!("toread -> unread: never{tagged}"),
            },
        ]
    }

    fn tag_changes(&self) -> String {
        let dropped = self.drop.iter().map(|tag| format!("without `{tag}`"));
        let renames = self.rename.iter();
        let renamed = renames.map(|(old, new)| format!("`{old}` as `{new}`"));
        let added = self.add.iter().map(|tag| format!("with `{tag}` added"));
        let changes: Vec<String> = dropped.chain(renamed).chain(added).collect();
        if changes.is_empty() {
            "as they are".to_owned()
        } else {
            changes.join(", ")
        }
    }
}

#[cfg(test)]
mod tests;
