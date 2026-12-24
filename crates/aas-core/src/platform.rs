//! Path roots and provider-home resolution.
//!
//! The config base is `dirs::config_dir()`: win `%APPDATA%`, macOS `~/Library/Application
//! Support`, linux `$XDG_CONFIG_HOME | ~/.config`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Set by `aas exec` for an agent whose profile home replaces `HOME` itself (agy), naming the
/// user's real home directory.
///
/// Everything started inside such an agent — a shell, `aas` again — inherits the profile as
/// `HOME`, and would otherwise take it for the user's home: resolve the aas state directory, the
/// agent's system install and every other home-relative path inside one account's profile.
pub const REAL_HOME_ENV: &str = "AAS_REAL_HOME";

/// The variable agy resolves its home from. agy keeps everything under `~/.gemini` and offers no
/// variable to move it, so a profile home is handed to it as the home directory itself.
#[cfg(not(windows))]
pub const AGY_HOME_ENV: &str = "HOME";
#[cfg(windows)]
pub const AGY_HOME_ENV: &str = "USERPROFILE";

pub fn home_dir() -> PathBuf {
    if let Some(real) = std::env::var_os(REAL_HOME_ENV)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
    {
        return real;
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// Resolve a native agent command. Windows' implicit process lookup adds .exe,
/// so package-manager launchers ending in .cmd need an explicit path.
pub fn native_agent_program(bin: &str) -> PathBuf {
    #[cfg(windows)]
    if let Some(path) = std::env::var_os("PATH") {
        let native = format!("{bin}.exe");
        let launcher = format!("{bin}.cmd");
        let program = std::env::split_paths(&path)
            .filter(|dir| dir.is_absolute())
            .flat_map(|dir| [dir.join(&native), dir.join(&launcher)])
            .find(|candidate| candidate.is_file());
        if let Some(program) = program {
            return program;
        }
    }
    PathBuf::from(bin)
}

/// Expand a leading `~/` or `~\` to the home directory.
pub fn expand_home(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        home_dir().join(rest)
    } else {
        PathBuf::from(p)
    }
}

pub fn config_base_dir() -> PathBuf {
    // Inside an agy session `$HOME` is one account's profile, and the platform lookup below reads
    // `$HOME`: start from the real home instead of trusting the profile to link it back.
    #[cfg(unix)]
    if let Some(real) = std::env::var_os(REAL_HOME_ENV)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
    {
        #[cfg(target_os = "macos")]
        return real.join("Library/Application Support");
        #[cfg(not(target_os = "macos"))]
        return std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(|| real.join(".config"));
    }
    dirs::config_dir().unwrap_or_else(|| home_dir().join(".config"))
}

/// The directory name aas keeps its state under, inside the platform config base.
pub const CONFIG_DIR_NAME: &str = "aas";

/// The directory name used before aas had its own; [`crate::migrate`] moves it to
/// [`CONFIG_DIR_NAME`].
pub const LEGACY_CONFIG_DIR_NAME: &str = "asx";

fn config_dir_override() -> Option<PathBuf> {
    std::env::var("AAS_CONFIG_DIR")
        .ok()
        .filter(|d| !d.is_empty())
        .map(|d| expand_home(&d))
}

/// The aas state directory: `AAS_CONFIG_DIR`, else `<base>/aas`.
///
/// Until [`crate::migrate::ensure_config_dir`] has moved an older `<base>/asx` into place, that
/// directory is returned instead, so a run that could not migrate still sees its accounts rather
/// than an empty store.
pub fn config_dir() -> PathBuf {
    if let Some(dir) = config_dir_override() {
        return dir;
    }
    let dir = config_base_dir().join(CONFIG_DIR_NAME);
    if !dir.exists() {
        if let Some(legacy) = legacy_config_dir().filter(|legacy| legacy.is_dir()) {
            return legacy;
        }
    }
    dir
}

/// Where state lived before it moved to [`config_dir`]. `None` when `AAS_CONFIG_DIR` picks the
/// directory explicitly, since nothing was ever kept in the default location then.
pub fn legacy_config_dir() -> Option<PathBuf> {
    if config_dir_override().is_some() {
        return None;
    }
    Some(config_base_dir().join(LEGACY_CONFIG_DIR_NAME))
}

pub fn accounts_path() -> PathBuf {
    config_dir().join("accounts.json")
}

pub fn active_path() -> PathBuf {
    config_dir().join(".active.json")
}

pub fn profiles_dir() -> PathBuf {
    config_dir().join("profiles")
}

fn home_dot_dir(name: &str) -> PathBuf {
    home_dir().join(format!(".{name}"))
}

/// Provider homes this process picked for itself, keyed by the variable that names them.
///
/// `aas login` signs in *into* a profile home and then reads the fresh credential back out of
/// it, so that read has to resolve to the profile and not to the system install. An override
/// records the choice this process made, which an inherited variable cannot express.
fn home_overrides() -> &'static Mutex<HashMap<String, PathBuf>> {
    static OVERRIDES: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();
    OVERRIDES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_overrides() -> std::sync::MutexGuard<'static, HashMap<String, PathBuf>> {
    home_overrides()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Resolve `var` to `dir` for the rest of this process, until [`clear_home_override`].
pub fn set_home_override(var: &str, dir: &Path) {
    lock_overrides().insert(var.to_string(), dir.to_path_buf());
}

pub fn clear_home_override(var: &str) {
    lock_overrides().remove(var);
}

/// True when `dir` sits inside aas's own profiles root.
///
/// `aas exec` points the agent at a profile home through the provider's home variable, so every
/// shell opened inside that agent inherits it — and a tmux server started there copies it into
/// the global environment of every shell it will ever spawn. The value then comes back to the
/// next `aas` run describing a directory aas chose, never the user's native install, so
/// resolving a provider's system home has to look past it.
pub fn is_managed_home(dir: &Path) -> bool {
    let profiles = profiles_dir();
    if dir.starts_with(&profiles) {
        return true;
    }
    match (dir.canonicalize(), profiles.canonicalize()) {
        (Ok(dir), Ok(profiles)) => dir.starts_with(profiles),
        _ => false,
    }
}

/// True when the inherited `var` names a profile home aas handed out, not one the caller chose.
pub fn inherits_managed_home(var: &str) -> bool {
    std::env::var(var)
        .ok()
        .filter(|raw| !raw.is_empty())
        .is_some_and(|raw| is_managed_home(&expand_home(&raw)))
}

/// The home named for `var` by this process's override or the caller's own environment.
/// `None` means the provider's default applies — including when the variable only carries a
/// profile home aas itself handed out.
fn chosen_home(var: &str) -> Option<PathBuf> {
    if let Some(dir) = lock_overrides().get(var) {
        return Some(dir.clone());
    }
    let raw = std::env::var(var).ok().filter(|v| !v.is_empty())?;
    let dir = expand_home(&raw);
    (!is_managed_home(&dir)).then_some(dir)
}

fn env_home_or(var: &str, dot: &str) -> PathBuf {
    chosen_home(var).unwrap_or_else(|| home_dot_dir(dot))
}

pub fn claude_config_dir() -> PathBuf {
    env_home_or("CLAUDE_CONFIG_DIR", "claude")
}

/// `CLAUDE_CONFIG_DIR` as the Claude install actually sees it. `Some` means the Keychain service
/// is scoped to that directory; `None` means the plain, unscoped service.
pub fn claude_scoped_config_dir() -> Option<PathBuf> {
    chosen_home("CLAUDE_CONFIG_DIR")
}

pub fn claude_credentials_path() -> PathBuf {
    claude_config_dir().join(".credentials.json")
}

pub fn codex_home() -> PathBuf {
    env_home_or("CODEX_HOME", "codex")
}

pub fn codex_auth_path() -> PathBuf {
    codex_home().join("auth.json")
}

pub fn grok_home() -> PathBuf {
    env_home_or("GROK_HOME", "grok")
}

pub fn grok_auth_path() -> PathBuf {
    grok_home().join("auth.json")
}

/// Pi coding agent config root. Unlike the other agents this is `~/.pi/agent`, not `~/.pi`.
pub fn pi_agent_dir() -> PathBuf {
    chosen_home("PI_CODING_AGENT_DIR").unwrap_or_else(|| home_dot_dir("pi").join("agent"))
}

pub fn pi_auth_path() -> PathBuf {
    pi_agent_dir().join("auth.json")
}

/// The home directory the Antigravity CLI (`agy`) reads `.gemini` from: an override set while
/// `aas login` reads a fresh sign-in back out of a profile, else the user's home.
pub fn agy_home() -> PathBuf {
    if let Some(dir) = lock_overrides().get(AGY_HOME_ENV) {
        return dir.clone();
    }
    home_dir()
}

pub fn agy_token_path() -> PathBuf {
    agy_home().join(crate::naming::AGY_TOKEN_FILE)
}

/// Installed Grok CLI version used by the cloud proxy's client-identification headers.
pub fn grok_version() -> String {
    std::fs::read_to_string(grok_home().join("version.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|value| {
            value
                .get("version")
                .or_else(|| value.get("stable_version"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(String::from)
        })
        .unwrap_or_else(|| "0.2.77".to_string())
}

/// The provider's system (native) home dir: `~/.claude` / `~/.codex` / `~/.grok`.
pub fn system_home_for(provider: &str) -> Option<PathBuf> {
    match crate::naming::normalize_provider_key(provider).as_str() {
        "claude" => Some(claude_config_dir()),
        "codex" => Some(codex_home()),
        "grok" => Some(grok_home()),
        "pi" => Some(pi_agent_dir()),
        "agy" => Some(agy_home()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_home_replaces_tilde() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(expand_home("~/x/y"), home_dir().join("x/y"));
        assert_eq!(expand_home("/abs/path"), PathBuf::from("/abs/path"));
    }

    #[test]
    fn config_dir_env_override() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        std::env::set_var("AAS_CONFIG_DIR", "/tmp/aas-test-cfg");
        assert_eq!(config_dir(), PathBuf::from("/tmp/aas-test-cfg"));
        std::env::remove_var("AAS_CONFIG_DIR");
    }

    #[test]
    fn inherited_profile_home_is_not_the_system_home() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        std::env::set_var("AAS_CONFIG_DIR", "/tmp/aas-test-managed-home");
        let profile = profiles_dir().join("claude-someone_claude");

        // What `aas exec` exported for an earlier launch, inherited through a shell or a tmux
        // server started inside it: a profile aas chose, not the user's install.
        std::env::set_var("CLAUDE_CONFIG_DIR", &profile);
        assert!(is_managed_home(&profile));
        assert!(inherits_managed_home("CLAUDE_CONFIG_DIR"));
        assert_eq!(claude_config_dir(), home_dir().join(".claude"));
        assert_eq!(claude_scoped_config_dir(), None);
        assert_eq!(system_home_for("claude"), Some(home_dir().join(".claude")));

        // A home the caller picked for themselves still decides where the install lives.
        std::env::set_var("CLAUDE_CONFIG_DIR", "/tmp/my-own-claude");
        assert!(!inherits_managed_home("CLAUDE_CONFIG_DIR"));
        assert_eq!(claude_config_dir(), PathBuf::from("/tmp/my-own-claude"));
        assert_eq!(
            claude_scoped_config_dir(),
            Some(PathBuf::from("/tmp/my-own-claude"))
        );

        // An override is this process's own decision (`aas login`), profile home or not.
        set_home_override("CLAUDE_CONFIG_DIR", &profile);
        assert_eq!(claude_config_dir(), profile);
        assert_eq!(claude_scoped_config_dir(), Some(profile));
        clear_home_override("CLAUDE_CONFIG_DIR");

        std::env::remove_var("CLAUDE_CONFIG_DIR");
        std::env::remove_var("AAS_CONFIG_DIR");
    }

    #[test]
    fn real_home_wins_over_a_profile_home_inherited_as_home() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let real = home_dir();
        let chosen = std::env::temp_dir().join("aas-real-home");
        std::env::set_var(REAL_HOME_ENV, &chosen);
        assert_eq!(home_dir(), chosen);
        assert_eq!(agy_home(), chosen);
        assert_eq!(agy_token_path(), chosen.join(crate::naming::AGY_TOKEN_FILE));
        #[cfg(target_os = "macos")]
        assert_eq!(
            config_base_dir(),
            chosen.join("Library/Application Support")
        );
        // A relative value is not a home anyone chose.
        std::env::set_var(REAL_HOME_ENV, "relative");
        assert_eq!(home_dir(), real);
        std::env::remove_var(REAL_HOME_ENV);

        let stage = std::env::temp_dir().join("aas-login-stage");
        set_home_override(AGY_HOME_ENV, &stage);
        assert_eq!(agy_home(), stage);
        clear_home_override(AGY_HOME_ENV);
        assert_eq!(agy_home(), real);
    }

    #[test]
    fn pi_defaults_to_nested_agent_dir() {
        // Another test points the home at a temporary directory while it holds this lock.
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        std::env::remove_var("PI_CODING_AGENT_DIR");
        assert_eq!(pi_agent_dir(), home_dir().join(".pi/agent"));
    }
}
