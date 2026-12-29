//! `aas shim` — make the bare provider CLI (`claude`, `codex`, …) use the aas-active account.
//!
//! `switch` normally materializes the active credential into the provider's native store, but
//! that is not always possible: Claude's long-lived `setup-token` credential is only accepted
//! through `CLAUDE_CODE_OAUTH_TOKEN`, so `claude::switch_to` deliberately skips the native write
//! for it. A shim closes the gap uniformly — the bare command re-enters through
//! `aas exec <active>`, which already knows how to hand each credential shape to the agent.

use crate::exec::{agent_bin, SHIM_BIN_ENV};
use crate::ui;
use aas_core::naming::normalize_provider_key;
use aas_core::platform::config_dir;
use std::path::{Path, PathBuf};

/// Set by a shim that asks for the active account: in a folder with accounts of its own (`aas here`)
/// it needs one even if none is active.
pub(crate) const ASKS_ENV: &str = "AAS_SHIM_ASKS";

/// The exit code by which `aas here --holds` tells a shim not to start the CLI.
pub(crate) const NOT_HERE: i32 = 73;

/// Providers whose native CLI `aas exec` can launch.
pub const SHIMMABLE: &[&str] = &["claude", "codex", "grok", "pi", "agy"];

#[derive(clap::Subcommand, Debug)]
pub enum ShimAction {
    /// Install shims (default: every supported CLI found on PATH).
    Install {
        #[arg(value_name = "PROVIDER")]
        providers: Vec<String>,
        /// Pin a specific executable instead of the first on PATH (requires one provider).
        #[arg(long, value_name = "PATH")]
        bin: Option<PathBuf>,
        /// Also put the shims first on PATH in new terminals: adds one line to the shell's startup
        /// file.
        #[arg(long)]
        setup: bool,
    },
    /// Remove installed shims (default: all).
    Uninstall {
        #[arg(value_name = "PROVIDER")]
        providers: Vec<String>,
    },
    /// Show installed shims and whether they actually take precedence on PATH.
    Status,
}

/// Environment that means the caller has already chosen a backend or credential for `provider`.
///
/// Wrappers that point the agent at a third-party Anthropic-compatible endpoint (Kimi, GLM, an
/// internal proxy) export their own base URL and token and then invoke the agent by name — which
/// now finds the shim. Re-entering through `aas exec` would strip those credentials
/// (`scrub_inherited_credentials`) and substitute the active account's, leaving the call pointed
/// at the third-party endpoint while authenticating as Anthropic. An explicit choice must win.
fn override_env(provider: &str) -> &'static [&'static str] {
    match provider {
        "claude" => &[
            "CLAUDE_CONFIG_DIR",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
        ],
        "codex" => &["CODEX_HOME", "OPENAI_API_KEY", "OPENAI_BASE_URL"],
        "grok" => &["GROK_HOME", "XAI_API_KEY", "GROK_API_KEY"],
        "pi" => &["PI_CODING_AGENT_DIR", "PI_AUTH_JSON"],
        // agy's home is `$HOME`, which is always set, so it cannot mark a chosen profile. aas sets
        // `AAS_REAL_HOME` whenever it hands agy a profile home (exec, usage, login), so that is
        // what says the profile has already been chosen.
        "agy" => &["AAS_REAL_HOME", "GEMINI_API_KEY", "AGY_ADC_AUTH"],
        _ => &[],
    }
}

pub fn shim_dir() -> PathBuf {
    config_dir().join("shims")
}

fn sh_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// True when `dir` sits inside the system temp directory.
fn under_temp_dir(dir: &Path) -> bool {
    let tmp = std::env::temp_dir();
    match (dir.canonicalize(), tmp.canonicalize()) {
        (Ok(dir), Ok(tmp)) => dir.starts_with(tmp),
        _ => dir.starts_with(&tmp),
    }
}

