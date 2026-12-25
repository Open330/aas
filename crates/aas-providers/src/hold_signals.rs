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

/// Call just before the request that spends the old token. Once aas has been asked to stop, this
/// waits for the renewals already running, and aas ends with the last of them.
pub(crate) async fn hold() -> HoldSignals {
    loop {
        if let Some(hold) = try_hold() {
            return hold;
        }
        finish_renewals().await;
    }
}

/// `None` while a signal waits for another renewal: no further one may begin.
fn try_hold() -> Option<HoldSignals> {
    let mut held = held();
    #[cfg(unix)]
    if held.renewals == 0 {
        held.replaced = unix::install();
    } else if unix::asked_to_stop() {
        return None;
    }
    held.renewals += 1;
    Some(HoldSignals(()))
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

/// Stop here if a signal is waiting for a renewal, instead of going on to something new.
pub async fn stop_if_asked() {
    #[cfg(unix)]
    if held().renewals > 0 && unix::asked_to_stop() {
        finish_renewals().await;
    }
}

/// Wait for renewals still running in the background, for a caller about to end the process.
pub async fn finish_renewals() {
    while held().renewals > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[cfg(unix)]
mod unix {
    use std::sync::atomic::{AtomicBool, Ordering};

    /// SIGPIPE is here because the tool that writes the Keychain can be stopped by the same Ctrl+C
    /// while aas is writing to it. That write then fails and is tried again.
    pub(super) const SIGNALS: [libc::c_int; 4] =
        [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGPIPE];
    static ARRIVED: [AtomicBool; SIGNALS.len()] = [const { AtomicBool::new(false) }; SIGNALS.len()];

    /// Runs inside a signal handler: only touches atomics.
    extern "C" fn note(signal: libc::c_int) {
        for (index, held) in SIGNALS.iter().enumerate() {
            if *held == signal {
                ARRIVED[index].store(true, Ordering::SeqCst);
            }
        }
    }

    pub(super) fn asked_to_stop() -> bool {
        SIGNALS
            .iter()
            .zip(&ARRIVED)
            .any(|(signal, arrived)| *signal != libc::SIGPIPE && arrived.load(Ordering::SeqCst))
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
            let signal = SIGNALS[index];
            // SAFETY: only puts back actions the system returned, then delivers what arrived.
            unsafe {
                let mut replaced: libc::sigaction = std::mem::zeroed();
                // A handler installed during the renewal stays, or aas would stop hearing the
                // signal. Swapping first leaves no moment in which one could be overwritten unseen.
                if libc::sigaction(signal, &previous, &mut replaced) == 0
                    && replaced.sa_sigaction != note_address()
                {
                    libc::sigaction(signal, &replaced, std::ptr::null_mut());
                }
                // The write a SIGPIPE was about has already failed.
                if ARRIVED[index].swap(false, Ordering::SeqCst) && signal != libc::SIGPIPE {
                    libc::raise(signal);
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
            let first = try_hold().unwrap();
            let second = try_hold().unwrap();
            unsafe { libc::raise(libc::SIGTERM) };
            assert!(try_hold().is_none(), "a renewal began after the signal");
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
    fn a_renewal_asked_for_while_stopping_never_begins() {
        if let Some(note) = std::env::var_os(CASE) {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let first = try_hold().unwrap();
                unsafe { libc::raise(libc::SIGTERM) };
                std::fs::write(&note, "waiting").unwrap();
                let began = note.clone();
                let second = tokio::spawn(async move {
                    let _hold = hold().await;
                    std::fs::write(&began, "began").unwrap();
                });
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                drop(first);
                let _ = second.await;
            });
            return;
        }
        let note = note_path();
        let status = rerun("a_renewal_asked_for_while_stopping_never_begins", &note);
        let written = std::fs::read_to_string(&note);
        let _ = std::fs::remove_file(&note);
        assert_eq!(written.unwrap(), "waiting");
        assert_eq!(status.signal(), Some(libc::SIGTERM));
    }

    #[test]
    fn a_handler_installed_during_a_renewal_keeps_working() {
        if let Some(note) = std::env::var_os(CASE) {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                // As `aas` runs: a broken pipe ends it.
                unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
                let renewal = try_hold().unwrap();
                unsafe { libc::raise(libc::SIGPIPE) };
                let mut interrupts =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                        .unwrap();
                drop(renewal);
                unsafe { libc::raise(libc::SIGINT) };
                interrupts.recv().await;
                // With a handler already there, a renewal leaves the signal to it.
                let _renewal = try_hold().unwrap();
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
