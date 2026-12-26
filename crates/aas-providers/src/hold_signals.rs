//! Keeps aas alive while a login is being renewed.
//!
//! The server retires the old refresh token as it answers, so an aas that ends before the answer is
//! stored loses the login. Ctrl+C, a closed terminal and aas-bar's time limit all end aas by
//! signal: one that arrives during a renewal takes effect right after it.
//!
//! On Windows the same goes for Ctrl+C and Ctrl+Break. Closing the console waits too, but Windows
//! itself ends aas after a few seconds. Signing out, shutting down and `TerminateProcess` (Task
//! Manager) are not covered: Windows does not tell a program that uses its shell library, as aas does.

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
        #[cfg(windows)]
        windows::let_it_end().await;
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
    #[cfg(windows)]
    {
        windows::install();
        if windows::asked_to_stop() {
            return None;
        }
    }
    held.renewals += 1;
    Some(HoldSignals(()))
}

impl Drop for HoldSignals {
    fn drop(&mut self) {
        // aas may end below, whether this renewal worked or not.
        if asked_to_stop() {
            crate::claude::warn_of_misses_before_stopping();
        }
        let mut held = held();
        held.renewals -= 1;
        #[cfg(unix)]
        if held.renewals == 0 {
            unix::restore(std::mem::take(&mut held.replaced));
        }
    }
}

/// Stop here if a signal is waiting for a renewal, instead of going on to something new. On Windows
/// also just after the renewal, since the event ends aas from another thread a moment later.
pub async fn stop_if_asked() {
    #[cfg(unix)]
    if asked_to_stop() {
        finish_renewals().await;
    }
    #[cfg(windows)]
    if windows::asked_to_stop() {
        finish_renewals().await;
        windows::let_it_end().await;
    }
}

