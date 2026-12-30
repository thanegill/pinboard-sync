//! Resolving a setting through its tiers, highest first: the CLI flag, the
//! destination's `override` for the source, its `override` for all, the source's account,
//! `[defaults.<source>]`, the destination's entry, `[defaults.<destination>]`, then the
//! built-in default. The hook has its own, shorter ladder ([`resolve_hook`]).

use crate::cli::{DateFlags, SyncFlags};
use crate::config::{self, Config, DestinationOverride, SyncLimit, WriteSettings};
use crate::sync::JobSettings;
use crate::timefmt::DateOpts;

/// The tier of the settings ladder a value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Flag,
    SourceOverride,
    Override,
    Account,
    SourceDefault,
    Destination,
    DestinationDefault,
    BuiltIn,
}

/// A setting's value and the [`Tier`] it was resolved from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolved<T> {
    pub value: T,
    pub from: Tier,
}

/// The tiers a source's account brings, the same whichever destination it writes to.
#[derive(Debug, Clone, Copy)]
pub struct SourceTiers {
    source: &'static str,
    overridden_by: fn(&DestinationOverride) -> WriteSettings,
    flags: WriteSettings,
    account: WriteSettings,
    defaults: WriteSettings,
}

impl SourceTiers {
    /// The tiers of `account`, or of the implicit CLI account for `None`.
    pub fn new<A: config::Account>(
        flags: WriteSettings,
        account: Option<&A>,
        config: &Config,
    ) -> Self {
        Self {
            source: A::SOURCE,
            overridden_by: A::overridden_by,
            flags,
            account: account.map(A::settings).unwrap_or_default(),
            defaults: A::defaults(config).settings(),
        }
    }

    /// The whole ladder for bookmarks written to one destination.
    pub fn on(&self, destination: &DestinationTiers) -> Ladder {
        Ladder {
            source: self.source,
            destination: destination.kind,
            tiers: [
                (Tier::Flag, self.flags),
                (
                    Tier::SourceOverride,
                    (self.overridden_by)(&destination.overrides),
                ),
                (Tier::Override, destination.overrides.settings()),
                (Tier::Account, self.account),
                (Tier::SourceDefault, self.defaults),
                (Tier::Destination, destination.entry),
                (Tier::DestinationDefault, destination.defaults),
            ],
        }
    }
}

/// The tiers a destination brings, the same whichever source writes to it.
#[derive(Debug, Clone, Copy)]
pub struct DestinationTiers {
    /// The config key of its entries, such as `pinboard`.
    pub kind: &'static str,
    pub overrides: DestinationOverride,
    pub entry: WriteSettings,
    pub defaults: WriteSettings,
}

/// Every tier for one source's account writing to one destination, highest first.
#[derive(Debug, Clone, Copy)]
pub struct Ladder {
    source: &'static str,
    destination: &'static str,
    tiers: [(Tier, WriteSettings); 7],
}

impl Ladder {
    /// The first tier's value that `pick` finds, else `built_in`.
    fn resolve<T>(&self, pick: impl Fn(&WriteSettings) -> Option<T>, built_in: T) -> Resolved<T> {
        self.tiers
            .iter()
            .find_map(|(from, settings)| {
                Some(Resolved {
                    value: pick(settings)?,
                    from: *from,
                })
            })
            .unwrap_or(Resolved {
                value: built_in,
                from: Tier::BuiltIn,
            })
    }

    pub fn limit(&self) -> SyncLimit {
        self.resolve(|s| s.limit, SyncLimit::default()).value
    }

    pub fn dates(&self) -> ResolvedDates {
        ResolvedDates {
            ladder: *self,
            use_post_date: self.resolve(|s| s.use_post_date, false),
            max_age_days: self.resolve(|s| s.post_date_max_age_days, config::DEFAULT_MAX_AGE_DAYS),
            stale_to_now: self.resolve(|s| s.cleanup_stale_to_now, false),
        }
    }

    /// What `sync` writes with.
    pub fn job_settings(&self) -> JobSettings {
        JobSettings {
            limit: self.limit(),
            read_later: self.resolve(|s| s.toread, false).value,
            public: self.resolve(|s| s.public, false).value,
            dates: self.dates().opts(),
        }
    }

