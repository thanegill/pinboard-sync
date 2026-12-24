//! `doctor`: check every destination, the backup directory and every configured account's
//! credentials, printing a ✓/✗ line per check.

use std::path::Path;

use anyhow::{bail, Result};

use crate::backup;
use crate::config::{Config, GitHubAccount, HackerNewsAccount, RedditAccount};
use crate::destination::{Destination, TokenFlag};
use crate::jobs::{build_job, SourceAccount, SyncOverrides};
use crate::linkding::{Counts, LinkdingClient};
use crate::log_context::naming_destination;
use crate::source::{Source, SourceError};
use crate::stdout::outln;

/// Check every destination's and every account's credentials by fetching each, a ✓/✗ line
/// per check, failing if any did.
pub async fn run_doctor(config: &Config) -> Result<()> {
    let mut failed = 0usize;

    if config.means_pinboard() {
        failed += check_pinboard(config).await;
    }
    for entry in &config.linkding {
        let label = entry.label();
        let count = async {
            let client = LinkdingClient::new(entry, &config.defaults.linkding)?;
            client.counts().await
        };
        match naming_destination(&label, count).await {
            Ok(Counts { active, archived }) => {
                outln!("✓ {label} — {active} bookmark(s), {archived} archived");
            }
            Err(e) => {
                outln!("✗ {label} — {e:#}");
                failed += 1;
            }
        }
    }

    // Only when configured: a machine that never runs `backup` mustn't fail over it. Here,
    // a bad StateDirectory shows now rather than at the next timer firing.
    if let Some(dir) = &config.backup.directory {
        match backup::probe_writable(Path::new(dir)) {
            Ok(backup::DirProbe::Writable) => outln!("✓ backup — {dir} is writable"),
            // `backup` creates it on its first run; only a bad parent is a problem.
            Ok(backup::DirProbe::WillBeCreated) => {
                outln!("✓ backup — {dir} will be created on the first run");
            }
            Err(e) => {
                outln!("✗ backup — {dir}: {e:#}");
                failed += 1;
            }
        }
    }

    let overrides = SyncOverrides::default();
    failed += check_accounts::<RedditAccount>(&overrides, config).await;
    failed += check_accounts::<GitHubAccount>(&overrides, config).await;
    failed += check_accounts::<HackerNewsAccount>(&overrides, config).await;

    if failed > 0 {
        bail!("{failed} check(s) failed");
    }
    outln!("All checks passed.");
    Ok(())
}

/// Read every Pinboard account, returning how many checks failed.
async fn check_pinboard(config: &Config) -> usize {
    let destinations = match Destination::select_pinboard(config, None, None) {
        Ok(destinations) => destinations,
        Err(e) => {
            outln!("✗ pinboard — {e:#}");
            return 1;
        }
    };
    let mut failed = 0;
    for destination in destinations {
        let label = destination.label();
        match naming_destination(&label, destination.open(TokenFlag::NotTaken)).await {
            Ok(open) => outln!("✓ {label} — {} bookmark(s)", open.bookmarks.len()),
            Err(e) => {
                outln!("✗ {label} — {e:#}");
                failed += 1;
            }
        }
    }
    failed
}

/// Fetch each configured account through the real job builders, returning how many failed.
async fn check_accounts<A: SourceAccount>(overrides: &SyncOverrides, config: &Config) -> usize {
    let source = A::SOURCE;
    let accounts = A::configured(config);
    if accounts.is_empty() {
        outln!("- {source} — no accounts configured");
        return 0;
    }
    let mut failed = 0;
    for account in accounts {
        let name = account.account_name().unwrap_or("(unnamed)");
        let result = match build_job(Some(account), overrides, config) {
            Ok(job) => job.client.fetch().await.map_err(SourceError::into_anyhow),
            Err(e) => Err(e),
        };
        match result {
            Ok(items) => outln!("✓ {source} [{name}] — {} item(s)", items.len()),
            Err(e) => {
                outln!("✗ {source} [{name}] — {e:#}");
                failed += 1;
            }
        }
    }
    failed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::capturing_stdout;

    #[tokio::test]
    async fn doctor_counts_each_destination_it_cannot_check() {
        let config =
            Config::parse("[[pinboard]]\n[[pinboard]]\nname = \"b\"\n[[pinboard]]\nname = \"c\"\n")
                .unwrap();
        let error = run_doctor(&config).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "3 check(s) failed",
            "no entry has a token"
        );

        let one_account = Config::parse(
            "[[pinboard]]\ntoken = \"u:x\"\n[[pinboard]]\nname = \"b\"\ntoken = \"u:x\"\n",
        )
        .unwrap();
        let error = run_doctor(&one_account).await.unwrap_err();
        assert_eq!(error.to_string(), "1 check(s) failed", "refused unread");
    }

    /// Only linkding is configured, so the missing Pinboard token is no failure.
    #[tokio::test]
    async fn doctor_checks_linkding_entries() {
        let config = Config::parse("[[linkding]]\nurl = \"http://127.0.0.1:1\"\n").unwrap();
        let (result, printed) = capturing_stdout(run_doctor(&config)).await;
        assert_eq!(result.unwrap_err().to_string(), "1 check(s) failed");
        assert!(
            printed.contains("✗ linkding — missing linkding token (set a `[[linkding]]` entry's"),
            "{printed}"
        );
        assert!(!printed.contains("pinboard"), "{printed}");
    }
}