/// Locate the provider's real CLI, skipping our own shim directory so a reinstall can never
/// point a shim at itself.
///
/// The system temp directory is skipped for the same reason: wrappers that re-launch the agent
/// install a per-session copy of it there (cmux wraps `codex` this way), so recording one both
/// sends every launch back through the wrapper and goes stale the moment that directory is
/// cleaned up.
fn real_binary(bin: &str) -> Option<PathBuf> {
    real_binaries(bin).into_iter().next()
}

/// The CLI the installed shim for `bin` pins, while it is still executable.
pub(crate) fn pinned_binary(bin: &str) -> Option<PathBuf> {
    pinned_in(&shim_dir(), bin)
}

fn pinned_in(shims: &Path, bin: &str) -> Option<PathBuf> {
    std::fs::read_to_string(shims.join(bin))
        .ok()
        .and_then(|body| recorded_binary(&body))
        .filter(|path| is_executable(path))
}

/// The CLI `aas exec` runs for `bin`: the installed shim's pinned path, else the first real
/// CLI on `PATH`. `exec::agent_program` resolves the same way, so `aas update` updates the
/// binary sessions actually run.
pub(crate) fn launched_binary(bin: &str) -> Option<PathBuf> {
    pinned_binary(bin).or_else(|| real_binary(bin))
}

fn real_binaries(bin: &str) -> Vec<PathBuf> {
    let shims = shim_dir();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut found: Vec<PathBuf> = Vec::new();
    for candidate in std::env::split_paths(&path)
        .filter(|dir| !same_dir(dir, &shims) && !under_temp_dir(dir))
        .map(|dir| dir.join(bin))
        .filter(|candidate| is_executable(candidate))
    {
        if !found.iter().any(|existing| same_dir(existing, &candidate)) {
            found.push(candidate);
        }
    }
    found
}

fn explicit_binary(path: &Path, bin: &str, shims: &Path) -> anyhow::Result<PathBuf> {
    // Preserve launcher symlinks: package managers move their targets on upgrade.
    let path = std::path::absolute(path)?;
    anyhow::ensure!(
        path.file_name() == Some(std::ffi::OsStr::new(bin)),
        "--bin must name a `{bin}` executable"
    );
    anyhow::ensure!(is_executable(&path), "{} is not executable", path.display());
    anyhow::ensure!(
        !same_dir(path.parent().unwrap(), shims) && !same_dir(&path, &shims.join(bin)),
        "--bin cannot point to an AAS shim"
    );
    Ok(path)
}

/// Read only our literal shell assignment; never evaluate an installed script.
/// This also supports shims generated before explicit binary selection was added, and the
/// earliest shims, which name the CLI only in their `exec '<path>' "$@"` lines.
fn recorded_binary(body: &str) -> Option<PathBuf> {
    let prefix = format!("{SHIM_BIN_ENV}=");
    if let Some(value) = body.lines().find_map(|line| line.strip_prefix(&prefix)) {
        return unquote(value);
    }
    body.lines()
        .filter_map(|line| line.trim().strip_prefix("exec ")?.strip_suffix(" \"$@\""))
        .find_map(unquote)
}

/// The path `value` names when it is exactly one `sh_quote`d word.
fn unquote(value: &str) -> Option<PathBuf> {
    let path = PathBuf::from(
        value
            .strip_prefix('\'')?
            .strip_suffix('\'')?
            .replace("'\\''", "'"),
    );
    (sh_quote(&path) == value).then_some(path)
}

pub(crate) fn warn_alternatives(bin: &str, selected: &Path) {
    let alternatives: Vec<_> = real_binaries(bin)
        .into_iter()
        .filter(|candidate| !same_dir(candidate, selected))
        .collect();
    if alternatives.is_empty() {
        return;
    }
    ui::warn(format!(
        "{bin}: other installations found; updating one does not update the pinned CLI:"
    ));
    // stderr, like the warning above it, so the list cannot be reordered away from it.
    for path in alternatives {
        eprintln!("    {}", path.display());
    }
    ui::hint(format!(
        "choose with `aas shim install {bin} --bin <path-to-{bin}>`."
    ));
}

