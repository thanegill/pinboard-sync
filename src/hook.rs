//! The `--on-auth-failure` hook: which command a run resolves, and firing it when a source
//! says a credential needs re-authenticating.

use std::cell::Cell;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

use log::{error, info, warn};

use crate::config::Config;
use crate::jobs::SourceAccount;
use crate::source::{Halt, SourceError};

/// `SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE`, for the runs with no per-source
/// `--on-auth-failure` to carry it: `sync --all`, `backup --all` and `cleanup`. clap binds
/// it to the per-source flags only. The NixOS module sets the hook only through it, so
/// without this the service's runs would never fire it.
pub fn on_auth_failure_from_env() -> Option<String> {
    let hook = crate::secrets::env_var("SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE");
    hook.unwrap_or_else(|e| {
        warn!("{e}, so the hook is the config's, if it has one");
        None
    })
    .filter(|command| !command.is_empty())
}

/// `e` as an `anyhow::Error`, firing the hook for [`Halt::Reauth`] only: no credential
/// change clears a rate limit or an edge block, so the hook would send the operator after
/// the wrong problem.
pub fn handle_source_err(e: SourceError, hook: Option<&str>) -> anyhow::Error {
    if let SourceError::Halted(Halt::Reauth(msg)) = &e {
        run_auth_failure_hook(hook, msg);
    }
    e.into_anyhow()
}

/// A source's hook for a run that reads it once per destination: one expired credential
/// must send one alert, not one per destination.
pub struct HookOnce {
    command: Option<String>,
    fired: Cell<bool>,
}

impl HookOnce {
    pub const fn new(command: Option<String>) -> Self {
        Self {
            command,
            fired: Cell::new(false),
        }
    }

    /// [`handle_source_err`], firing the hook for the first [`Halt::Reauth`] only.
    pub fn handle_source_err(&self, e: SourceError) -> anyhow::Error {
        let reauth = matches!(e, SourceError::Halted(Halt::Reauth(_)));
        let fired_before = reauth && self.fired.replace(true);
        let hook = self.command.as_deref().filter(|_| !fired_before);
        handle_source_err(e, hook)
    }
}

/// How long a hook may run: a run waits for it, and on NixOS the other units wait for that
/// run.
const HOOK_LIMIT: Duration = Duration::from_secs(60);

fn run_auth_failure_hook(cmd: Option<&str>, err: &str) {
    let Some(cmd) = cmd else {
        return;
    };
    info!("running the --on-auth-failure hook");
    let mut command = auth_failure_hook_command(cmd, err);
    match status_within(&mut command, HOOK_LIMIT) {
        Ok(Some(s)) if s.success() => {}
        Ok(Some(s)) => error!("the --on-auth-failure hook exited with {s}"),
        Ok(None) => error!(
            "the shell of the --on-auth-failure hook was stopped, as it still ran after {} seconds",
            HOOK_LIMIT.as_secs()
        ),
        Err(e) => error!(
            "failed to run the --on-auth-failure hook via {}: {e}",
            command.get_program().display()
        ),
    }
}

/// `command`'s exit status, or `None` if it had to be killed after `limit`. Only the process
/// itself is: one it started, such as a program in a longer shell command, may go on.
fn status_within(command: &mut Command, limit: Duration) -> std::io::Result<Option<ExitStatus>> {
    let mut child = command.spawn()?;
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.kill()?;
    child.wait()?;
    Ok(None)
}

fn auth_failure_hook_command(cmd: &str, err: &str) -> Command {
    let mut command = Command::new(hook_shell(Path::new("/bin/sh")));
    command
        .arg("-c")
        .arg(cmd)
        .env("SAVED_BOOKMARK_SYNC_AUTH_ERROR", err)
        .env("SAVED_BOOKMARK_SYNC_EVENT", "reauth_required");
    command
}

/// The shell the hook runs under: `system_shell` (`/bin/sh`, as `system(3)` uses) so the
/// caller's `PATH` doesn't matter, else `sh` from `PATH` on a host without one.
fn hook_shell(system_shell: &Path) -> &Path {
    if system_shell.exists() {
        system_shell
    } else {
        Path::new("sh")
    }
}

