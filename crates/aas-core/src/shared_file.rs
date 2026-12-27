//! Sharing one file between a provider's system home and a profile on Windows.
//!
//! Windows lets a program create a symlink to a file only in developer mode or as administrator.
//! Without one, the profile gets a hard link: both names are the same file, so what is written in
//! place reaches both at once. Programs that write a new file and rename it over the old one
//! separate the two. aas therefore notes the content it last shared and joins them again before
//! and after each session: the side that changed since wins. If both did, the system home's file
//! wins and the profile's stays beside it under another name.
//!
//! A file the profile had before aas shared anything there is its own and is left alone.

use sha2::{Digest, Sha256};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long a starting session waits for another one that joins the same file.
const LOCK_WAIT: Duration = Duration::from_secs(5);

/// Between the name of a file and the time in that of a copy kept beside it.
pub(crate) const KEPT: &str = ".aas-kept-";

/// Where aas notes the content it last shared as `link`.
fn note_path(link: &Path) -> io::Result<PathBuf> {
    let name = file_name(link)?;
    Ok(link.with_file_name(".aas-shared").join(name))
}

fn file_name(path: &Path) -> io::Result<&str> {
    path.file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("the shared file has no usable name"))
}

fn digest(path: &Path) -> io::Result<String> {
    let mut hasher = Sha256::new();
    io::copy(&mut std::fs::File::open(path)?, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn write_note(link: &Path, digest: &str) -> io::Result<()> {
    let path = note_path(link)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, digest)
}

/// Whether both paths name one file, through a link of either kind.
pub(crate) fn is_same(a: &Path, b: &Path) -> bool {
    same_file::is_same_file(a, b).unwrap_or(false)
}

/// Put a link to `target` in the place of `link`, which must still have the content `seen`, or not
/// exist if that is `None`, and keeps what it has if this fails. Returns the content a hard link
/// has, and `None` for a symlink.
fn put_link(
    target: &Path,
    link: &Path,
    symlinks: bool,
    seen: Option<&str>,
) -> io::Result<Option<String>> {
    let tmp = link.with_file_name(format!(
        ".{}.aas-link-{}",
        file_name(link)?,
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp); // left by a killed process that had this pid
    let result = (|| {
        let linked = if symlinks && crate::share::make_link(target, &tmp).is_ok() {
            None
        } else {
            // Of the file itself: the system home's may be a symlink into a folder of dotfiles.
            std::fs::hard_link(std::fs::canonicalize(target)?, &tmp)?;
            Some(digest(&tmp)?)
        };
        // Programs save these files at any time and take no lock of ours.
        let unchanged = match seen {
            Some(seen) => digest(link)? == seen,
            None => !link.exists(),
        };
        if !unchanged {
            return Err(io::Error::other("the file changed meanwhile"));
        }
        crate::store::atomic_replace(&tmp, link)?;
        Ok(linked)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Make `link` the file `target`; see [`put_link`].
fn join(target: &Path, link: &Path, symlinks: bool, seen: Option<&str>) -> io::Result<()> {
    // The note comes last: one about content that is not there yet would make the old one look
    // changed. It says what was linked, not what a session may have saved there since.
    match put_link(target, link, symlinks, seen)? {
        Some(linked) => write_note(link, &linked),
        None => {
            let _ = std::fs::remove_file(note_path(link)?);
            Ok(())
        }
    }
}

/// Share the existing file `target` as `link`.
pub(crate) fn share(target: &Path, link: &Path, symlinks: bool) -> io::Result<()> {
    let real = std::fs::canonicalize(target)?;
    let _lock = crate::keyed_lock::acquire_in_within(
        &crate::platform::config_dir(),
        "codex-config", // the one that adding hook trust to Codex's config takes
        &real.to_string_lossy(),
        LOCK_WAIT,
    )?
    .ok_or_else(|| io::Error::other("another session is sharing the file"))?;

    match std::fs::symlink_metadata(link) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return join(target, link, symlinks, None)
        }
        Err(error) => return Err(error),
        Ok(meta) if meta.file_type().is_symlink() => {
            // One that leads nowhere is replaced, as on macOS and Linux.
            return if link.exists() {
                Ok(())
            } else {
                join(target, link, symlinks, None)
            };
        }
        Ok(meta) if !meta.is_file() => return Ok(()),
        Ok(_) => {}
    }
    let ours = digest(link)?;
    if is_same(&real, link) {
        return write_note(link, &ours);
    }
    let shared = digest(&real)?;
    if ours == shared {
        return join(target, link, symlinks, Some(&ours));
    }
    let Ok(last) = std::fs::read_to_string(note_path(link)?) else {
        return Ok(()); // never shared: the profile's own
    };
    if ours == last {
        return join(target, link, symlinks, Some(&ours));
    }
    if shared == last {
        // The session changed it. With a symlink that would have been the system home's file.
        put_link(link, &real, false, Some(&shared))?;
        return write_note(link, &ours);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |passed| passed.as_millis());
    let aside = link.with_file_name(format!("{}{KEPT}{now}", file_name(link)?));
    std::fs::hard_link(link, &aside)?;
    if let Err(error) = join(target, link, symlinks, Some(&ours)) {
        // The link can be in place although this failed; then this copy is the only one.
        if is_same(link, &aside) {
            let _ = std::fs::remove_file(&aside);
        }
        return Err(error);
    }
    eprintln!(
        "aas: {} and this account's copy of it both changed. The account uses the first again; its copy is kept as {}.",
        target.display(),
        aside.display()
    );
    Ok(())
}

/// Whether `link` has something that [`share`] would still bring to the system home.
pub(crate) fn is_changed(target: &Path, link: &Path) -> bool {
    let Ok(last) = note_path(link).and_then(std::fs::read_to_string) else {
        return false;
    };
    link.is_file() && !is_same(target, link) && digest(link).map_or(true, |now| now != last)
}

/// Undo [`share`]: the profile no longer sees the file, unless what it has is its own.
pub(crate) fn unshare(target: &Path, link: &Path) -> io::Result<()> {
    let note = note_path(link)?;
    let is_link = std::fs::symlink_metadata(link).is_ok_and(|meta| meta.file_type().is_symlink());
    let ours = !is_link
        && (is_same(target, link)
            || std::fs::read_to_string(&note)
                .is_ok_and(|last| digest(link).is_ok_and(|now| now == last)));
    if ours {
        std::fs::remove_file(link)?;
    }
    let _ = std::fs::remove_file(note);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Homes(PathBuf);

    impl Homes {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("aas-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            for dir in ["system", "a", "b"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            std::env::set_var("AAS_CONFIG_DIR", root.join("state"));
            Self(root)
        }

        fn file(&self, home: &str) -> PathBuf {
            self.0.join(home).join("config.toml")
        }

        fn read(&self, home: &str) -> String {
            std::fs::read_to_string(self.file(home)).unwrap()
        }

        /// As Codex and Claude save it: a new file renamed over the old one.
        fn replace(&self, home: &str, body: &str) {
            let tmp = self.0.join("new");
            std::fs::write(&tmp, body).unwrap();
            crate::store::atomic_replace(&tmp, &self.file(home)).unwrap();
        }

        fn share(&self, home: &str) {
            share(&self.file("system"), &self.file(home), false).unwrap();
        }

        fn names(&self, home: &str) -> Vec<String> {
            let mut names: Vec<_> = std::fs::read_dir(self.0.join(home))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Homes {
        fn drop(&mut self) {
            std::env::remove_var("AAS_CONFIG_DIR");
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_hard_linked_file_follows_the_side_that_changed() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let homes = Homes::new("shared-follow");
        std::fs::write(homes.file("system"), "1").unwrap();
        homes.share("a");
        homes.share("b");
        assert_eq!(homes.read("a"), "1");

        // Written in place: there at once.
        std::fs::write(homes.file("system"), "2").unwrap();
        assert_eq!(homes.read("a"), "2");
        homes.share("a");
        homes.share("b");

        // Replaced in the system home, then in a profile: there after the next session starts.
        homes.replace("system", "3");
        assert_eq!(homes.read("a"), "2");
        homes.share("a");
        assert_eq!(homes.read("a"), "3");
        homes.replace("a", "4");
        homes.share("a");
        assert_eq!(homes.read("system"), "4");
        homes.share("b");
        assert_eq!(homes.read("b"), "4");
        for home in ["a", "b"] {
            assert!(is_same(&homes.file("system"), &homes.file(home)));
            assert_eq!(homes.names(home), [".aas-shared", "config.toml"]);
        }
        assert_eq!(homes.names("system"), ["config.toml"]);
    }

    #[test]
    fn a_file_changed_on_both_sides_keeps_both() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let homes = Homes::new("shared-both");
        std::fs::write(homes.file("system"), "1").unwrap();
        homes.share("a");
        homes.replace("system", "theirs");
        homes.replace("a", "ours");
        homes.share("a");
        assert_eq!(homes.read("system"), "theirs");
        assert_eq!(homes.read("a"), "theirs");
        let names = homes.names("a");
        let kept: Vec<_> = names.iter().filter(|n| n.contains("aas-kept")).collect();
        assert_eq!(kept.len(), 1, "{names:?}");
        assert_eq!(
            std::fs::read_to_string(homes.0.join("a").join(kept[0])).unwrap(),
            "ours"
        );
    }

    #[test]
    fn a_file_the_profile_had_before_stays_its_own() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let homes = Homes::new("shared-own");
        std::fs::write(homes.file("system"), "system").unwrap();
        std::fs::write(homes.file("a"), "own").unwrap();
        homes.share("a");
        unshare(&homes.file("system"), &homes.file("a")).unwrap();
        assert_eq!(homes.read("a"), "own");
        assert_eq!(homes.read("system"), "system");

        // One that says the same can be shared without losing anything.
        std::fs::write(homes.file("b"), "system").unwrap();
        homes.share("b");
        assert!(is_same(&homes.file("system"), &homes.file("b")));
    }

    #[test]
    fn a_file_no_longer_shared_goes_unless_the_session_changed_it() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let homes = Homes::new("shared-stop");
        std::fs::write(homes.file("system"), "1").unwrap();
        homes.share("a");
        homes.share("b");
        homes.replace("system", "2");
        homes.replace("b", "changed");
        for home in ["a", "b"] {
            unshare(&homes.file("system"), &homes.file(home)).unwrap();
        }
        assert!(!homes.file("a").exists());
        assert_eq!(homes.read("b"), "changed");
        assert_eq!(homes.read("system"), "2");
        // From here on it is the profile's own.
        homes.share("b");
        assert_eq!(homes.read("b"), "changed");
    }

    #[test]
    fn a_file_saved_meanwhile_is_not_replaced() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let homes = Homes::new("shared-meanwhile");
        std::fs::write(homes.file("system"), "1").unwrap();
        homes.share("a");
        let seen = digest(&homes.file("a")).unwrap();
        homes.replace("a", "saved");
        for seen in [Some(seen.as_str()), None] {
            put_link(&homes.file("system"), &homes.file("a"), false, seen).unwrap_err();
        }
        assert_eq!(homes.read("a"), "saved");
        assert_eq!(homes.names("a"), [".aas-shared", "config.toml"]);
        assert!(is_changed(&homes.file("system"), &homes.file("a")));
        homes.share("a");
        assert!(!is_changed(&homes.file("system"), &homes.file("a")));
        assert_eq!(homes.read("system"), "saved");
    }

    #[cfg(unix)]
    #[test]
    fn a_system_file_kept_elsewhere_stays_a_symlink() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let homes = Homes::new("shared-dotfiles");
        let dotfile = homes.0.join("dotfile");
        std::fs::write(&dotfile, "1").unwrap();
        std::os::unix::fs::symlink(&dotfile, homes.file("system")).unwrap();
        homes.share("a");
        homes.replace("a", "2");
        homes.share("a");
        assert_eq!(std::fs::read_to_string(&dotfile).unwrap(), "2");
        assert_eq!(std::fs::read_link(homes.file("system")).unwrap(), dotfile);
    }
}