fn shim_body(provider: &str, real: &Path, aas: &Path) -> String {
    let real = sh_quote(real);
    let aas = sh_quote(aas);
    let mut s = String::new();
    s.push_str("#!/bin/sh\n");
    s.push_str("# Generated by `aas shim install` - do not edit.\n");
    s.push_str("# Routes the bare CLI through whichever account `aas` has active.\n\n");
    s.push_str(
        "# Re-entry guard: `aas exec` resolves the agent through PATH and would otherwise\n",
    );
    s.push_str("# find this shim again, recursing forever. The guard is dropped before the real\n");
    s.push_str("# CLI starts so nothing it spawns inherits it and later bypasses routing.\n");
    s.push_str("if [ -n \"${AAS_SHIM:-}\" ]; then\n");
    s.push_str("  unset AAS_SHIM\n");
    s.push_str(&format!("  exec {real} \"$@\"\n"));
    s.push_str("fi\n\n");
    s.push_str(
        "# An explicit backend choice in the environment wins: a wrapper that already set its\n",
    );
    s.push_str("# own endpoint or credential must not be rewritten to the active account.\n");
    s.push_str(&format!(
        "for _aas_var in {}; do\n",
        override_env(provider).join(" ")
    ));
    s.push_str("  eval \"_aas_val=\\${$_aas_var:-}\"\n");
    s.push_str("  if [ -n \"$_aas_val\" ]; then\n");
    s.push_str(
        "    # Unless it is an account of aas that this folder does not use (`aas here`).\n",
    );
    s.push_str("    # Any other failure, as of an older aas, must not block the real CLI.\n");
    s.push_str(&format!(
        "    _aas_why=$({aas} here --holds {provider} 2>&1)\n"
    ));
    s.push_str(&format!("    if [ $? = {NOT_HERE} ]; then\n"));
    s.push_str("      printf '%s\\n' \"$_aas_why\" >&2\n      exit 1\n    fi\n");
    s.push_str(&format!("    exec {real} \"$@\"\n"));
    s.push_str("  fi\n");
    s.push_str("done\n\n");
    s.push_str("# No active account (or aas unavailable) must never block the real CLI.\n");
    s.push_str(&format!(
        "active=$({ASKS_ENV}=1 {aas} active {provider} 2>/dev/null)\n"
    ));
    s.push_str("case $? in\n  0) ;;\n");
    s.push_str("  # Except where the rule of a folder (`aas here`) says that it may not start.\n");
    s.push_str(&format!(
        "  {NOT_HERE}) {ASKS_ENV}=1 {aas} active {provider} >/dev/null; exit 1 ;;\n"
    ));
    s.push_str("  *) active='' ;;\nesac\n");
    s.push_str("if [ -z \"$active\" ]; then\n");
    s.push_str(&format!("  exec {real} \"$@\"\n"));
    s.push_str("fi\n\n");
    s.push_str("AAS_SHIM=1\n");
    s.push_str("export AAS_SHIM\n");
    s.push_str(
        "# Hand the resolved CLI to `aas exec` so it does not look the agent up on PATH again:\n",
    );
    s.push_str(
        "# a third-party wrapper around the same CLI sits ahead of this shim and would run\n",
    );
    s.push_str("# a second time, prepending its own flags twice.\n");
    s.push_str(&format!("{}={real}\n", SHIM_BIN_ENV));
    s.push_str(&format!("export {}\n", SHIM_BIN_ENV));
    s.push_str("# `--` forwards every argument verbatim, so agent flags (-d/--debug/-b) are not\n");
    s.push_str("# eaten by aas's own exec options.\n");
    s.push_str(&format!("exec {aas} exec \"$active\" -- \"$@\"\n"));
    s
}