    /// `tier` as a message names it, for the setting with CLI flag `flag`: where the value
    /// was set, never the value.
    fn describe(&self, tier: Tier, flag: &str) -> String {
        let (source, destination) = (self.source, self.destination);
        match tier {
            Tier::Flag => format!("`{flag}`"),
            Tier::SourceOverride => {
                format!("`override.{source}` of the `[[{destination}]]` entry")
            }
            Tier::Override => format!("`override` of the `[[{destination}]]` entry"),
            Tier::Account => "the account".to_owned(),
            Tier::SourceDefault => format!("`[defaults.{source}]`"),
            Tier::Destination => format!("the `[[{destination}]]` entry"),
            Tier::DestinationDefault => format!("`[defaults.{destination}]`"),
            Tier::BuiltIn => "the built-in default".to_owned(),
        }
    }
}

/// The `use_post_date` trio as [`Ladder::dates`] resolves it, each with its tier.
#[derive(Debug, Clone, Copy)]
pub struct ResolvedDates {
    ladder: Ladder,
    pub use_post_date: Resolved<bool>,
    pub max_age_days: Resolved<u64>,
    pub stale_to_now: Resolved<bool>,
}

impl ResolvedDates {
    pub const fn opts(&self) -> DateOpts {
        DateOpts {
            use_post_date: self.use_post_date.value,
            max_age_days: self.max_age_days.value,
            stale_to_now: self.stale_to_now.value,
        }
    }

    /// Refuse dates for which [`DateOpts::redates_every_run`] holds, naming `scope` and
    /// the tier of each half, never a value. Config validation covers the config tiers;
    /// a cleanup checks again, since a flag can supply either half.
    pub fn check_redating(&self, scope: &str) -> anyhow::Result<()> {
        if !self.opts().redates_every_run() {
            return Ok(());
        }
        anyhow::bail!(
            "{scope} resolves `post_date_max_age_days` to 0 (from {}) with \
             `cleanup_stale_to_now` on (from {}), so cleanup would re-date its stale \
             bookmarks on every run; raise the cap or turn `cleanup_stale_to_now` off",
            self.ladder
                .describe(self.max_age_days.from, "--post-date-max-age-days"),
            self.ladder
                .describe(self.stale_to_now.from, "--cleanup-stale-to-now"),
        )
    }
}

impl From<&SyncFlags> for WriteSettings {
    fn from(flags: &SyncFlags) -> Self {
        Self {
            toread: flags.toread,
            public: flags.public,
            limit: flags.limit,
            use_post_date: flags.use_post_date,
            post_date_max_age_days: flags.max_age_days,
            cleanup_stale_to_now: None,
        }
    }
}

impl From<&DateFlags> for WriteSettings {
    fn from(flags: &DateFlags) -> Self {
        Self {
            use_post_date: flags.use_post_date,
            post_date_max_age_days: flags.max_age_days,
            cleanup_stale_to_now: flags.stale_to_now,
            ..Self::default()
        }
    }
}

