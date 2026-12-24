//! Refresh usage snapshots that were served stale, without making the caller wait.
//!
//! A slow provider's usage (agy starts its own CLI to read it) is answered from its last snapshot
//! once that has expired, and refreshed here by a detached `aas usage <account> --fresh`. The
//! refresh outlives this process, so the next `aas usage` shows the new reading. Simultaneous
//! refreshes of one account coalesce on the usage fetch lock, so repeated calls cannot pile up
//! live reads.

use aas_providers::AccountUsage;
use std::process::{Command, Stdio};

/// Start a detached refresh for every stale snapshot in `items`. Best effort: a refresh that
/// cannot start leaves the snapshot to be read live on a later call.
pub fn refresh_stale(items: &[AccountUsage]) {
    let stale = items.iter().filter(|item| item.stale);
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    for item in stale {
        let mut command = Command::new(&exe);
        command
            .args(["usage", scope(item), "--fresh", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        detach(&mut command);
        // Not waited on: the refresh writes the shared cache, and its exit status reports nothing
        // a caller could act on.
        let _ = command.spawn();
    }
}

/// What `aas usage` should be given to refresh `item`. It reads a provider name as the provider
/// before an account name, so an account named after a provider (an agy account called `codex`)
/// is refreshed by scanning its own provider instead, which includes it.
fn scope(item: &AccountUsage) -> &str {
    if aas_core::naming::normalize_provider(&item.name).is_some() {
        &item.provider
    } else {
        &item.name
    }
}

/// Keep the refresh out of the terminal's process group, so Ctrl+C in the shell that ran this
/// command does not cut it short.
#[cfg(unix)]
fn detach(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(windows)]
fn detach(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
}

#[cfg(not(any(unix, windows)))]
fn detach(_command: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(provider: &str, name: &str) -> AccountUsage {
        AccountUsage {
            provider: provider.into(),
            name: name.into(),
            email: None,
            active: false,
            usage: Default::default(),
            cached: true,
            fetched_at_ms: None,
            stale: true,
            uncertain: true,
        }
    }

    #[test]
    fn an_account_named_after_a_provider_is_refreshed_through_its_own() {
        assert_eq!(scope(&item("agy", "work")), "work");
        assert_eq!(scope(&item("agy", "codex")), "agy");
    }
}