fn resolve_targets(providers: &[String]) -> anyhow::Result<Vec<String>> {
    if providers.is_empty() {
        return Ok(SHIMMABLE.iter().map(|p| (*p).to_string()).collect());
    }
    providers
        .iter()
        .map(|raw| {
            let key = normalize_provider_key(raw);
            if SHIMMABLE.contains(&key.as_str()) {
                Ok(key)
            } else {
                anyhow::bail!("no native CLI to shim for provider '{raw}'")
            }
        })
        .collect()
}

fn set_executable(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    let _ = path;
    Ok(())
}

pub fn install(
    providers: &[String],
    bin_override: Option<&Path>,
    setup: bool,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        bin_override.is_none() || providers.len() == 1,
        "--bin requires exactly one provider"
    );
    let targets = resolve_targets(providers)?;
    let dir = shim_dir();
    let selected = bin_override
        .map(|path| explicit_binary(path, agent_bin(&targets[0]).unwrap(), &dir))
        .transpose()?;
    std::fs::create_dir_all(&dir)?;
    let aas = std::env::current_exe()?;
    let mut installed = 0usize;

    for provider in targets {
        let Some(bin) = agent_bin(&provider) else {
            continue;
        };
        let Some(real) = selected.clone().or_else(|| real_binary(bin)) else {
            ui::hint(format!("{provider}: `{bin}` is not on PATH — skipped"));
            continue;
        };
        let path = dir.join(bin);
        std::fs::write(&path, shim_body(&provider, &real, &aas))?;
        set_executable(&path)?;
        ui::success(format!("{bin} → {}", real.display()));
        warn_alternatives(bin, &real);
        installed += 1;
    }

    if installed == 0 {
        ui::warn("no shims installed — none of the supported CLIs were found on PATH.");
        return Ok(());
    }
    println!();
    ui::hint(format!("shim dir: {}", dir.display()));
    put_first(setup)
}

/// Let these start through aas in new terminals, keeping the CLI that a wrapper runs already.
pub(crate) fn set_up(providers: &[&str]) -> anyhow::Result<()> {
    for provider in providers {
        ensure(provider);
    }
    put_first(true)
}

/// Whether new terminals start `bin` through aas.
pub(crate) fn is_ready(bin: &str) -> bool {
    let (file, line) = path_line();
    follows(bin) || (shim_dir().join(bin).is_file() && is_set_up(&file, &line, &[bin]))
}

/// Put the shims first on `PATH` with `setup`, or say how.
fn put_first(setup: bool) -> anyhow::Result<()> {
    let dir = shim_dir();
    if path_has_precedence(&dir) {
        ui::success("shim directory already precedes the real CLIs on PATH.");
    } else if setup && !cfg!(windows) {
        let (file, line) = path_line();
        if !is_set_up(&file, &line, &installed_shims(&dir)) && !add_line(&file, &line)? {
            warn_not_first(&file.display().to_string());
            return Ok(());
        }
        ui::success(format!(
            "every new terminal starts them through aas ({} puts the shim directory first on PATH)",
            file.display()
        ));
        ui::warn(format!(
            "not in this terminal yet. Open a new one, or run:  {line}"
        ));
    } else {
        ui::warn("the shim directory is not ahead of the real CLIs on PATH yet — add:");
        println!("  export PATH=\"{}:$PATH\"", dir.display());
        if !cfg!(windows) {
            ui::hint("or let aas add it to your shell's startup file:  aas shim install --setup");
        }
    }
    Ok(())
}

/// Say what plain `claude` misses when it does not start through aas.
pub(crate) fn hint_set_up(provider: &str) {
    if cfg!(windows) || !matches!(provider, "claude" | "codex") {
        return;
    }
    let (file, line) = path_line();
    let Some(bin) = agent_bin(provider).filter(|bin| !follows(bin)) else {
        return;
    };
    if !is_set_up(&file, &line, &[bin]) {
        ui::hint(format!(
            "plain `{bin}` starts without aas, so aas cannot go on with another account when this \
             one runs out. To change that, once:  aas setup"
        ));
    }
}

