//! The destination and source a log line is about, named by the logger and not by each
//! message.
//!
//! Work on a destination runs inside [`naming_destination`] or [`on_destination`], and work
//! on a source inside [`naming_source`]. [`line()`], which every logger formats a record
//! with, puts their labels first, the destination's before the source's whichever scope is
//! the outer one. Task-locals hold the labels, so they stay right across an `await` and
//! between accounts worked on at once.

use std::future::Future;

use anyhow::{Context, Result};
use tokio::task::LocalKey;

tokio::task_local! {
    static DESTINATION: String;
    static SOURCE: String;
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

/// Run `work`, whose log lines are about the source account `label`.
pub fn naming_source<T>(label: &str, work: impl Future<Output = T>) -> impl Future<Output = T> {
    SOURCE.scope(label.to_owned(), Box::pin(work))
}

/// [`naming_source`] for work that doesn't wait.
pub fn naming_source_sync<T>(label: &str, work: impl FnOnce() -> T) -> T {
    SOURCE.sync_scope(label.to_owned(), work)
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

/// [`expect_destination`] for a source and [`naming_source`].
#[track_caller]
pub fn expect_source() {
    debug_assert!(
        SOURCE.try_with(|_| ()).is_ok(),
        "a source is used outside `log_context::naming_source`"
    );
}

/// The value of `result`, or `None` once `warn` has logged why there is none.
pub fn ok_or_warn<T, E>(result: Result<T, E>, warn: impl FnOnce(E)) -> Option<T> {
    result.map_or_else(
        |error| {
            warn(error);
            None
        },
        Some,
    )
}

/// The text to log for `record`: its message, after the labels of what it is about.
#[expect(
    clippy::disallowed_methods,
    reason = "outside the scope there is no label to give"
)]
pub fn line(record: &log::Record) -> String {
    let prefix = |label: &'static LocalKey<String>| {
        label
            .try_with(|label| format!("{label}: "))
            .unwrap_or_default()
    };
    let (destination, source) = (prefix(&DESTINATION), prefix(&SOURCE));
    format!("{destination}{source}{}", record.args())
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
    async fn a_line_about_both_names_the_destination_first_whichever_scope_is_outside() {
        let ((), logs) = capturing_logs(async {
            naming_destination("pinboard", naming_source("github", async { info!("in") })).await;
            naming_source("github", async {
                naming_destination_sync("pinboard", || info!("out"));
                info!("alone");
            })
            .await;
        })
        .await;
        assert_eq!(
            logs,
            [
                "INFO pinboard: github: in",
                "INFO pinboard: github: out",
                "INFO github: alone",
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
        naming_source_sync("github", expect_destination);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "a source is used outside `log_context::naming_source`")]
    fn a_source_used_outside_a_scope_panics() {
        naming_destination_sync("pinboard", expect_source);
    }
}
