//! Sharing categories, share-flag resolution, and description. Mirrors asx
//! `storage/shared-state.ts` (the symlink materialization itself lands in P3 / exec).

use crate::naming::normalize_provider_key;

pub const SHARE_CATEGORIES: &[&str] = &["sessions", "skills", "agents", "hooks", "settings"];

/// A shared filesystem entry symlinked from the provider system home into a profile home.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SharedEntry {
    pub name: &'static str,
    pub is_dir: bool,
    pub category: &'static str,
}

const fn dir(name: &'static str, category: &'static str) -> SharedEntry {
    SharedEntry {
        name,
        is_dir: true,
        category,
    }
}
const fn file(name: &'static str, category: &'static str) -> SharedEntry {
    SharedEntry {
        name,
        is_dir: false,
        category,
    }
}

/// Provider configs rewritten for cross-provider runs; never symlink them from the system home.
pub const INJECTED_WHEN_CROSS: &[&str] = &["config.toml", "models.json", "settings.json"];

/// asx `SHARED[providerKey]`.
pub fn shared_entries(provider: &str) -> &'static [SharedEntry] {
    match normalize_provider_key(provider).as_str() {
        "claude" => &CLAUDE,
        "codex" => &CODEX,
        "grok" => &GROK,
        "pi" => &PI,
        "agy" => &AGY,
        _ => &[],
    }
}

static CLAUDE: [SharedEntry; 14] = [
    dir("projects", "sessions"),
    dir("sessions", "sessions"),
    dir("shell-snapshots", "sessions"),
    dir("file-history", "sessions"),
    dir("plans", "sessions"),
    dir("tasks", "sessions"),
    dir("todos", "sessions"),
    file("history.jsonl", "sessions"),
    dir("skills", "skills"),
    dir("agents", "agents"),
    dir("hooks", "hooks"),
    dir("plugins", "settings"),
    file("settings.json", "settings"),
    file("CLAUDE.md", "settings"),
];

static CODEX: [SharedEntry; 9] = [
    dir("sessions", "sessions"),
    dir("archived_sessions", "sessions"),
    file("history.jsonl", "sessions"),
    file("session_index.jsonl", "sessions"),
    dir("skills", "skills"),
    dir("rules", "settings"),
    dir("plugins", "settings"),
    file("AGENTS.md", "settings"),
    // config.toml is in `settings`, but skipped on cross-provider runs (the proxy injects its own).
    file("config.toml", "settings"),
];

static GROK: [SharedEntry; 6] = [
    dir("sessions", "sessions"),
    dir("projects", "sessions"),
    file("active_sessions.json", "sessions"),
    dir("skills", "skills"),
    dir("completions", "settings"),
    file("config.toml", "settings"),
];

static PI: [SharedEntry; 7] = [
    dir("sessions", "sessions"),
    dir("skills", "skills"),
    dir("extensions", "settings"),
    dir("prompt-templates", "settings"),
    dir("themes", "settings"),
    file("AGENTS.md", "settings"),
    file("settings.json", "settings"),
];

/// agy's system home is the user's home itself (see [`crate::platform::agy_home`]), so its entries
/// are paths below `.gemini` rather than names directly inside the home.
static AGY: [SharedEntry; 9] = [
    dir(".gemini/antigravity-cli/conversations", "sessions"),
    file(
        ".gemini/antigravity-cli/conversation_summaries.db",
        "sessions",
    ),
    dir(".gemini/antigravity/brain", "sessions"),
    dir(".gemini/antigravity-cli/skills", "skills"),
    dir(".gemini/config", "settings"),
    file(".gemini/antigravity-cli/settings.json", "settings"),
    file(".gemini/antigravity-cli/hooks.json", "settings"),
    file(".gemini/GEMINI.md", "settings"),
    file(".gemini/AGENTS.md", "settings"),
];

/// Categories a provider actually supports, ordered by SHARE_CATEGORIES. asx
/// `supportedShareCategories`.
pub fn supported_share_categories(provider: &str) -> Vec<&'static str> {
    let entries = shared_entries(provider);
    SHARE_CATEGORIES
        .iter()
        .copied()
        .filter(|cat| entries.iter().any(|e| e.category == *cat))
        .collect()
}

