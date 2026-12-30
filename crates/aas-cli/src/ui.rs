//! Consistent, TTY-aware terminal output: colored status lines + small styling helpers.
//! Colors are applied only on a real terminal and are disabled when `NO_COLOR` is set.

use owo_colors::OwoColorize;
use std::fmt::Display;
use std::io::IsTerminal;

fn enabled(is_tty: bool) -> bool {
    is_tty && std::env::var_os("NO_COLOR").is_none()
}
fn out() -> bool {
    enabled(std::io::stdout().is_terminal())
}
fn eout() -> bool {
    enabled(std::io::stderr().is_terminal())
}

/// `✗ …` in red, to stderr.
pub fn error(msg: impl Display) {
    if eout() {
        eprintln!("{} {msg}", "✗".red().bold());
    } else {
        eprintln!("✗ {msg}");
    }
}

/// `✓ …` in green, to stdout.
pub fn success(msg: impl Display) {
    if out() {
        println!("{} {msg}", "✓".green().bold());
    } else {
        println!("✓ {msg}");
    }
}

/// `→ …` step/progress line in cyan, to stdout.
pub fn step(msg: impl Display) {
    if out() {
        println!("{} {msg}", "→".cyan().bold());
    } else {
        println!("→ {msg}");
    }
}

/// `! …` in yellow, to stderr.
pub fn warn(msg: impl Display) {
    if eout() {
        eprintln!("{} {msg}", "!".yellow().bold());
    } else {
        eprintln!("! {msg}");
    }
}

/// Dimmed, indented hint line to stderr.
pub fn hint(msg: impl Display) {
    if eout() {
        eprintln!("{}", format!("  {msg}").dimmed());
    } else {
        eprintln!("  {msg}");
    }
}

// ---- inline string styling (stdout) ----

pub fn heading(s: &str) -> String {
    if out() {
        s.bold().to_string()
    } else {
        s.to_string()
    }
}
pub fn dim(s: &str) -> String {
    if out() {
        s.dimmed().to_string()
    } else {
        s.to_string()
    }
}

/// A question whose answer is no unless it is yes; `None` if there is nobody to ask.
pub fn ask(question: &str) -> std::io::Result<Option<bool>> {
    ask_or(question, false)
}

/// The same; Enter alone gives `default`.
pub fn ask_or(question: &str, default: bool) -> std::io::Result<Option<bool>> {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Ok(None);
    }
    print!("{question} {} ", if default { "[Y/n]" } else { "[y/N]" });
    std::io::stdout().flush()?;
    let mut answer = String::new();
    // A terminal that closed did not agree.
    let default = std::io::stdin().read_line(&mut answer)? > 0 && default;
    let answer = answer.trim().to_lowercase();
    Ok(Some(match answer.as_str() {
        "" => default,
        answer => matches!(answer, "y" | "yes"),
    }))
}

/// What a person says where one answer is for now and two are kept.
#[derive(Clone, Copy, PartialEq)]
pub enum Decision {
    Once,
    Always,
    Never,
}

/// A yes from habit is for this once; `None` for Enter alone and anything that is no answer, or if
/// there is nobody to ask. With `may_be_alone` it is an error of kind `TimedOut` if nothing is typed
/// for two minutes.
pub fn decide(question: &str, may_be_alone: bool) -> std::io::Result<Option<Decision>> {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Ok(None);
    }
    print!("{question} [y/a/n] ");
    std::io::stdout().flush()?;
    if may_be_alone && !is_typed_within(120_000) {
        // What was typed without Enter is not for the shell either.
        crate::exec::carry::forget_typed();
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(match answer.trim().to_lowercase().as_str() {
        "y" | "yes" => Some(Decision::Once),
        "a" | "always" => Some(Decision::Always),
        "n" | "no" | "never" => Some(Decision::Never),
        _ => None,
    })
}

#[cfg(unix)]
fn is_typed_within(ms: i32) -> bool {
    let ms = std::env::var("AAS_TEST_ANSWER_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .unwrap_or(ms);
    let mut input = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one entry, which outlives the call. If it cannot wait, the read that follows does.
    unsafe { libc::poll(&mut input, 1, ms) != 0 }
}

#[cfg(not(unix))]
fn is_typed_within(_: i32) -> bool {
    true
}

/// A question with numbered answers, asked again until one of them is given. `Some(0)` is Enter alone
/// or a terminal that closed; `None` if there is nobody to ask. A yes from habit is no answer.
pub fn choose(question: &str, answers: usize) -> std::io::Result<Option<usize>> {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Ok(None);
    }
    let numbers: Vec<_> = (1..=answers).map(|n| n.to_string()).collect();
    loop {
        print!("{question} [{}] ", numbers.join("/"));
        std::io::stdout().flush()?;
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer)? == 0 || answer.trim().is_empty() {
            return Ok(Some(0));
        }
        if let Some(at) = numbers.iter().position(|n| n == answer.trim()) {
            return Ok(Some(at + 1));
        }
        println!("     That is none of the answers: type a number, or Enter alone.");
    }
}