/// The auth-failure hook: `flag` (or its env var), else the account's, else the per-source
/// default, else `[hooks]`. An empty `flag` counts as not given, so `--on-auth-failure ''`
/// can't turn a configured hook off.
pub fn resolve_hook(
    flag: Option<String>,
    account_override: Option<&str>,
    source_override: Option<&str>,
    config: &Config,
) -> Option<String> {
    flag.filter(|command| !command.is_empty())
        .or_else(|| account_override.map(str::to_owned))
        .or_else(|| source_override.map(str::to_owned))
        .or_else(|| config.hooks.on_auth_failure.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{GitHubAccount, RedditAccount};
    use crate::destination::Destination;

    /// `use_post_date`, `max_age_days` and `stale_to_now` for a reddit account.
    fn dates(flags: &DateFlags, account: Option<&RedditAccount>, config: &Config) -> DateOpts {
        SourceTiers::new(flags.into(), account, config)
            .on(&Destination::all(config)[0].tiers())
            .dates()
            .opts()
    }

    /// Removing the winning tier's value each time must hand the setting to the next one.
    #[test]
    fn each_tier_wins_over_every_tier_below_it() {
        let set = |days| WriteSettings {
            post_date_max_age_days: Some(days),
            ..WriteSettings::default()
        };
        let mut source = SourceTiers {
            flags: set(1),
            account: set(4),
            defaults: set(5),
            ..SourceTiers::new::<RedditAccount>(WriteSettings::default(), None, &Config::default())
        };
        let mut destination = DestinationTiers {
            kind: "pinboard",
            overrides: DestinationOverride {
                post_date_max_age_days: Some(3),
                reddit: set(2),
                github: set(99),
                ..DestinationOverride::default()
            },
            entry: set(6),
            defaults: set(7),
        };
        let unset = WriteSettings::default();
        let mut won = Vec::new();
        let mut record = |source: &SourceTiers, destination: &DestinationTiers| {
            let resolved = source.on(destination).dates().max_age_days;
            won.push((resolved.value, resolved.from));
        };
        record(&source, &destination);
        source.flags = unset;
        record(&source, &destination);
        destination.overrides.reddit = unset;
        record(&source, &destination);
        destination.overrides.post_date_max_age_days = None;
        record(&source, &destination);
        source.account = unset;
        record(&source, &destination);
        source.defaults = unset;
        record(&source, &destination);
        destination.entry = unset;
        record(&source, &destination);
        destination.defaults = unset;
        record(&source, &destination);

        assert_eq!(
            won,
            [
                (1, Tier::Flag),
                (2, Tier::SourceOverride),
                (3, Tier::Override),
                (4, Tier::Account),
                (5, Tier::SourceDefault),
                (6, Tier::Destination),
                (7, Tier::DestinationDefault),
                (config::DEFAULT_MAX_AGE_DAYS, Tier::BuiltIn),
            ]
        );
    }

    #[test]
    fn an_override_holds_for_every_source_but_the_ones_it_names() {
        let config = Config::parse(
            "[defaults.reddit]\npublic = true\ntoread = true\n\
             [[github]]\ntoken = \"t\"\npublic = false\n\
             [[pinboard]]\noverride = { public = false, github = { public = true } }\n",
        )
        .unwrap();
        let destination = Destination::all(&config)[0].tiers();
        let flags = WriteSettings::default();
        let reddit = SourceTiers::new::<RedditAccount>(flags, None, &config)
            .on(&destination)
            .job_settings();
        let github = SourceTiers::new(flags, config.github.first(), &config)
            .on(&destination)
            .job_settings();
        assert!(!reddit.public, "`override` beats `[defaults.reddit]`");
        assert!(reddit.read_later, "a setting `override` leaves alone");
        assert!(github.public, "`override.github` beats both");

        let flag = WriteSettings {
            public: Some(false),
            ..flags
        };
        let flagged = SourceTiers::new::<GitHubAccount>(flag, config.github.first(), &config)
            .on(&destination)
            .job_settings();
        assert!(!flagged.public, "a flag beats every override");
    }

    #[test]
    fn date_settings_stale_to_now_flag_tops_the_tier() {
        // flag forces it on against a false default
        let on = DateFlags {
            stale_to_now: Some(true),
            ..Default::default()
        };
        assert!(dates(&on, None, &Config::default()).stale_to_now);

        // flag forces it off against a true default
        let mut config = Config::default();
        config.defaults.pinboard.cleanup_stale_to_now = Some(true);
        let off = DateFlags {
            stale_to_now: Some(false),
            ..Default::default()
        };
        assert!(!dates(&off, None, &config).stale_to_now);
    }

    #[test]
    fn date_settings_max_age_days_flag_tops_the_tier() {
        let mut config = Config::default();
        config.defaults.pinboard.post_date_max_age_days = Some(10);
        let flags = DateFlags {
            max_age_days: Some(99),
            ..Default::default()
        };
        assert_eq!(dates(&flags, None, &config).max_age_days, 99);
        assert_eq!(dates(&DateFlags::default(), None, &config).max_age_days, 10);
    }
}
