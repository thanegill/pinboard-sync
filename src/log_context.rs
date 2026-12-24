//! The destination a log line is about, named by the logger and not by each message.
//!
//! Work on a destination runs inside [`naming_destination`] or [`on_destination`], and
//! [`line()`], which every logger formats a record with, puts the label first. A task-local
//! holds the label, so it stays right across an `await` and between destinations worked on
//! at once.

use std::future::Future;

use anyhow::{Context, Result};

tokio::task_local! {
    static DESTINATION: String;
}

/// Run `work`, whose log lines are about the destination `label`.
pub fn naming_destination<T>(
    label: &str,
    work: impl Future<Output = T>,
) -> impl Future<Output = T> {
    DESTINATION.scope(label.to_owned(), Box::pin(work))
}

/// [`naming_destination`] for work that doesn't wait.
pub fn naming_destination_sync<T>(label: &str, work: impl FnOnce() -> T) -> T {
    DESTINATION.sync_scope(label.to_owned(), work)
}

/// [`naming_destination`], with the label on the error too, which is logged once the work is
/// over.
pub async fn on_destination<T>(label: &str, work: impl Future<Output = Result<T>>) -> Result<T> {
    naming_destination(label, work)
        .await
        .with_context(|| label.to_owned())
}

/// Panics in a debug build when work on a destination runs outside [`naming_destination`],
/// where its log lines would not say which one they are about.
#[track_caller]
pub fn expect_destination() {
    debug_assert!(
        DESTINATION.try_with(|_| ()).is_ok(),
        "a destination is used outside `log_context::naming_destination`"
    );
}

/// The text to log for `record`: its message, after the destination's label if it has one.
pub fn line(record: &log::Record) -> String {
    let message = record.args();
    DESTINATION
        .try_with(|label| format!("{label}: {message}"))
        .unwrap_or_else(|_| message.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::capturing_logs;
    use log::info;

    #[tokio::test]
    async fn each_line_names_its_own_destination_though_the_work_is_interleaved() {
        let work = async |step: &str| {
            info!("{step} begun");
            tokio::task::yield_now().await;
            info!("{step} done");
        };
        let ((), logs) = capturing_logs(async {
            futures::join!(
                naming_destination("pinboard", work("read")),
                naming_destination("linkding[home]", work("read")),
                work("fetch"),
            );
        })
        .await;
        assert_eq!(
            logs,
            [
                "INFO pinboard: read begun",
                "INFO linkding[home]: read begun",
                "INFO fetch begun",
                "INFO pinboard: read done",
                "INFO linkding[home]: read done",
                "INFO fetch done",
            ]
        );
    }

    #[tokio::test]
    async fn an_error_names_the_destination_it_came_from() {
        let failing = on_destination("linkding", async { anyhow::bail!("no answer") });
        let error: Result<()> = failing.await;
        assert_eq!(format!("{:#}", error.unwrap_err()), "linkding: no answer");
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "a destination is used outside `log_context::naming_destination`")]
    fn a_destination_used_outside_a_scope_panics() {
        expect_destination();
    }
}