#[derive(Default, Clone, Debug)]
pub struct ShareOpts {
    pub isolated: bool,
    pub shared: bool,
    pub share: Option<String>,
    pub isolate: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ShareSelection {
    pub provided: bool,
    /// None = share all; Some([]) = fully isolated; Some(subset) = those categories.
    pub value: Option<Vec<String>>,
}

#[derive(Debug, thiserror::Error)]
pub enum ShareError {
    #[error("Use only one of --isolated / --shared / --share / --isolate.")]
    Multiple,
    #[error("Unknown share category: {0}")]
    Unknown(String),
    #[error("Category not supported by provider {provider}: {category}")]
    Unsupported { provider: String, category: String },
}

fn parse_categories(csv: &str) -> Result<Vec<String>, ShareError> {
    let mut out = Vec::new();
    for part in csv.split(',') {
        let c = part.trim().to_lowercase();
        if c.is_empty() {
            continue;
        }
        if !SHARE_CATEGORIES.contains(&c.as_str()) {
            return Err(ShareError::Unknown(c));
        }
        if !out.contains(&c) {
            out.push(c);
        }
    }
    Ok(out)
}

fn parse_categories_for_provider(csv: &str, provider: &str) -> Result<Vec<String>, ShareError> {
    let cats = parse_categories(csv)?;
    let supported = supported_share_categories(provider);
    for c in &cats {
        if !supported.contains(&c.as_str()) {
            return Err(ShareError::Unsupported {
                provider: provider.into(),
                category: c.clone(),
            });
        }
    }
    Ok(cats)
}

/// asx `resolveShareSelection`.
pub fn resolve_share_selection(
    opts: &ShareOpts,
    provider: Option<&str>,
) -> Result<ShareSelection, ShareError> {
    let count = [
        opts.isolated,
        opts.shared,
        opts.share.is_some(),
        opts.isolate.is_some(),
    ]
    .iter()
    .filter(|b| **b)
    .count();
    if count == 0 {
        return Ok(ShareSelection {
            provided: false,
            value: None,
        });
    }
    if count > 1 {
        return Err(ShareError::Multiple);
    }
    if opts.isolated {
        return Ok(ShareSelection {
            provided: true,
            value: Some(vec![]),
        });
    }
    if opts.shared {
        return Ok(ShareSelection {
            provided: true,
            value: None,
        });
    }
    if let Some(csv) = &opts.share {
        let v = match provider {
            Some(p) => parse_categories_for_provider(csv, p)?,
            None => parse_categories(csv)?,
        };
        return Ok(ShareSelection {
            provided: true,
            value: Some(v),
        });
    }
    // isolate
    let csv = opts.isolate.as_deref().unwrap();
    let exclude = match provider {
        Some(p) => parse_categories_for_provider(csv, p)?,
        None => parse_categories(csv)?,
    };
    let base: Vec<String> = match provider {
        Some(p) => supported_share_categories(p)
            .iter()
            .map(|s| s.to_string())
            .collect(),
        None => SHARE_CATEGORIES.iter().map(|s| s.to_string()).collect(),
    };
    let value: Vec<String> = base.into_iter().filter(|c| !exclude.contains(c)).collect();
    Ok(ShareSelection {
        provided: true,
        value: Some(value),
    })
}

/// asx `describeShare`.
pub fn describe_share(share: Option<&[String]>, provider: Option<&str>) -> String {
    let categories: Vec<&str> = match provider {
        Some(p) => supported_share_categories(p),
        None => SHARE_CATEGORIES.to_vec(),
    };
    let Some(share) = share else {
        return format!("shared: {}", categories.join(", "));
    };
    let shared: Vec<&str> = categories
        .iter()
        .copied()
        .filter(|c| share.iter().any(|s| s == c))
        .collect();
    let isolated: Vec<&str> = categories
        .iter()
        .copied()
        .filter(|c| !share.iter().any(|s| s == c))
        .collect();
    if shared.is_empty() {
        return format!("isolated: {}", categories.join(", "));
    }
    let mut out = format!("shared: {}", shared.join(", "));
    if !isolated.is_empty() {
        out.push_str(&format!(" (isolated: {})", isolated.join(", ")));
    }
    out
}

/// Create `link` as a link to `target`: a symlink, or for a directory on Windows a junction, which
/// needs no privilege. Rust reports a junction as a symlink too.
#[cfg(unix)]
pub(crate) fn make_link(target: &std::path::Path, link: &std::path::Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
pub(crate) fn make_link(target: &std::path::Path, link: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    let target = std::path::absolute(target)?;
    if !target.is_dir() {
        return symlink_file(&target, link);
    }
    junction::create(&target, link).or_else(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            return Err(error); // removing it could remove the link another session just made
        }
        // It can leave the empty directory it starts from; one with anything in it stays.
        let _ = std::fs::remove_dir(link);
        // A junction cannot lead to another computer.
        symlink_dir(&target, link)
    })
}

/// Remove a link and nothing it leads to.
#[cfg(unix)]
fn remove_link(link: &std::path::Path) -> std::io::Result<()> {
    std::fs::remove_file(link)
}

#[cfg(windows)]
fn remove_link(link: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    if std::fs::symlink_metadata(link)?.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
        std::fs::remove_dir(link)
    } else {
        std::fs::remove_file(link)
    }
}

/// Entries that profiles on Windows keep to themselves: agy's sessions are partly in an SQLite
/// database, which must not be open under two names, and Grok's list of running sessions changes
/// too often for two copies to be joined.
fn is_shareable(provider: &str, name: &str) -> bool {
    !cfg!(windows) || (normalize_provider_key(provider) != "agy" && name != "active_sessions.json")
}

