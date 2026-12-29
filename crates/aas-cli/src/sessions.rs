//! The sessions that aas started and that are still open, and sharing new ones out over the accounts.
//!
//! An open session is a file in `<config>/sessions`, with a lock beside it that its aas process holds
//! until the agent closes. The system drops the lock however that process ends, so what is listed is
//! always open, without asking for process ids that may have been given to another program since.

use aas_core::{keyed_lock, platform::config_dir, secure_store::write_restricted_file};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Folders named on one line; `aas sessions` lists them all.
const FOLDERS_SHOWN: usize = 3;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub provider: String,
    pub account: String,
    /// The agent's provider, which is another one if it runs through the proxy.
    pub agent: String,
    pub folder: String,
    pub started_at_ms: i64,
    /// Of the aas process that started it.
    pub pid: u32,
    /// It runs with the login of the default home, which `aas switch` replaces.
    #[serde(default)]
    pub uses_default_login: bool,
}

/// This process's own entry. It is gone once this is dropped.
pub struct Open {
    session: Session,
    entry: PathBuf,
    lock: Option<File>,
}

impl Drop for Open {
    fn drop(&mut self) {
        // The entry goes first: one without a lock is taken for a session that is over.
        let _ = std::fs::remove_file(&self.entry);
        drop(self.lock.take());
        let _ = std::fs::remove_file(self.entry.with_extension("lock"));
    }
}

/// An account that this process has picked but not started yet, so that others that start at the same
/// moment count it.
static PICKED: Mutex<Option<Open>> = Mutex::new(None);

fn dir() -> PathBuf {
    config_dir().join("sessions")
}

fn enter(session: Session) -> std::io::Result<Open> {
    let dir = dir();
    let entry = dir.join(format!("{}.json", uuid::Uuid::new_v4()));
    // The lock comes first: an entry is only looked at together with it.
    let lock = keyed_lock::hold(&entry.with_extension("lock"))?;
    let open = Open {
        session,
        entry,
        lock: Some(lock),
    };
    open.write()?;
    Ok(open)
}

impl Open {
    fn write(&self) -> std::io::Result<()> {
        write(&self.entry, &self.session)
    }
}

/// Replace an entry in one step, so that nobody reads half of it. It is not flushed to the disk: after
/// a crash no session is open.
fn write(entry: &Path, session: &Session) -> std::io::Result<()> {
    let new = entry.with_extension(format!("{}.new", std::process::id()));
    let text = serde_json::to_string(session)?;
    let written = std::fs::write(&new, text).and_then(|()| std::fs::rename(&new, entry));
    if written.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    written
}

fn session(provider: &str, account: &str) -> Session {
    Session {
        provider: provider.into(),
        account: account.into(),
        agent: provider.into(),
        folder: std::env::current_dir()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        started_at_ms: crate::candidates::now_ms(),
        pid: std::process::id(),
        uses_default_login: false,
    }
}

/// Count this account from now on, before its agent has started.
pub fn picked(provider: &str, account: &str) {
    if let (Ok(mut picked), Ok(open)) = (PICKED.lock(), enter(session(provider, account))) {
        *picked = Some(open);
    }
}

/// List a session until what is returned is dropped. One that cannot be listed starts all the same.
pub fn start(provider: &str, account: &str, agent: &str, uses_default_login: bool) -> Option<Open> {
    let picked = PICKED.lock().ok().and_then(|mut picked| picked.take());
    let picked = picked.filter(|o| o.session.provider == provider && o.session.account == account);
    let described = Session {
        agent: agent.into(),
        uses_default_login,
        ..session(provider, account)
    };
    match picked {
        Some(mut open) => {
            open.session = described;
            // What was written for the pick already counts for the right account.
            let _ = open.write();
            Some(open)
        }
        None => enter(described).ok(),
    }
}

/// An account has another name now, and its open sessions go with it.
pub fn renamed(provider: &str, from: &str, to: &str) {
    for (entry, mut session) in entries() {
        if session.provider == provider && session.account == from {
            session.account = to.into();
            let _ = write(&entry, &session);
        }
    }
}

/// Every open session, the longest open first within an account.
pub fn all() -> Vec<Session> {
    let mut found: Vec<Session> = entries().into_iter().map(|(_, session)| session).collect();
    found.sort_by(|a, b| {
        let key = |s: &Session| (s.provider.clone(), s.account.clone(), s.started_at_ms);
        key(a).cmp(&key(b))
    });
    found
}

fn entries() -> Vec<(PathBuf, Session)> {
    let Ok(entries) = std::fs::read_dir(dir()) else {
        return Vec::new();
    };
    let entries = entries.filter_map(|entry| Some(entry.ok()?.path()));
    entries
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .filter_map(|path| read(&path).map(|session| (path, session)))
        .collect()
}

fn read(entry: &Path) -> Option<Session> {
    let lock = entry.with_extension("lock");
    if !keyed_lock::is_held(&lock) {
        // Its process ended without tidying up.
        let _ = std::fs::remove_file(entry);
        let _ = std::fs::remove_file(lock);
        return None;
    }
    serde_json::from_str(&std::fs::read_to_string(entry).ok()?).ok()
}

/// Whether a session may be on another account by now: the login it runs with was switched since.
fn may_have_moved(session: &Session) -> bool {
    let store = aas_core::store::AccountStore::open_default();
    let active = store.get_active(&session.provider).ok().flatten();
    session.uses_default_login && active.is_some_and(|active| active != session.account)
}

