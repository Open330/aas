//! Cross-process keyed operation locks.
//!
//! AAS is commonly invoked by a terminal, BarShelf, and editor integrations at the same time.
//! A stable hash gives each provider/account operation its own lock without putting user supplied
//! account names in a filesystem path. Closing the returned file releases the advisory lock.

use fs2::FileExt;
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Acquire an exclusive process lock for `(scope, key)`.
pub fn acquire(scope: &str, key: &str) -> io::Result<File> {
    let dir = crate::platform::config_dir();
    acquire_in(&dir, scope, key)
}

/// As [`acquire`], with the lock file in `dir`, giving up after `limit`.
pub(crate) fn acquire_in_within(
    dir: &Path,
    scope: &str,
    key: &str,
    limit: std::time::Duration,
) -> io::Result<Option<File>> {
    let file = open_in(dir, scope, key)?;
    let deadline = std::time::Instant::now() + limit;
    loop {
        if try_exclusive(&file)? {
            return Ok(Some(file));
        }
        if std::time::Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn acquire_in(dir: &Path, scope: &str, key: &str) -> io::Result<File> {
    let file = open_in(dir, scope, key)?;
    file.lock_exclusive()?;
    Ok(file)
}

/// As [`acquire`], giving up after `limit`.
pub fn acquire_within(
    scope: &str,
    key: &str,
    limit: std::time::Duration,
) -> io::Result<Option<File>> {
    acquire_in_within(&crate::platform::config_dir(), scope, key, limit)
}

/// Create a lock file at `path` and hold it until the returned file is dropped.
pub fn hold(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        create_private_dir(dir)?;
    }
    let file = open_file(path, true)?;
    if !try_exclusive(&file)? {
        return Err(io::Error::from(io::ErrorKind::WouldBlock));
    }
    Ok(file)
}

/// Whether another file handle holds the lock at `path`. Asking does not make it look held to others
/// that ask at the same time. One that cannot be asked for counts as held.
pub fn is_held(path: &Path) -> bool {
    match open_file(path, false) {
        Ok(file) => FileExt::try_lock_shared(&file).is_err(),
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    }
}

/// Open the lock file for an operation without waiting for its owner.
pub fn open(scope: &str, key: &str) -> io::Result<File> {
    open_in(&crate::platform::config_dir(), scope, key)
}

/// Try to lock an open file, returning false while another caller holds it.
pub fn try_exclusive(file: &File) -> io::Result<bool> {
    match FileExt::try_lock_exclusive(file) {
        Ok(()) => Ok(true),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

fn open_in(dir: &Path, scope: &str, key: &str) -> io::Result<File> {
    create_private_dir(dir)?;

    let mut hasher = Sha256::new();
    hasher.update(scope.as_bytes());
    hasher.update([0]);
    hasher.update(key.as_bytes());
    let digest = hasher.finalize();
    let hash = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let path = dir.join(format!(".operation-{}.lock", &hash[..24]));

    open_file(&path, true)
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn open_file(path: &Path, create: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(create)
        .truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn a_held_lock_shows_until_it_is_dropped() {
        let dir = std::env::temp_dir().join(format!("aas-held-{}", std::process::id()));
        let path = dir.join("one.lock");
        assert!(!is_held(&path));
        let lock = hold(&path).unwrap();
        assert!(is_held(&path) && is_held(&path));
        assert!(hold(&path).is_err());
        drop(lock);
        // See below for why it can take a moment.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while is_held(&path) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn same_key_serializes_process_style_callers() {
        let dir = std::env::temp_dir().join(format!(
            "aas-keyed-lock-{}-{}",
            std::process::id(),
            crate::model::now_iso().replace([':', '.'], "-")
        ));
        let first = acquire_in(&dir, "usage", "claude/a").unwrap();
        let probe = open_in(&dir, "usage", "claude/a").unwrap();
        assert!(!try_exclusive(&probe).unwrap());
        let (started_tx, started_rx) = mpsc::channel();
        let (acquired_tx, acquired_rx) = mpsc::channel();
        let thread_dir = dir.clone();
        let waiter = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let second = acquire_in(&thread_dir, "usage", "claude/a").unwrap();
            acquired_tx.send(()).unwrap();
            drop(second);
        });

        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(acquired_rx.recv_timeout(Duration::from_millis(50)).is_err());
        drop(first);
        acquired_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        waiter.join().unwrap();
        // A process spawned by a parallel test can briefly inherit the waiter's descriptor
        // between fork and exec, which keeps the flock alive for a moment after the drop.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !try_exclusive(&probe).unwrap() {
            assert!(
                std::time::Instant::now() < deadline,
                "lock still held after its owners dropped it"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(probe);
        let _ = std::fs::remove_dir_all(dir);
    }
}