/// asx `linkSharedState`: link shared state from the provider system home into `home`.
/// `categories = None` shares every category; `Some([])` shares nothing; `Some(subset)` those.
/// Best-effort — individual link failures are ignored. Mirrors shared-state.ts:118-148.
/// Files need more on Windows; see [`crate::shared_file`].
#[cfg(any(unix, windows))]
pub fn link_shared_state(
    provider: &str,
    home: &std::path::Path,
    is_cross: bool,
    categories: Option<&[String]>,
) {
    let Some(base) = crate::platform::system_home_for(provider) else {
        return;
    };
    // Never self-link (system profile pointing at its own home).
    let canon = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if canon(&base) == canon(home) {
        return;
    }

    // Making a junction takes two steps; another session must not take the first for a folder.
    #[cfg(windows)]
    let _lock = crate::keyed_lock::acquire_in_within(
        &crate::platform::config_dir(),
        "share-home",
        &home.to_string_lossy(),
        std::time::Duration::from_secs(5),
    );

    for entry in shared_entries(provider) {
        if !is_shareable(provider, entry.name) {
            continue;
        }
        let target = base.join(entry.name);
        let link = home.join(entry.name);
        let selected = categories.is_none_or(|cats| cats.iter().any(|c| c == entry.category));
        if !selected || (is_cross && INJECTED_WHEN_CROSS.contains(&entry.name)) {
            // Opted out (or rewritten for cross runs): drop the link an earlier, wider sharing
            // left, so the setting takes effect instead of the profile still reading through it.
            unlink_shared_entry(provider, &target, &link);
            #[cfg(windows)]
            if !entry.is_dir {
                let _ = crate::shared_file::unshare(&target, &link);
            }
            continue;
        }

        if entry.is_dir {
            if !target.exists() {
                let _ = std::fs::create_dir_all(&target);
            }
        } else if !target.exists() {
            // Don't fabricate empty shared files.
            continue;
        }

        if entry.name == "skills" && normalize_provider_key(provider) == "codex" {
            link_codex_skills(&target, &link);
            continue;
        }

        #[cfg(windows)]
        if !entry.is_dir {
            let _ = crate::shared_file::share(&target, &link, true);
            continue;
        }

        match std::fs::symlink_metadata(&link) {
            Ok(meta) if meta.file_type().is_symlink() && !link.exists() => {
                let _ = remove_link(&link); // replace stale symlink
            }
            // Up to 0.2.14 aas shared nothing on Windows, so agents made these in every profile.
            // `remove_dir` leaves one with anything in it alone.
            Ok(meta) if cfg!(windows) && meta.is_dir() && std::fs::remove_dir(&link).is_ok() => {}
            Ok(_) => continue, // preserve existing data and working links
            Err(_) => {}
        }
        // Entries may sit below the home (agy's `.gemini/...`), so their parent can be missing.
        if let Some(parent) = link.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = make_link(&target, &link);
    }
}

/// Whether `home` has a shared file that a session changed and that [`link_shared_state`] did not
/// bring to the system home. Only a hard link, as on Windows, can get there.
pub fn has_unshared_changes(provider: &str, home: &std::path::Path) -> bool {
    #[cfg(windows)]
    {
        let kept = std::fs::read_dir(home).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains(crate::shared_file::KEPT)
            })
        });
        kept || crate::platform::system_home_for(provider).is_some_and(|base| {
            shared_entries(provider)
                .iter()
                .filter(|entry| !entry.is_dir)
                .any(|entry| {
                    crate::shared_file::is_changed(&base.join(entry.name), &home.join(entry.name))
                })
        })
    }
    #[cfg(not(windows))]
    {
        let _ = (provider, home);
        false
    }
}

/// Entries that `categories` shares but `home` has its own of, from before they were shared.
pub fn kept_entries(
    provider: &str,
    home: &std::path::Path,
    categories: Option<&[String]>,
) -> Vec<&'static str> {
    let Some(base) = crate::platform::system_home_for(provider) else {
        return Vec::new();
    };
    shared_entries(provider)
        .iter()
        .filter(|entry| is_shareable(provider, entry.name))
        .filter(|entry| categories.is_none_or(|cats| cats.iter().any(|c| c == entry.category)))
        // Codex's `skills` is a real directory with links in it.
        .filter(|entry| entry.name != "skills" || normalize_provider_key(provider) != "codex")
        .filter(|entry| {
            let own = home.join(entry.name);
            std::fs::symlink_metadata(&own).is_ok_and(|meta| !meta.file_type().is_symlink())
                && base.join(entry.name).exists()
                && !same_file::is_same_file(base.join(entry.name), &own).unwrap_or(false)
        })
        .map(|entry| entry.name)
        .collect()
}

/// Paths below the user's home that an agy profile keeps for itself. Everything else in the home
/// is linked into the profile by [`link_home_overlay`].
///
/// - `.gemini` holds agy's credential, caches and state; [`AGY`] shares the parts worth sharing.
/// - agy's application data directory holds the scope its keyring entries are filed under, so a
///   profile that shared it would share the system keyring credential too.
///
/// The login keychain (`Library/Keychains`) is linked like the rest of the home: aas starts agy
/// with its keychain storage turned off, so the keychain stays usable for everything else run
/// inside an agy session (`gh`, git's `osxkeychain` helper), and macOS has a keychain to offer
/// when something asks for one.
#[cfg(unix)]
const AGY_PRIVATE: &[&str] = &[
    ".gemini",
    "Library/Application Support/antigravity",
    ".config/antigravity",
];

