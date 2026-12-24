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
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }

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

    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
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
