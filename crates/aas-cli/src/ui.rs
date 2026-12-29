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
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Ok(None);
    }
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    let answer = answer.trim().to_lowercase();
    Ok(Some(matches!(answer.as_str(), "y" | "yes")))
}