/// Make a profile home that stands in for `$HOME` (agy) look like the user's home.
///
/// agy offers no variable that moves its state, so `aas exec` hands it the profile as its home
/// directory. Everything agy starts — a shell, git, ssh, gh, a package manager — inherits that
/// home and would find no `.gitconfig`, no `.ssh`, no credentials. Each entry of the real home
/// is therefore linked into the profile, except agy's own state (`AGY_PRIVATE`); a directory
/// that contains private state is recreated and mirrored entry by entry instead.
///
/// Links are refreshed on every launch: an entry that appeared in the home since is linked, one
/// that disappeared loses its dangling link, and anything the profile created for itself stays.
#[cfg(unix)]
pub fn link_home_overlay(provider: &str, home: &std::path::Path) {
    if normalize_provider_key(provider) != "agy" {
        return;
    }
    let real = crate::platform::home_dir();
    let canon = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if canon(&real) == canon(home) {
        return;
    }
    mirror_home_dir(&real, home, std::path::Path::new(""));
}

#[cfg(not(unix))]
pub fn link_home_overlay(_provider: &str, _home: &std::path::Path) {}

#[cfg(unix)]
fn mirror_home_dir(real: &std::path::Path, home: &std::path::Path, rel: &std::path::Path) {
    use std::os::unix::fs::symlink;

    let source = real.join(rel);
    let here = home.join(rel);
    // Drop links to entries the home no longer has.
    if let Ok(entries) = std::fs::read_dir(&here) {
        for entry in entries.flatten() {
            let path = entry.path();
            let ours =
                std::fs::read_link(&path).is_ok_and(|to| to == source.join(entry.file_name()));
            if ours && !path.exists() {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    let Ok(entries) = std::fs::read_dir(&source) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let rel_path = rel.join(&name);
        let Some(rel_str) = rel_path.to_str() else {
            continue;
        };
        let target = entry.path();
        let link = here.join(&name);
        if AGY_PRIVATE.contains(&rel_str) {
            // A profile laid out before this entry became private still links it.
            if std::fs::read_link(&link).is_ok_and(|to| to == target) {
                let _ = std::fs::remove_file(&link);
            }
            continue;
        }
        let holds_private = AGY_PRIVATE
            .iter()
            .any(|private| std::path::Path::new(private).starts_with(&rel_path));
        if holds_private {
            if !target.is_dir() {
                continue;
            }
            // An older link to the whole directory would share the private entry inside it.
            if std::fs::read_link(&link).is_ok_and(|to| to == target) {
                let _ = std::fs::remove_file(&link);
            }
            if std::fs::create_dir_all(&link).is_ok() {
                mirror_home_dir(real, home, &rel_path);
            }
            continue;
        }
        match std::fs::symlink_metadata(&link) {
            Ok(meta) if meta.file_type().is_symlink() && !link.exists() => {
                let _ = std::fs::remove_file(&link);
            }
            // While aas 0.2.9 kept the keychains out, macOS made an empty `Library/Keychains`
            // in their place when asked for a keychain it could not find; it gives way to the
            // link. `remove_dir` leaves one with anything in it alone.
            Ok(meta)
                if rel_str == "Library/Keychains"
                    && meta.is_dir()
                    && std::fs::remove_dir(&link).is_ok() => {}
            Ok(_) => continue, // the profile's own entry, or a working link
            Err(_) => {}
        }
        let _ = std::fs::create_dir_all(&here);
        let _ = symlink(&target, &link);
    }
}

/// Whether the link points to the named entry in the provider's system home.
#[cfg(any(unix, windows))]
fn links_to(link: &std::path::Path, target: &std::path::Path) -> bool {
    let Ok(to) = std::fs::read_link(link) else {
        return false;
    };
    if to == target {
        return true;
    }
    let to = if to.is_absolute() {
        to
    } else {
        link.with_file_name(to)
    };
    // Resolve aliased parent paths without following the provider's entry itself.
    if to.file_name() != target.file_name() {
        return false;
    }
    let canonical_parent = |path: &std::path::Path| path.parent()?.canonicalize().ok();
    matches!(
        (canonical_parent(&to), canonical_parent(target)),
        (Some(a), Some(b)) if a == b
    )
}

/// Undo [`link_shared_state`] for one entry no longer shared: remove the link to the system
/// home, and for Codex `skills` the per-skill links inside the profile's own directory, keeping
/// its `.system`, real skills and links that point anywhere else.
#[cfg(any(unix, windows))]
fn unlink_shared_entry(provider: &str, target: &std::path::Path, link: &std::path::Path) {
    if links_to(link, target) {
        let _ = remove_link(link);
        return;
    }
    if !(link.ends_with("skills") && normalize_provider_key(provider) == "codex") {
        return;
    }
    let is_real_dir = std::fs::symlink_metadata(link).is_ok_and(|m| m.is_dir());
    if !is_real_dir {
        return;
    }
    let Ok(entries) = std::fs::read_dir(link) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name == CODEX_SYSTEM_SKILLS {
            continue;
        }
        let here = entry.path();
        if links_to(&here, &target.join(&name)) {
            let _ = remove_link(&here);
        }
    }
}

/// The directory under `skills` that Codex owns: it writes the skills bundled into the binary
/// there, with a marker naming the bundle, on every start.
pub const CODEX_SYSTEM_SKILLS: &str = ".system";

/// Share a Codex profile's skills entry by entry, keeping [`CODEX_SYSTEM_SKILLS`] per profile.
///
/// Linking the whole `skills` directory made every profile — and the system home, which the
/// Codex desktop app and its daemon use — write the same `.system`. Two Codex builds bundle
/// different skills, so each found the other's marker on start, deleted the directory and wrote
/// its own, invalidating the skills cache of every session sharing it. A profile now gets its
/// own `.system`; only the user's skills are shared.
///
/// - A `skills` link left by an older aas becomes a real directory.
/// - Every system skill gets a link here; links to skills that were removed are dropped.
/// - A skill installed from inside the profile (a real entry the system home lacks) moves to
///   the system home and is linked back, so it reaches every profile as before. One the system
///   home also has stays here, private to the profile.
#[cfg(any(unix, windows))]
fn link_codex_skills(target: &std::path::Path, link: &std::path::Path) {
    match std::fs::symlink_metadata(link) {
        Ok(meta) if meta.file_type().is_symlink() && links_to(link, target) => {
            if remove_link(link).is_err() || std::fs::create_dir(link).is_err() {
                return;
            }
            // Sessions already running read their bundled skills through this path and only
            // write them on start. Hand them the bundle they were reading until they restart;
            // the next start replaces it with its own if it differs.
            let _ = copy_tree(
                &target.join(CODEX_SYSTEM_SKILLS),
                &link.join(CODEX_SYSTEM_SKILLS),
            );
        }
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return, // a file: not ours to replace
        Err(_) => {
            if std::fs::create_dir(link).is_err() {
                return;
            }
        }
    }

    if let Ok(entries) = std::fs::read_dir(link) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name == CODEX_SYSTEM_SKILLS {
                continue;
            }
            let here = entry.path();
            let shared = target.join(&name);
            let Ok(meta) = std::fs::symlink_metadata(&here) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                let ours = std::fs::read_link(&here).is_ok_and(|to| to == shared);
                if ours && std::fs::symlink_metadata(&shared).is_err() {
                    let _ = remove_link(&here);
                }
            } else if std::fs::symlink_metadata(&shared).is_err()
                && std::fs::rename(&here, &shared).is_ok()
                && make_link(&shared, &here).is_err()
            {
                let _ = std::fs::rename(&shared, &here);
            }
        }
    }

    let Ok(entries) = std::fs::read_dir(target) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name == CODEX_SYSTEM_SKILLS {
            continue;
        }
        let here = link.join(&name);
        if std::fs::symlink_metadata(&here).is_err() {
            let _ = make_link(&entry.path(), &here);
        }
    }
}