/// How many of `sessions` are open on an account.
pub fn count(sessions: &[Session], provider: &str, account: &str) -> usize {
    let on = |s: &&Session| s.provider.eq_ignore_ascii_case(provider) && s.account == account;
    sessions.iter().filter(on).count()
}

/// `1 session is` or `3 sessions are`.
pub fn sessions_are(count: usize) -> String {
    match count {
        1 => "1 session is".into(),
        _ => format!("{count} sessions are"),
    }
}

/// The folders of some sessions, each once.
pub fn folders<'a>(sessions: impl IntoIterator<Item = &'a Session>) -> String {
    let mut folders: Vec<(String, usize)> = Vec::new();
    for session in sessions {
        let name = crate::here::shown(Path::new(&session.folder));
        match folders.iter_mut().find(|(known, _)| *known == name) {
            Some((_, times)) => *times += 1,
            None => folders.push((name, 1)),
        }
    }
    let more = folders.len().saturating_sub(FOLDERS_SHOWN);
    let mut text: Vec<String> = folders
        .into_iter()
        .take(FOLDERS_SHOWN)
        .map(|(name, times)| match times {
            1 => name,
            _ => format!("{name} (×{times})"),
        })
        .collect();
    if more > 0 {
        text.push(format!("{more} more (aas sessions)"));
    }
    text.join(", ")
}

/// Under the usage table: which account has how many, and where.
pub fn print_open(open: &[Session], provider: Option<&str>, account: Option<&str>) {
    let shown = |s: &&Session| {
        provider.is_none_or(|p| s.provider.eq_ignore_ascii_case(p))
            && account.is_none_or(|a| s.account == a)
    };
    let open: Vec<&Session> = open.iter().filter(shown).collect();
    if open.is_empty() {
        return;
    }
    println!("Open sessions that aas started:");
    let of = |s: &Session| format!("{}/{}", s.provider, s.account);
    let width = open
        .iter()
        .map(|s| of(s).chars().count())
        .max()
        .unwrap_or(0);
    for group in open.chunk_by(|a, b| of(a) == of(b)) {
        let moved = group.iter().filter(|s| may_have_moved(s)).count();
        let moved = match moved {
            0 => String::new(),
            _ => format!("  ({moved} may have followed `aas switch` to another account)"),
        };
        println!(
            "  {:width$}  {}: {}{moved}",
            of(group[0]),
            group.len(),
            folders(group.iter().copied())
        );
    }
}

/// `aas sessions`
pub fn list(provider: Option<&str>, json: bool) -> anyhow::Result<()> {
    let provider = provider
        .map(|typed| {
            aas_core::naming::normalize_provider(typed)
                .ok_or_else(|| anyhow::anyhow!("Unknown provider: {typed}"))
        })
        .transpose()?;
    let mut open = all();
    open.retain(|s| provider.as_ref().is_none_or(|p| s.provider == *p));
    if json {
        let sessions = serde_json::json!({"schemaVersion": 1, "sessions": open});
        println!("{sessions}");
        return Ok(());
    }
    if open.is_empty() {
        println!("No session that aas started is open.");
    }
    let now = crate::candidates::now_ms();
    let account = |s: &Session| format!("{}/{}", s.provider, s.account);
    let widest = |text: &dyn Fn(&Session) -> String| {
        let widths = open.iter().map(|s| text(s).chars().count());
        widths.max().unwrap_or(0)
    };
    let folder = |s: &Session| crate::here::shown(Path::new(&s.folder));
    let (first, second) = (widest(&account), widest(&folder));
    for s in &open {
        let age = aas_core::usage::short_duration((now - s.started_at_ms).max(0));
        let agent = if s.agent == s.provider {
            String::new()
        } else {
            format!("  in {}", s.agent)
        };
        let moved = if may_have_moved(s) {
            "  (may have followed `aas switch` to another account)"
        } else {
            ""
        };
        println!(
            "{:first$}  {:second$}  open {age}  pid {}{agent}{moved}",
            account(s),
            folder(s),
            s.pid
        );
    }
    crate::ui::hint(
        "only what `aas exec` started, and plain `claude` or `codex` with aas's wrappers (aas shim status)",
    );
    Ok(())
}

fn setting() -> PathBuf {
    config_dir().join("spread.json")
}

/// Whether new sessions are shared out over the accounts; `None` as long as nobody said.
pub fn spread() -> Option<bool> {
    serde_json::from_str(&std::fs::read_to_string(setting()).ok()?).ok()
}

/// `aas spread [on|off]`
pub fn set_spread(on: Option<bool>) -> anyhow::Result<()> {
    if let Some(on) = on {
        write_restricted_file(&setting(), if on { "true" } else { "false" })?;
        crate::ui::success(if on {
            "New sessions are shared out over your accounts"
        } else {
            "New sessions go by quota alone"
        });
    }
    if spread() == Some(true) {
        println!(
            "On: `aas exec <provider>` counts the sessions open on each account, and starts on the one with the \
             most quota for them. An account that you name still runs, and so does the default one with plain \
             `claude` or `codex`. Back: aas spread off"
        );
    } else {
        println!(
            "Off: `aas exec <provider>` starts on the account with the most quota for the time left, however many \
             sessions are open on it. To count them: aas spread on, or for one start: aas exec <provider> --pick spread"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_are_named_once_and_not_all_of_them() {
        let at = |folder: &str| Session {
            folder: folder.into(),
            ..session("claude", "work")
        };
        assert_eq!(folders(&[at("/a"), at("/b"), at("/a")]), "/a (×2), /b");
        let many = ["/a", "/b", "/c", "/d", "/e"].map(at);
        assert_eq!(folders(&many), "/a, /b, /c, 2 more (aas sessions)");
    }
}