/// Whether aas ends once the renewals now running are over.
pub(crate) fn asked_to_stop() -> bool {
    #[cfg(unix)]
    return held().renewals > 0 && unix::asked_to_stop();
    #[cfg(windows)]
    return windows::asked_to_stop();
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

#[cfg(windows)]
mod windows {
    use std::sync::{Mutex, Once};
    use std::time::{Duration, Instant};
    use windows_sys::core::BOOL;
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

    /// Longer than a renewal takes: its request gives up after 20 seconds.
    const LONGEST: Duration = Duration::from_secs(30);
    const STEP: Duration = Duration::from_millis(10);
    /// How long after passing an event on aas may still be about to end.
    const ENDING: Duration = Duration::from_secs(1);

    /// Console events waiting for a renewal, and when the last one was passed on.
    struct Events {
        waiting: usize,
        passed_on: Option<Instant>,
    }

    static EVENTS: Mutex<Events> = Mutex::new(Events {
        waiting: 0,
        passed_on: None,
    });

    fn events() -> std::sync::MutexGuard<'static, Events> {
        EVENTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Windows calls this on a thread of its own, so it can simply wait here. It never claims the
    /// event: whatever would have happened without it (aas ends, or `aas exec` hears Ctrl+C) happens
    /// once the renewals are over.
    unsafe extern "system" fn wait_for_renewals(_event: u32) -> BOOL {
        {
            // Under the same lock as `try_hold`, so no renewal begins unseen in between.
            let held = super::held();
            if held.renewals == 0 {
                return 0;
            }
            events().waiting += 1;
        }
        let began = Instant::now();
        while super::held().renewals > 0 && began.elapsed() < LONGEST {
            std::thread::sleep(STEP);
        }
        let mut events = events();
        events.waiting -= 1;
        events.passed_on = Some(Instant::now());
        0
    }

    /// Stays for good. Windows holds a lock while a handler runs, so taking this one away as a
    /// renewal ends could wait for the very handler that waits for the renewal.
    pub(super) fn install() {
        static INSTALLED: Once = Once::new();
        INSTALLED.call_once(|| {
            // SAFETY: the handler lives as long as the program. Without a console this does nothing.
            unsafe { SetConsoleCtrlHandler(Some(wait_for_renewals), 1) };
        });
    }

    pub(super) fn asked_to_stop() -> bool {
        let events = events();
        events.waiting > 0 || events.passed_on.is_some_and(|at| at.elapsed() < ENDING)
    }

    /// Returns only if aas turns out to live on, because something else took the event.
    pub(super) async fn let_it_end() {
        while asked_to_stop() {
            tokio::time::sleep(STEP).await;
        }
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use ::windows_sys::Win32::System::Console::{
        GenerateConsoleCtrlEvent, SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT,
    };
    use std::os::windows::process::CommandExt;
    use std::time::Duration;

    const CASE: &str = "AAS_TEST_HOLD_SIGNALS";
    /// A console of its own, so the event reaches nothing but the process under test.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// `STATUS_CONTROL_C_EXIT`, how Windows ends a program at Ctrl+C.
    const ENDED_BY_CONSOLE: i32 = 0xC000_013A_u32 as i32;

    /// Run the test `name` again as its own process; returns its exit code and the note it left.
    fn rerun(name: &str, event: &str) -> (Option<i32>, String) {
        let note = std::env::temp_dir().join(format!("aas-hold-{}", uuid::Uuid::new_v4()));
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([&format!("hold_signals::windows_tests::{name}"), "--exact"])
            .env(CASE, &note)
            .env("AAS_TEST_EVENT", event)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let began = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if began.elapsed() > Duration::from_secs(30) {
                let _ = child.kill();
                panic!("{name} never ended");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let written = std::fs::read_to_string(&note).unwrap_or_default();
        let _ = std::fs::remove_file(&note);
        (status.code(), written)
    }

    fn send() {
        let event = match std::env::var("AAS_TEST_EVENT").as_deref() {
            Ok("break") => CTRL_BREAK_EVENT,
            _ => CTRL_C_EVENT,
        };
        // SAFETY: plain system calls. The first undoes an inherited "ignore Ctrl+C".
        unsafe {
            SetConsoleCtrlHandler(None, 0);
            assert_ne!(GenerateConsoleCtrlEvent(event, 0), 0);
        }
    }

    #[test]
    fn an_event_during_a_renewal_ends_aas_only_after_the_login_is_stored() {
        if let Some(note) = std::env::var_os(CASE) {
            let first = try_hold().unwrap();
            let second = try_hold().unwrap();
            send();
            std::thread::sleep(Duration::from_millis(500));
            assert!(try_hold().is_none(), "a renewal began after the event");
            drop(first);
            std::thread::sleep(Duration::from_millis(200));
            std::fs::write(&note, "stored").unwrap();
            drop(second);
            std::thread::sleep(Duration::from_secs(5));
            std::fs::write(&note, "still running").unwrap();
            return;
        }
        for event in ["c", "break"] {
            let ended = rerun(
                "an_event_during_a_renewal_ends_aas_only_after_the_login_is_stored",
                event,
            );
            assert_eq!(ended, (Some(ENDED_BY_CONSOLE), "stored".into()), "{event}");
        }
    }

    #[test]
    fn a_renewal_asked_for_while_stopping_never_begins() {
        if let Some(note) = std::env::var_os(CASE) {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let first = try_hold().unwrap();
                send();
                tokio::time::sleep(Duration::from_millis(500)).await;
                std::fs::write(&note, "waiting").unwrap();
                let second = tokio::spawn(async move {
                    let _hold = hold().await;
                    std::fs::write(&note, "began").unwrap();
                });
                tokio::time::sleep(Duration::from_millis(200)).await;
                drop(first);
                let _ = second.await;
            });
            return;
        }
        let ended = rerun("a_renewal_asked_for_while_stopping_never_begins", "c");
        assert_eq!(ended, (Some(ENDED_BY_CONSOLE), "waiting".into()));
    }

    #[test]
    fn a_listener_still_hears_ctrl_c_and_renewals_go_on() {
        if let Some(note) = std::env::var_os(CASE) {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let mut listener = tokio::signal::windows::ctrl_c().unwrap();
                let renewal = try_hold().unwrap();
                send();
                let early = tokio::time::timeout(Duration::from_millis(500), listener.recv()).await;
                assert!(early.is_err(), "Ctrl+C got through during the renewal");
                drop(renewal);
                listener.recv().await;
                // aas lives on, so the next renewal must not wait for ever.
                let _next = hold().await;
            });
            std::fs::write(&note, "heard").unwrap();
            return;
        }
        let ended = rerun("a_listener_still_hears_ctrl_c_and_renewals_go_on", "c");
        assert_eq!(ended, (Some(0), "heard".into()));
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