/// Copy a directory tree, keeping symlinks as symlinks.
#[cfg(any(unix, windows))]
fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(from)?;
    if meta.file_type().is_symlink() {
        make_link(&std::fs::read_link(from)?, to)
    } else if meta.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        std::fs::copy(from, to).map(|_| ())
    }
}

#[cfg(not(any(unix, windows)))]
pub fn link_shared_state(
    _provider: &str,
    _home: &std::path::Path,
    _is_cross: bool,
    _categories: Option<&[String]>,
) {
}

/// Point a Codex profile home at the package root the native install actually lives in.
///
/// Codex's installer derives where the standalone package goes from `CODEX_HOME`
/// (`$CODEX_HOME/packages/standalone`) while always writing the launcher to `~/.local/bin`. Run
/// `codex update` from inside `aas exec` and the update therefore lands in that one account's
/// profile, and the launcher every other account shares is repointed into it — each profile
/// drifting to whichever version it last updated itself to.
///
/// Linking the directory keeps one install behind every profile, so an in-session update moves
/// them all together. Unlike the shared-state categories this is not opt-in: a profile that opts
/// out of sharing still has to update the runtime it is running, not a private copy of it.
#[cfg(unix)]
pub fn link_codex_package_root(provider: &str, home: &std::path::Path) {
    use std::os::unix::fs::symlink;

    if crate::naming::normalize_provider_key(provider) != "codex" {
        return;
    }
    let Some(base) = crate::platform::system_home_for("codex") else {
        return;
    };
    let target = base.join("packages");
    let link = home.join("packages");
    // A system profile runs out of the native home already.
    let canon = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if canon(&base) == canon(home) {
        return;
    }
    // Only ever mirror an install that exists; never invent a package root.
    if !target.is_dir() {
        return;
    }
    match std::fs::symlink_metadata(&link) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let _ = std::fs::remove_file(&link); // replace a stale link
        }
        Ok(_) => return, // a real directory is an update that already landed here — leave it
        Err(_) => {}
    }
    let _ = symlink(&target, &link);
}

