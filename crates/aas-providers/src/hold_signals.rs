//! Keeps aas alive while a login is being renewed.
//!
//! The server retires the old refresh token as it answers, so an aas that ends before the answer is
//! stored loses the login. Ctrl+C, a closed terminal and aas-bar's time limit all end aas by
//! signal: one that arrives during a renewal takes effect right after it.

use std::sync::{Mutex, MutexGuard};

/// Renewals in progress, and what each signal did before the first of them.
struct Held {
    renewals: usize,
    #[cfg(unix)]
    replaced: [Option<libc::sigaction>; unix::SIGNALS.len()],
}

static HELD: Mutex<Held> = Mutex::new(Held {
    renewals: 0,
    #[cfg(unix)]
    replaced: [None; unix::SIGNALS.len()],
});

fn held() -> MutexGuard<'static, Held> {
    HELD.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Ending signals wait while any of these exists.
pub(crate) struct HoldSignals(());

pub(crate) fn hold() -> HoldSignals {
    let mut held = held();
    #[cfg(unix)]
    if held.renewals == 0 {
        held.replaced = unix::install();
    }
    held.renewals += 1;
    HoldSignals(())
}

impl Drop for HoldSignals {
    fn drop(&mut self) {
        let mut held = held();
        held.renewals -= 1;
        #[cfg(unix)]
        if held.renewals == 0 {
            unix::restore(std::mem::take(&mut held.replaced));
        }
    }
}

/// Wait for renewals still running in the background, for a caller about to end the process.
/// Each one is bounded by its request's time limit.
pub async fn finish_renewals() {
    while held().renewals > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[cfg(unix)]
mod unix {
    use std::sync::atomic::{AtomicBool, Ordering};

    pub(super) const SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
    static ARRIVED: [AtomicBool; SIGNALS.len()] = [const { AtomicBool::new(false) }; SIGNALS.len()];

    /// Runs inside a signal handler: only touches atomics.
    extern "C" fn note(signal: libc::c_int) {
        for (index, held) in SIGNALS.iter().enumerate() {
            if *held == signal {
                ARRIVED[index].store(true, Ordering::SeqCst);
            }
        }
    }

    fn note_address() -> libc::sighandler_t {
        note as extern "C" fn(libc::c_int) as *const () as libc::sighandler_t
    }

    fn current(signal: libc::c_int) -> Option<libc::sigaction> {
        // SAFETY: a null new action only reads the current one into `action`.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            (libc::sigaction(signal, std::ptr::null(), &mut action) == 0).then_some(action)
        }
    }

    /// Only a signal that would end aas is replaced: one that is ignored (`nohup`) or already
    /// handled (`aas exec` waiting for its agent) does not.
    ///
    /// A handler, not `SIG_IGN`: a program started meanwhile gets the default action back instead
    /// of inheriting deafness to Ctrl+C.
    pub(super) fn install() -> [Option<libc::sigaction>; SIGNALS.len()] {
        std::array::from_fn(|index| {
            ARRIVED[index].store(false, Ordering::SeqCst);
            let previous = current(SIGNALS[index])?;
            if previous.sa_sigaction != libc::SIG_DFL {
                return None;
            }
            // SAFETY: `note` is async-signal-safe and lives as long as the program.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = note_address();
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                (libc::sigaction(SIGNALS[index], &action, std::ptr::null_mut()) == 0)
                    .then_some(previous)
            }
        })
    }

    pub(super) fn restore(replaced: [Option<libc::sigaction>; SIGNALS.len()]) {
        for (index, previous) in replaced.into_iter().enumerate() {
            let Some(previous) = previous else {
                continue;
            };
            // A handler installed during the renewal stays, or aas would stop hearing the signal.
            let ours =
                current(SIGNALS[index]).is_some_and(|action| action.sa_sigaction == note_address());
            // SAFETY: puts back an action the system returned, then delivers what arrived.
            unsafe {
                if ours {
                    libc::sigaction(SIGNALS[index], &previous, std::ptr::null_mut());
                }
                if ARRIVED[index].swap(false, Ordering::SeqCst) {
                    libc::raise(SIGNALS[index]);
                }
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    const CASE: &str = "AAS_TEST_HOLD_SIGNALS";

    /// Run the test `name` again as its own process, since what it checks is how a process ends.
    fn rerun(name: &str, note: &std::path::Path) -> std::process::ExitStatus {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([&format!("hold_signals::tests::{name}"), "--exact"])
            .env(CASE, note)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
    }

    fn note_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("aas-hold-{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn a_signal_during_a_renewal_ends_aas_only_after_the_login_is_stored() {
        if let Some(note) = std::env::var_os(CASE) {
            let first = hold();
            let second = hold();
            unsafe { libc::raise(libc::SIGTERM) };
            drop(first);
            std::fs::write(&note, "stored").unwrap();
            drop(second);
            std::fs::write(&note, "still running").unwrap();
            return;
        }
        let note = note_path();
        let status = rerun(
            "a_signal_during_a_renewal_ends_aas_only_after_the_login_is_stored",
            &note,
        );
        let written = std::fs::read_to_string(&note);
        let _ = std::fs::remove_file(&note);
        assert_eq!(written.unwrap(), "stored");
        assert_eq!(status.signal(), Some(libc::SIGTERM));
    }

    #[test]
    fn a_handler_installed_during_a_renewal_keeps_working() {
        if let Some(note) = std::env::var_os(CASE) {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let renewal = hold();
                let mut interrupts =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                        .unwrap();
                drop(renewal);
                unsafe { libc::raise(libc::SIGINT) };
                interrupts.recv().await;
                // With a handler already there, a renewal leaves the signal to it.
                let _renewal = hold();
                unsafe { libc::raise(libc::SIGINT) };
                interrupts.recv().await;
            });
            std::fs::write(&note, "heard").unwrap();
            return;
        }
        let note = note_path();
        let status = rerun("a_handler_installed_during_a_renewal_keeps_working", &note);
        let written = std::fs::read_to_string(&note);
        let _ = std::fs::remove_file(&note);
        assert!(status.success(), "{status}");
        assert_eq!(written.unwrap(), "heard");
    }
}