/// Put the wrapper for `provider` in place, or bring it up to date, keeping the CLI it runs.
/// Harmless until the directory is on `PATH`.
pub(crate) fn ensure(provider: &str) {
    if cfg!(windows) || !SHIMMABLE.contains(&provider) {
        return;
    }
    let Some(bin) = agent_bin(provider) else {
        return;
    };
    let Some(real) = launched_binary(bin) else {
        ui::hint(format!(
            "`{bin}` is not on PATH, so there is no plain `{bin}` to set up"
        ));
        return;
    };
    let write = || -> std::io::Result<()> {
        let dir = shim_dir();
        std::fs::create_dir_all(&dir)?;
        let (path, body) = (
            dir.join(bin),
            shim_body(provider, &real, &std::env::current_exe()?),
        );
        if std::fs::read_to_string(&path).ok().as_deref() == Some(body.as_str()) {
            return Ok(());
        }
        // In one step: a shell may be starting the old one.
        let new = dir.join(format!(".{bin}.{}", std::process::id()));
        std::fs::write(&new, body)?;
        set_executable(&new)?;
        std::fs::rename(&new, &path)
    };
    if let Err(error) = write() {
        ui::warn(format!("could not set up plain `{bin}`: {error}"));
    }
}

/// Whether the bare `bin` typed in this shell runs its shim.
pub(crate) fn follows(bin: &str) -> bool {
    let dir = shim_dir();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let first = std::env::split_paths(&path)
        .filter(|entry| !under_temp_dir(entry) || same_dir(entry, &dir))
        .find(|entry| is_executable(&entry.join(bin)));
    first.is_some_and(|entry| same_dir(&entry, &dir))
}

/// The shell's startup file and the line that puts the shims first in it.
pub(crate) fn path_line() -> (PathBuf, String) {
    let dir = shim_dir();
    let home = aas_core::platform::home_dir();
    let shell = std::env::var("SHELL").unwrap_or_default();
    if shell.ends_with("fish") {
        let line = format!("fish_add_path --path --move {}", sh_quote(&dir));
        let config = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty());
        let config = config.map_or_else(|| home.join(".config"), PathBuf::from);
        return (config.join("fish/config.fish"), line);
    }
    let file = if shell.ends_with("zsh") {
        let own = std::env::var_os("ZDOTDIR").filter(|v| !v.is_empty());
        own.map_or(home, PathBuf::from).join(".zshrc")
    } else if cfg!(target_os = "macos") {
        // A login shell reads only the first of these. A new one would hide the user's own.
        let names = [".bash_profile", ".bash_login", ".profile"];
        let mut own = names.iter().map(|name| home.join(name));
        own.find(|file| file.exists())
            .unwrap_or_else(|| home.join(names[0]))
    } else {
        home.join(".bashrc")
    };
    (file, format!("export PATH=\"{}:$PATH\"", dir.display()))
}

pub(crate) fn has_line(file: &Path, line: &str) -> bool {
    std::fs::read_to_string(file).is_ok_and(|text| text.lines().any(|l| l.trim() == line))
}

/// Whether new terminals start these through aas. The line alone does not say so: something after it
/// may have put another directory first, which shows in a terminal that has read it.
pub(crate) fn is_set_up(file: &Path, line: &str, bins: &[&str]) -> bool {
    has_line(file, line) && !(on_path() && bins.iter().any(|bin| !follows(bin)))
}

fn on_path() -> bool {
    let dir = shim_dir();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let found = std::env::split_paths(&path).any(|entry| same_dir(&entry, &dir));
    found
}

/// Append the line to the startup file, leaving what is there as it is. `false` if it is the last one
/// already: then this terminal is older than the line, or something else overrides it.
pub(crate) fn add_line(file: &Path, line: &str) -> anyhow::Result<bool> {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let last = text.lines().map(str::trim).rfind(|line| !line.is_empty());
    if last == Some(line) {
        return Ok(false);
    }
    append(file, line).map_err(|error| {
        anyhow::anyhow!("could not add the line to {}: {error}", file.display())
    })?;
    Ok(true)
}