#[cfg(not(unix))]
pub fn link_codex_package_root(_provider: &str, _home: &std::path::Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_profiles_keep_their_own_system_skills() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let root = std::env::temp_dir().join(format!("aas-codex-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let codex_home = root.join("codex");
        let skills = codex_home.join("skills");
        std::fs::create_dir_all(skills.join(".system/imagegen")).unwrap();
        std::fs::write(skills.join(".system/.codex-system-skills.marker"), "app").unwrap();
        std::fs::create_dir_all(skills.join("mine")).unwrap();
        std::fs::create_dir_all(skills.join("gone")).unwrap();
        std::env::set_var("CODEX_HOME", &codex_home);

        // A profile from an older aas: the whole directory linked.
        let home = root.join("profile");
        std::fs::create_dir_all(&home).unwrap();
        make_link(&skills, &home.join("skills")).unwrap();
        link_shared_state("codex", &home, false, None);
        let here = home.join("skills");
        assert!(!std::fs::symlink_metadata(&here)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_link(here.join("mine")).unwrap(),
            skills.join("mine")
        );
        assert_eq!(
            std::fs::read_to_string(here.join(".system/.codex-system-skills.marker")).unwrap(),
            "app",
            "sessions already running keep the bundle they were reading"
        );
        assert!(here.join(".system/imagegen").is_dir());

        // Codex writes this profile's bundle; the system home's is untouched.
        std::fs::write(here.join(".system/.codex-system-skills.marker"), "cli").unwrap();
        // A skill installed from inside the profile, one removed from the system home, and
        // one added there since.
        std::fs::create_dir_all(here.join("installed")).unwrap();
        std::fs::write(here.join("installed/SKILL.md"), "x").unwrap();
        std::fs::remove_dir_all(skills.join("gone")).unwrap();
        std::fs::create_dir_all(skills.join("new")).unwrap();

        link_shared_state("codex", &home, false, None);
        assert_eq!(
            std::fs::read_to_string(skills.join(".system/.codex-system-skills.marker")).unwrap(),
            "app"
        );
        assert_eq!(
            std::fs::read_to_string(here.join(".system/.codex-system-skills.marker")).unwrap(),
            "cli"
        );
        assert_eq!(
            std::fs::read_to_string(skills.join("installed/SKILL.md")).unwrap(),
            "x"
        );
        assert_eq!(
            std::fs::read_link(here.join("installed")).unwrap(),
            skills.join("installed")
        );
        assert!(std::fs::symlink_metadata(here.join("gone")).is_err());
        assert_eq!(
            std::fs::read_link(here.join("new")).unwrap(),
            skills.join("new")
        );

        // An isolated profile keeps a skills directory of its own.
        let isolated = root.join("isolated");
        std::fs::create_dir_all(&isolated).unwrap();
        link_shared_state("codex", &isolated, false, Some(&[]));
        assert!(!isolated.join("skills").exists());

        std::env::remove_var("CODEX_HOME");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn narrowing_sharing_removes_only_links_aas_made() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let root = std::env::temp_dir().join(format!("aas-unshare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let claude_home = root.join("claude");
        std::fs::create_dir_all(claude_home.join("projects")).unwrap();
        std::fs::write(claude_home.join("settings.json"), "{}").unwrap();
        std::fs::write(claude_home.join("CLAUDE.md"), "sys").unwrap();
        let prior = std::env::var_os("CLAUDE_CONFIG_DIR");
        std::env::set_var("CLAUDE_CONFIG_DIR", &claude_home);

        let home = root.join("profile");
        std::fs::create_dir_all(&home).unwrap();
        link_shared_state("claude", &home, false, None);
        assert_eq!(
            std::fs::read_link(home.join("projects")).unwrap(),
            claude_home.join("projects")
        );
        // Real data and a link the user made elsewhere sit beside aas's links.
        std::fs::remove_file(home.join("CLAUDE.md")).unwrap();
        std::fs::write(home.join("CLAUDE.md"), "mine").unwrap();
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        remove_link(&home.join("agents")).unwrap();
        make_link(&elsewhere, &home.join("agents")).unwrap();

        // `--share sessions`: settings stop being shared, sessions stay.
        link_shared_state("claude", &home, false, Some(&["sessions".to_string()]));
        assert!(std::fs::read_link(home.join("projects")).is_ok());
        assert!(std::fs::symlink_metadata(home.join("settings.json")).is_err());
        assert!(std::fs::symlink_metadata(home.join("skills")).is_err());
        assert_eq!(
            std::fs::read_to_string(home.join("CLAUDE.md")).unwrap(),
            "mine"
        );
        assert_eq!(std::fs::read_link(home.join("agents")).unwrap(), elsewhere);

        // `--isolated`: nothing of the system home stays linked; the system home is untouched.
        link_shared_state("claude", &home, false, Some(&[]));
        assert!(std::fs::symlink_metadata(home.join("projects")).is_err());
        assert!(claude_home.join("projects").is_dir());
        assert_eq!(
            std::fs::read_to_string(claude_home.join("settings.json")).unwrap(),
            "{}"
        );
        assert_eq!(std::fs::read_link(home.join("agents")).unwrap(), elsewhere);

        match prior {
            Some(v) => std::env::set_var("CLAUDE_CONFIG_DIR", v),
            None => std::env::remove_var("CLAUDE_CONFIG_DIR"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn isolating_codex_skills_keeps_system_and_own_skills() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let root = std::env::temp_dir().join(format!("aas-unshare-codex-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let codex_home = root.join("codex");
        let skills = codex_home.join("skills");
        std::fs::create_dir_all(skills.join(".system")).unwrap();
        std::fs::create_dir_all(skills.join("shared")).unwrap();
        std::fs::write(codex_home.join("config.toml"), "sys").unwrap();
        std::env::set_var("CODEX_HOME", &codex_home);

        // Per-entry links in the profile's own skills directory.
        let home = root.join("profile");
        std::fs::create_dir_all(&home).unwrap();
        link_shared_state("codex", &home, false, None);
        let here = home.join("skills");
        assert!(std::fs::read_link(here.join("shared")).is_ok());
        std::fs::create_dir_all(here.join(".system")).unwrap();
        std::fs::write(here.join(".system/marker"), "cli").unwrap();
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        make_link(&elsewhere, &here.join("other")).unwrap();
        // One the system home also has stays private to the profile, as a real directory.
        std::fs::create_dir_all(skills.join("private")).unwrap();
        std::fs::create_dir_all(here.join("private")).unwrap();

        link_shared_state("codex", &home, false, Some(&[]));
        assert!(here.is_dir());
        assert!(std::fs::symlink_metadata(here.join("shared")).is_err());
        assert!(skills.join("shared").is_dir());
        assert_eq!(
            std::fs::read_to_string(here.join(".system/marker")).unwrap(),
            "cli"
        );
        assert_eq!(std::fs::read_link(here.join("other")).unwrap(), elsewhere);
        assert!(std::fs::read_link(here.join("private")).is_err());
        assert!(here.join("private").is_dir());
        assert!(std::fs::symlink_metadata(home.join("config.toml")).is_err());

        // A whole-directory link left by an older aas is dropped too.
        let old = root.join("old");
        std::fs::create_dir_all(&old).unwrap();
        make_link(&skills, &old.join("skills")).unwrap();
        link_shared_state("codex", &old, false, Some(&[]));
        assert!(std::fs::symlink_metadata(old.join("skills")).is_err());
        assert!(skills.join("shared").is_dir());

        // A cross-provider home never keeps a link to the config the proxy rewrites.
        let cross = root.join("cross");
        std::fs::create_dir_all(&cross).unwrap();
        make_link(&codex_home.join("config.toml"), &cross.join("config.toml")).unwrap();
        link_shared_state("codex", &cross, true, None);
        assert!(std::fs::symlink_metadata(cross.join("config.toml")).is_err());
        assert_eq!(
            std::fs::read_to_string(codex_home.join("config.toml")).unwrap(),
            "sys"
        );

        std::env::remove_var("CODEX_HOME");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn codex_package_root_is_linked_regardless_of_sharing() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let root = std::env::temp_dir().join(format!("aas-pkgroot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let codex_home = root.join("codex");
        let home = root.join("profile");
        std::fs::create_dir_all(codex_home.join("packages/standalone")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("CODEX_HOME", &codex_home);

        // `Some(&[])` shares nothing; the package root is still linked.
        link_shared_state("codex", &home, false, Some(&[]));
        link_codex_package_root("codex", &home);
        assert_eq!(
            std::fs::read_link(home.join("packages")).unwrap(),
            codex_home.join("packages"),
            "an isolated profile still has to update the runtime it runs"
        );

        // A real directory is an update that already landed here — never clobbered.
        let other = root.join("profile2");
        std::fs::create_dir_all(other.join("packages/standalone")).unwrap();
        link_codex_package_root("codex", &other);
        assert!(other.join("packages").is_dir());
        assert!(std::fs::read_link(other.join("packages")).is_err());

        // Another provider's home is left alone.
        let claude = root.join("claude-profile");
        std::fs::create_dir_all(&claude).unwrap();
        link_codex_package_root("claude", &claude);
        assert!(!claude.join("packages").exists());

        std::env::remove_var("CODEX_HOME");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn sessions_that_start_at_once_all_find_the_links() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let root = std::env::temp_dir().join(format!("aas-share-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let codex_home = root.join("codex");
        std::fs::create_dir_all(codex_home.join("skills").join("mine")).unwrap();
        std::env::set_var("CODEX_HOME", &codex_home);
        std::env::set_var("AAS_CONFIG_DIR", root.join("state"));
        for round in 0..20 {
            let home = root.join(format!("profile-{round}"));
            std::fs::create_dir_all(&home).unwrap();
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        link_shared_state("codex", &home, false, None);
                        for name in ["sessions", "plugins", "skills/mine"] {
                            assert!(std::fs::read_link(home.join(name)).is_ok(), "{name}");
                        }
                    });
                }
            });
        }
        std::env::remove_var("CODEX_HOME");
        std::env::remove_var("AAS_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn supported_categories() {
        assert_eq!(
            supported_share_categories("claude"),
            vec!["sessions", "skills", "agents", "hooks", "settings"]
        );
        assert_eq!(
            supported_share_categories("codex"),
            vec!["sessions", "skills", "settings"]
        );
        assert_eq!(
            supported_share_categories("grok"),
            vec!["sessions", "skills", "settings"]
        );
        assert_eq!(
            supported_share_categories("pi"),
            vec!["sessions", "skills", "settings"]
        );
    }

    #[test]
    fn resolve_flags() {
        let iso = resolve_share_selection(
            &ShareOpts {
                isolated: true,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(iso.value, Some(vec![]));
        let sh = resolve_share_selection(
            &ShareOpts {
                shared: true,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(sh.value, None);
        let only = resolve_share_selection(
            &ShareOpts {
                share: Some("sessions,skills".into()),
                ..Default::default()
            },
            Some("codex"),
        )
        .unwrap();
        assert_eq!(only.value, Some(vec!["sessions".into(), "skills".into()]));
        let isolate = resolve_share_selection(
            &ShareOpts {
                isolate: Some("skills".into()),
                ..Default::default()
            },
            Some("codex"),
        )
        .unwrap();
        assert_eq!(
            isolate.value,
            Some(vec!["sessions".into(), "settings".into()])
        );
        assert!(resolve_share_selection(
            &ShareOpts {
                isolated: true,
                shared: true,
                ..Default::default()
            },
            None
        )
        .is_err());
    }

    #[test]
    fn describe() {
        assert_eq!(
            describe_share(None, Some("codex")),
            "shared: sessions, skills, settings"
        );
        assert_eq!(
            describe_share(Some(&[]), Some("codex")),
            "isolated: sessions, skills, settings"
        );
        assert_eq!(
            describe_share(Some(&["sessions".to_string()]), Some("codex")),
            "shared: sessions (isolated: skills, settings)"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_agy_profile_carries_the_home_but_keeps_its_own_agy_state() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let root = std::env::temp_dir().join(format!("aas-agy-overlay-{}", std::process::id()));
        let real = root.join("home");
        std::fs::create_dir_all(real.join(".ssh")).unwrap();
        std::fs::write(real.join(".gitconfig"), "[user]").unwrap();
        std::fs::create_dir_all(real.join(".gemini/antigravity-cli")).unwrap();
        std::fs::write(
            real.join(".gemini/antigravity-cli/antigravity-oauth-token"),
            "{}",
        )
        .unwrap();
        std::fs::write(real.join(".gemini/GEMINI.md"), "rules").unwrap();
        std::fs::create_dir_all(real.join("Library/Application Support/antigravity")).unwrap();
        std::fs::create_dir_all(real.join("Library/Application Support/Other")).unwrap();
        std::fs::create_dir_all(real.join("Library/Caches")).unwrap();
        std::fs::create_dir_all(real.join("Library/Keychains")).unwrap();
        std::env::set_var(crate::platform::REAL_HOME_ENV, &real);

        let home = root.join("profile");
        std::fs::create_dir_all(&home).unwrap();
        // An older aas, or a careless user, linked the whole Library.
        std::os::unix::fs::symlink(real.join("Library"), home.join("Library")).unwrap();
        link_home_overlay("agy", &home);
        // aas 0.2.9 kept the keychains out, and macOS left an empty directory in their place;
        // the next launch links them again.
        let _ = std::fs::remove_file(home.join("Library/Keychains"));
        std::fs::create_dir(home.join("Library/Keychains")).unwrap();
        // Any other directory the profile made is its own, even an empty one.
        std::fs::create_dir_all(real.join(".docker")).unwrap();
        std::fs::create_dir_all(home.join(".docker")).unwrap();
        link_home_overlay("agy", &home);
        link_shared_state("agy", &home, false, None);

        let is_link = |p: &std::path::Path| {
            std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
        };
        assert!(is_link(&home.join(".ssh")));
        assert!(is_link(&home.join(".gitconfig")));
        // agy's state stays the profile's: the credential is never linked from the real home.
        assert!(!is_link(&home.join(".gemini")));
        assert!(!home
            .join(".gemini/antigravity-cli/antigravity-oauth-token")
            .exists());
        // Shared settings reach it through links below `.gemini`.
        assert!(is_link(&home.join(".gemini/GEMINI.md")));
        assert_eq!(
            std::fs::read_to_string(home.join(".gemini/GEMINI.md")).unwrap(),
            "rules"
        );
        // A directory holding private state is mirrored, not linked.
        assert!(!is_link(&home.join("Library")));
        assert!(!is_link(&home.join("Library/Application Support")));
        assert!(is_link(&home.join("Library/Caches")));
        assert!(is_link(&home.join("Library/Application Support/Other")));
        assert!(!home
            .join("Library/Application Support/antigravity")
            .exists());
        // The login keychain stays reachable for the tools run inside agy.
        assert!(is_link(&home.join("Library/Keychains")));
        assert!(!is_link(&home.join(".docker")));
        assert!(home.join(".docker").is_dir());

        // Entries that come and go in the home follow on the next launch.
        std::fs::write(real.join(".npmrc"), "").unwrap();
        std::fs::remove_file(real.join(".gitconfig")).unwrap();
        std::fs::write(home.join(".profile-own"), "mine").unwrap();
        link_home_overlay("agy", &home);
        assert!(is_link(&home.join(".npmrc")));
        assert!(std::fs::symlink_metadata(home.join(".gitconfig")).is_err());
        assert_eq!(
            std::fs::read_to_string(home.join(".profile-own")).unwrap(),
            "mine"
        );

        // Other agents' homes are not touched.
        let codex = root.join("codex");
        std::fs::create_dir_all(&codex).unwrap();
        link_home_overlay("codex", &codex);
        assert!(std::fs::read_dir(&codex).unwrap().next().is_none());

        std::env::remove_var(crate::platform::REAL_HOME_ENV);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn agy_shares_sessions_skills_and_settings() {
        assert_eq!(
            supported_share_categories("agy"),
            ["sessions", "skills", "settings"]
        );
        assert!(shared_entries("agy")
            .iter()
            .all(|entry| entry.name.starts_with(".gemini/")));
    }
}