/// The hook for a `cleanup` run: `SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE`, else the
/// account's, the source default's or `[hooks]`. `cleanup` takes no `--on-auth-failure`,
/// and the NixOS module exports the hook only into the unit environment, never the TOML,
/// so from config alone the `cleanup --all` timer's hook would be dead.
pub fn cleanup_hook<A: SourceAccount>(account: Option<&A>, config: &Config) -> Option<String> {
    A::hook(account, on_auth_failure_from_env(), config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{HackerNewsAccount, RedditAccount};
    use crate::jobs::{build_job, SyncOverrides};
    use crate::secrets::FakeSecretEnv;
    use crate::test_support::scratch_dir;
    use anyhow::anyhow;

    const ENV_HOOK: &[(&str, &str)] = &[("SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE", "env-hook")];

    /// A reddit account with its own hook, in a config whose `[defaults.reddit]` has
    /// another: the two config tiers `cleanup_hook` reads below the env var.
    fn account_and_source_hooks() -> (RedditAccount, Config) {
        let account = RedditAccount {
            on_auth_failure: Some("account-hook".into()),
            ..Default::default()
        };
        let mut config = Config::default();
        config.defaults.reddit.on_auth_failure = Some("source-hook".into());
        (account, config)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hook_that_is_not_text_is_warned_about_and_the_configs_runs() {
        let _env = FakeSecretEnv::set_not_unicode("SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE");
        let (account, config) = account_and_source_hooks();
        let hook = async { cleanup_hook(Some(&account), &config) };
        let (hook, logs) = crate::test_support::capturing_logs(hook).await;
        assert_eq!(hook.as_deref(), Some("account-hook"));
        assert_eq!(
            logs,
            [
                "WARN the environment variable SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE is not valid \
                 UTF-8, so the hook is the config's, if it has one"
            ]
        );
    }

    #[test]
    fn a_hook_for_several_destinations_fires_for_the_first_expired_credential_only() {
        let scratch = scratch_dir("hook-once");
        let log = scratch.path().join("fired");
        let hook = HookOnce::new(Some(format!(
            "echo \"$SAVED_BOOKMARK_SYNC_AUTH_ERROR\" >> {}",
            log.display()
        )));
        let _ = hook.handle_source_err(SourceError::Halted(Halt::RateLimited("slow".into())));
        assert!(!log.exists(), "a rate limit is no reason to fire");
        for message in ["first", "second"] {
            let error = hook.handle_source_err(SourceError::Halted(Halt::Reauth(message.into())));
            assert!(format!("{error:#}").contains(message), "{error:#}");
        }
        assert_eq!(std::fs::read_to_string(log).unwrap(), "first\n");
    }

    /// HackerNews is public, so no command may hand it a hook, whatever the env var or
    /// `[hooks]` say.
    #[test]
    fn hackernews_resolves_no_hook_from_any_tier() {
        let _env = FakeSecretEnv::set(ENV_HOOK);
        let mut config = Config::default();
        config.hooks.on_auth_failure = Some("global-hook".into());
        let cleanup = cleanup_hook::<HackerNewsAccount>(None, &config);
        let overrides = SyncOverrides {
            hackernews_username: Some("bob".into()),
            on_auth_failure: Some("flag-hook".into()),
            ..SyncOverrides::default()
        };
        let job = build_job::<HackerNewsAccount>(None, &overrides, &config).expect("builds");

        assert_eq!(cleanup, None);
        assert_eq!(job.hook, None);
    }

    #[test]
    fn cleanup_falls_back_to_on_auth_failure_env() {
        // The NixOS module exports `onAuthFailure` *only* as this env var -- it never
        // reaches the generated TOML -- and it runs the `cleanup --all` timer with that
        // same environment. Miss this rung and the hook silently never fires for the
        // deployment the whole feature exists for.
        let _env = FakeSecretEnv::set(ENV_HOOK);
        let hook = cleanup_hook::<RedditAccount>(None, &Config::default());

        assert_eq!(hook.as_deref(), Some("env-hook"));
    }

    #[test]
    fn cleanup_env_hook_outranks_the_config_tiers() {
        // Same precedence as `sync`, whose per-source flag is env-backed: the env var is
        // the top rung, above an account or `[defaults.<source>]` entry.
        let _env = FakeSecretEnv::set(ENV_HOOK);
        let (account, config) = account_and_source_hooks();
        let hook = cleanup_hook(Some(&account), &config);

        assert_eq!(hook.as_deref(), Some("env-hook"));
    }

    /// clap hands `sync` and `backup` a variable set to nothing as an empty command, and
    /// `cleanup` reads it itself.
    #[test]
    fn an_empty_variable_leaves_the_hook_to_the_config() {
        let _env = FakeSecretEnv::set(&[("SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE", "")]);
        let (account, config) = account_and_source_hooks();
        let cleanup = cleanup_hook(Some(&account), &config);
        let sync = RedditAccount::hook(Some(&account), Some(String::new()), &config);

        assert_eq!(cleanup.as_deref(), Some("account-hook"));
        assert_eq!(sync, cleanup);
    }

    #[test]
    fn cleanup_uses_the_account_hook_when_no_env_is_set() {
        let (account, config) = account_and_source_hooks();
        let hook = cleanup_hook(Some(&account), &config);

        assert_eq!(hook.as_deref(), Some("account-hook"));
    }

    /// The hook is a real side effect on a real credential expiry, so drive it through
    /// the real hook command rather than a stand-in: the marker file existing is
    /// the only proof the operator's command ran.
    #[test]
    fn the_auth_failure_hook_fires_for_reauth_and_nothing_else() {
        let scratch = scratch_dir("auth-hook");
        let dir = scratch.path();
        let marker = dir.join("fired");
        let hook = format!("touch {}", marker.display());

        // A rate limit is not a credential problem: firing here would send the operator
        // to rotate a token when the fix is to wait.
        handle_source_err(
            SourceError::Halted(Halt::RateLimited("resets at 14:23".into())),
            Some(&hook),
        );
        assert!(!marker.exists(), "a rate limit must not fire the hook");

        handle_source_err(
            SourceError::Halted(Halt::Blocked("Reddit's edge blocked the request".into())),
            Some(&hook),
        );
        assert!(!marker.exists(), "an edge block must not fire the hook");

        handle_source_err(
            SourceError::Other(anyhow!("some transient failure")),
            Some(&hook),
        );
        assert!(!marker.exists(), "an ordinary error must not fire the hook");

        handle_source_err(
            SourceError::Halted(Halt::Reauth("cookie expired".into())),
            Some(&hook),
        );
        assert!(marker.exists(), "a dead credential must fire the hook");
    }

    /// Running the hook, and a hook that fails, are reported through the logger like the
    /// rest of the run, not printed beside it.
    #[tokio::test]
    async fn the_hook_reports_through_the_logger() {
        let ((), logs) = crate::test_support::capturing_logs(async {
            run_auth_failure_hook(Some("exit 0"), "cookie expired");
            run_auth_failure_hook(Some("exit 3"), "cookie expired");
        })
        .await;
        assert_eq!(
            logs,
            [
                "INFO running the --on-auth-failure hook",
                "INFO running the --on-auth-failure hook",
                "ERROR the --on-auth-failure hook exited with exit status: 3",
            ]
        );
    }

    #[test]
    fn a_hook_that_hangs_is_stopped() {
        let started = Instant::now();
        let mut hangs = auth_failure_hook_command("exec sleep 30", "cookie expired");
        let stopped = status_within(&mut hangs, Duration::from_millis(100)).unwrap();
        assert_eq!(stopped, None);
        assert!(started.elapsed() < Duration::from_secs(20));

        let mut ends = auth_failure_hook_command("exit 3", "cookie expired");
        let ended = status_within(&mut ends, Duration::from_secs(20)).unwrap();
        assert_eq!(ended.and_then(|status| status.code()), Some(3));
    }

    /// The NixOS module's units carry no shell on `PATH`
    /// (thanegill/saved-bookmark-sync#77), so the hook must not depend on finding one
    /// there. The command uses only shell builtins, since nothing else is reachable
    /// through an empty `PATH` either.
    #[test]
    fn the_auth_failure_hook_runs_without_a_shell_on_path() {
        let scratch = scratch_dir("auth-hook-no-path");
        let dir = scratch.path();
        let empty_path = dir.join("empty-path");
        std::fs::create_dir(&empty_path).unwrap();
        let marker = dir.join("fired");
        let hook = format!(
            "echo \"$SAVED_BOOKMARK_SYNC_EVENT: $SAVED_BOOKMARK_SYNC_AUTH_ERROR\" > '{}'",
            marker.display()
        );

        let status = auth_failure_hook_command(&hook, "cookie expired")
            .env("PATH", &empty_path)
            .status()
            .expect("the hook's shell is found without PATH");
        assert!(status.success());
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            "reauth_required: cookie expired\n"
        );
    }

    /// NixOS's bashless profile has no `/bin/sh`; there the hook still runs if the unit
    /// puts a shell on `PATH`.
    #[test]
    fn the_hook_shell_falls_back_to_path_without_a_system_shell() {
        let scratch = scratch_dir("hook-shell");
        let dir = scratch.path();
        let system_shell = dir.join("sh");
        assert_eq!(hook_shell(&system_shell), Path::new("sh"));

        std::fs::write(&system_shell, "").unwrap();
        assert_eq!(hook_shell(&system_shell), system_shell);
    }
}