/// Said where the line is there and does not work in this terminal.
pub(crate) fn warn_not_first(file: &str) {
    ui::warn(format!(
        "{file} ends with the line that puts aas first on PATH, but in this terminal another \
         directory with the same CLI comes before it. Try a new terminal. If it is the same there, \
         something read after {file}, such as another startup file, adds that directory."
    ));
}

fn append(file: &Path, line: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let before = match std::fs::read(file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    let gap = if before.is_empty() || before.ends_with(b"\n") {
        ""
    } else {
        "\n"
    };
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)?
        .write_all(
            format!(
                "{gap}# aas: plain claude and codex follow `aas switch` and `aas here`\n{line}\n"
            )
            .as_bytes(),
        )
}

pub fn uninstall(providers: &[String]) -> anyhow::Result<()> {
    let dir = shim_dir();
    let mut removed = 0usize;
    for provider in resolve_targets(providers)? {
        let Some(bin) = agent_bin(&provider) else {
            continue;
        };
        let path = dir.join(bin);
        let was_ready = is_ready(bin);
        match std::fs::remove_file(&path) {
            Ok(()) => {
                ui::success(format!("removed {bin}"));
                if let Some(folders) = crate::here::limited_folders(&provider).filter(|_| was_ready)
                {
                    ui::warn(format!(
                        "plain `{bin}` no longer keeps to the accounts of {folders}, only `aas exec {bin}` does. \
                         To have it back:  aas shim install {provider} --setup"
                    ));
                }
                removed += 1;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if removed == 0 {
        ui::hint("no shims to remove.");
    }
    let (file, line) = path_line();
    if installed_shims(&shim_dir()).is_empty() && has_line(&file, &line) {
        ui::hint(format!(
            "{} still has the line that `--setup` added; it does no harm. To delete it:  {line}",
            file.display()
        ));
    }
    Ok(())
}

/// Names we have actually written a shim for.
fn installed_shims(dir: &Path) -> Vec<&'static str> {
    SHIMMABLE
        .iter()
        .filter_map(|provider| agent_bin(provider))
        .filter(|bin| dir.join(bin).exists())
        .collect()
}

/// True when the shim directory comes before the real CLI of every shim we installed.
///
/// Only installed shims count: a provider we do not shim may legitimately sit earlier on PATH,
/// and letting it drag the answer to "no" reports a broken setup that works fine. Per-session
/// wrappers under the temp directory are ignored for the same reason — one intercepts the name
/// first, but it re-launches the agent and so still arrives here.
fn path_has_precedence(dir: &Path) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let entries: Vec<PathBuf> = std::env::split_paths(&path).collect();
    let Some(shim_at) = entries.iter().position(|entry| same_dir(entry, dir)) else {
        return false;
    };
    installed_shims(dir).into_iter().all(|bin| {
        match entries.iter().position(|entry| {
            !same_dir(entry, dir) && !under_temp_dir(entry) && is_executable(&entry.join(bin))
        }) {
            Some(real_at) => shim_at < real_at,
            None => true,
        }
    })
}

pub fn status() -> anyhow::Result<()> {
    let dir = shim_dir();
    println!("{} {}", ui::heading("shim dir:"), dir.display());
    let on_path = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|entry| same_dir(&entry, &dir)))
        .unwrap_or(false);
    let installed = installed_shims(&dir);
    if installed.is_empty() {
        ui::hint("no shims installed — run `aas shim install`.");
        crate::warn_stale_startup_files();
        return Ok(());
    }
    if !on_path {
        ui::warn("not on PATH — installed shims are inert.");
        println!("  export PATH=\"{}:$PATH\"", dir.display());
    } else if path_has_precedence(&dir) {
        ui::success("on PATH, ahead of the real CLIs.");
    } else {
        ui::warn("on PATH but *after* a real CLI — that CLI still wins.");
    }
    // Shown even when this process's PATH is right: an interactive shell reads other files.
    crate::warn_stale_startup_files();

    for bin in installed {
        let body = std::fs::read_to_string(dir.join(bin))?;
        if let Some(real) = recorded_binary(&body) {
            println!("  {bin:<8} → {} (pinned)", real.display());
            if !is_executable(&real) {
                ui::warn(format!(
                    "{bin}: pinned CLI is missing or not executable; reinstall the shim."
                ));
            }
            warn_alternatives(bin, &real);
        } else {
            ui::warn(format!(
                "{bin}: cannot read pinned CLI; run `aas shim install {bin}`."
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn pinned_binary_reads_the_shim_and_requires_an_executable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("aas-pin-{}", uuid::Uuid::new_v4()));
        let shims = dir.join("shims");
        std::fs::create_dir_all(&shims).unwrap();
        let real = dir.join("bin").join("codex");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::test_program::settle(&real);

        assert_eq!(pinned_in(&shims, "codex"), None, "no shim, no pin");
        std::fs::write(
            shims.join("codex"),
            format!("#!/bin/sh\n{SHIM_BIN_ENV}={}\n", sh_quote(&real)),
        )
        .unwrap();
        assert_eq!(pinned_in(&shims, "codex"), Some(real.clone()));

        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            pinned_in(&shims, "codex"),
            None,
            "a pin that no longer runs is ignored"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_reads_the_pinned_path_without_evaluating_shell() {
        for real in ["/old/bin/codex", "/space and 'quote/$(touch nope)/codex"] {
            let body = shim_body("codex", Path::new(real), Path::new("/bin/aas"));
            assert_eq!(recorded_binary(&body), Some(PathBuf::from(real)));
        }
        assert_eq!(recorded_binary("AAS_SHIM_BIN=$(command -v codex)"), None);
        assert_eq!(
            recorded_binary("AAS_SHIM_BIN='/bin/codex'; touch nope"),
            None
        );
        let legacy = "if [ -n \"${AAS_SHIM:-}\" ]; then\n  exec '/home/u/.grok/bin/grok' \"$@\"\nfi\nexec '/bin/aas' exec \"$active\" -- \"$@\"\n";
        assert_eq!(
            recorded_binary(legacy),
            Some(PathBuf::from("/home/u/.grok/bin/grok"))
        );
        assert_eq!(
            recorded_binary("exec '/bin/aas' exec \"$active\" -- \"$@\"\n"),
            None
        );
    }

    #[test]
    fn explicit_selection_requires_one_provider() {
        assert!(install(&[], Some(Path::new("/bin/codex")), false).is_err());
        assert!(install(
            &["codex".into(), "claude".into()],
            Some(Path::new("/bin/codex")),
            false
        )
        .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn explicit_selection_preserves_launcher_and_rejects_shims() {
        let dir = std::env::temp_dir().join(format!("aas-shim-{}", uuid::Uuid::new_v4()));
        let shims = dir.join("shims");
        std::fs::create_dir_all(&shims).unwrap();
        let version = dir.join("codex-v1");
        std::fs::write(&version, "#!/bin/sh\nexit 0\n").unwrap();
        let launcher = dir.join("codex");
        std::os::unix::fs::symlink(&version, &launcher).unwrap();
        assert!(explicit_binary(&launcher, "codex", &shims).is_err());
        set_executable(&version).unwrap();
        assert_eq!(
            explicit_binary(&launcher, "codex", &shims).unwrap(),
            launcher
        );
        assert!(explicit_binary(&launcher, "claude", &shims).is_err());
        assert!(explicit_binary(&dir.join("missing/codex"), "codex", &shims).is_err());
        let shim = shims.join("codex");
        std::fs::write(&shim, "#!/bin/sh\nexit 0\n").unwrap();
        set_executable(&shim).unwrap();
        assert!(explicit_binary(&shim, "codex", &shims).is_err());
        std::fs::remove_file(&launcher).unwrap();
        std::os::unix::fs::symlink(&shim, &launcher).unwrap();
        assert!(explicit_binary(&launcher, "codex", &shims).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn selected_binary_is_used_for_every_shim_route() {
        let dir = std::env::temp_dir().join(format!("aas shim ' {}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("codex");
        std::fs::write(&real, "#!/bin/sh\nprintf '%s\\n' selected \"$@\"\n").unwrap();
        set_executable(&real).unwrap();
        crate::test_program::settle(&real);
        let aas = dir.join("aas");
        std::fs::write(&aas, "#!/bin/sh\nif [ \"$1\" = active ]; then\n  test -n \"${TEST_ACTIVE:-}\" || exit 1\n  echo test-account\nelse\n  shift 3\n  exec \"$AAS_SHIM_BIN\" \"$@\"\nfi\n").unwrap();
        set_executable(&aas).unwrap();
        crate::test_program::settle(&aas);
        let shim = dir.join("shim");
        std::fs::write(&shim, shim_body("codex", &real, &aas)).unwrap();
        for route in [
            None,
            Some("AAS_SHIM"),
            Some("CODEX_HOME"),
            Some("TEST_ACTIVE"),
        ] {
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.env_clear()
                .arg(&shim)
                .args(["--version", "argument with spaces", "'literal'"]);
            if let Some(key) = route {
                cmd.env(key, "1");
            }
            let output = cmd.output().unwrap();
            assert!(output.status.success(), "route {route:?}: {output:?}");
            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                "selected\n--version\nargument with spaces\n'literal'\n"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_agy_that_aas_started_is_not_rerouted() {
        let dir = std::env::temp_dir().join(format!("aas-agy-shim-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("agy");
        std::fs::write(&real, "#!/bin/sh\necho real\n").unwrap();
        set_executable(&real).unwrap();
        crate::test_program::settle(&real);
        let aas = dir.join("aas");
        std::fs::write(
            &aas,
            "#!/bin/sh\nif [ \"$1\" = active ]; then echo other; else echo rerouted; fi\n",
        )
        .unwrap();
        set_executable(&aas).unwrap();
        crate::test_program::settle(&aas);
        let shim = dir.join("shim");
        std::fs::write(&shim, shim_body("agy", &real, &aas)).unwrap();
        let run = |real_home: Option<&str>| {
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.env_clear().env("HOME", &dir).arg(&shim);
            if let Some(home) = real_home {
                cmd.env("AAS_REAL_HOME", home);
            }
            String::from_utf8(cmd.output().unwrap().stdout).unwrap()
        };
        assert_eq!(run(None), "rerouted\n");
        assert_eq!(run(Some("/home/u")), "real\n");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn body_hands_the_resolved_binary_to_exec() {
        let body = shim_body(
            "codex",
            Path::new("/opt/bin/codex"),
            Path::new("/usr/local/bin/aas"),
        );
        assert!(body.contains("AAS_SHIM_BIN='/opt/bin/codex'\nexport AAS_SHIM_BIN\n"));
        // The guard is dropped on the way to the real CLI: exported into it, every shell and
        // tmux server it starts would inherit it and skip routing from then on.
        assert!(body.contains("if [ -n \"${AAS_SHIM:-}\" ]; then\n  unset AAS_SHIM\n  exec "));
        // Set after every fall-through exec, so only the `aas exec` hand-off sees it.
        let handoff = body.find("AAS_SHIM_BIN=").unwrap();
        assert!(handoff > body.rfind("exec '/opt/bin/codex' \"$@\"").unwrap());
        assert!(handoff < body.find("exec '/usr/local/bin/aas' exec").unwrap());
    }

    #[test]
    fn per_session_wrappers_are_not_mistaken_for_an_installation() {
        let wrapper = std::env::temp_dir().join("aas-shim-test-wrapper");
        std::fs::create_dir_all(&wrapper).unwrap();
        assert!(under_temp_dir(&wrapper));
        assert!(!under_temp_dir(Path::new("/usr/local/bin")));
        let _ = std::fs::remove_dir_all(&wrapper);
    }
}
