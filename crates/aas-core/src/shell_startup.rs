//! Finding shell startup files that still name the old `asx` state directory.
//!
//! The move to `aas` renames the directory, but `PATH` and profile variables are often set by
//! lines the user (or a provisioning script) wrote. Once the old path is gone those lines fail
//! quietly: typically an `if [ -d …/asx/shims ]` stops putting the shims on `PATH`, and the bare
//! `claude` no longer follows `aas switch`.
//!
//! This only locates such lines. It never edits the files, and returns no line content, because
//! startup files often hold tokens.

use crate::platform;
use std::path::{Path, PathBuf};

/// A startup-file line that uses the old state directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleReference {
    pub file: PathBuf,
    /// 1-based.
    pub line: usize,
}

const ZSH_FILES: &[&str] = &[
    ".zshenv",
    ".zshenv.local",
    ".zprofile",
    ".zprofile.local",
    ".zshrc",
    ".zshrc.local",
    ".zlogin",
];

const SH_FILES: &[&str] = &[
    ".bash_profile",
    ".bash_login",
    ".bashrc",
    ".bashrc.local",
    ".bash_aliases",
    ".profile",
];

/// Lines in the user's zsh and bash startup files that use the old state directory.
///
/// Files those source under other names are not followed. Empty when `AAS_CONFIG_DIR` picks the
/// directory explicitly, or while the old directory is still the one in use.
pub fn stale_references() -> Vec<StaleReference> {
    let Some(legacy) = platform::legacy_config_dir() else {
        return Vec::new();
    };
    if platform::config_dir() == legacy {
        return Vec::new();
    }
    let zdotdir = std::env::var_os("ZDOTDIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from);
    let base = platform::config_base_dir();
    scan(
        &startup_files(&platform::home_dir(), zdotdir.as_deref()),
        &base.to_string_lossy(),
    )
}

fn startup_files(home: &Path, zdotdir: Option<&Path>) -> Vec<PathBuf> {
    // zsh reads ~/.zshenv before that file can set ZDOTDIR; the rest come from ZDOTDIR.
    let mut files = vec![home.join(".zshenv")];
    let zsh_dir = zdotdir.unwrap_or(home);
    files.extend(ZSH_FILES.iter().map(|name| zsh_dir.join(name)));
    files.extend(SH_FILES.iter().map(|name| home.join(name)));
    files
}

fn scan(files: &[PathBuf], base: &str) -> Vec<StaleReference> {
    let mut seen = std::collections::HashSet::new();
    let mut found = Vec::new();
    for file in files {
        // Resolving links also keeps one dotfile reached by two names from being listed twice.
        let Ok(real) = std::fs::canonicalize(file) else {
            continue;
        };
        if !real.is_file() || !seen.insert(real.clone()) {
            continue;
        }
        let Ok(bytes) = std::fs::read(&real) else {
            continue;
        };
        for (index, line) in String::from_utf8_lossy(&bytes).lines().enumerate() {
            if uses_legacy_dir(line, base) {
                found.push(StaleReference {
                    file: file.clone(),
                    line: index + 1,
                });
            }
        }
    }
    found
}

fn uses_legacy_dir(line: &str, base: &str) -> bool {
    shell_words(line)
        .iter()
        .any(|word| !only_matches_text(word) && names_legacy_dir(word, base))
}

/// Split a line into raw words (quotes kept), dropping a trailing comment.
fn shell_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(open) => {
                word.push(c);
                if c == open {
                    quote = None;
                } else if c == '\\' && open == '"' {
                    word.extend(chars.next());
                }
            }
            None => match c {
                '#' if word.is_empty() => break,
                '\\' => {
                    word.push(c);
                    word.extend(chars.next());
                }
                '"' | '\'' => {
                    word.push(c);
                    quote = Some(c);
                }
                c if c.is_whitespace() || "|&;()<>".contains(c) => {
                    if !word.is_empty() {
                        words.push(std::mem::take(&mut word));
                    }
                }
                _ => word.push(c),
            },
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// A `*…asx…` pattern or a `s#…asx…#…#` sed script inspects or rewrites a value that holds the
/// old path, as compatibility code for already-running processes does. It does not use the
/// directory.
fn only_matches_text(word: &str) -> bool {
    let bare = word.trim_start_matches(['"', '\'']);
    bare.starts_with('*')
        || bare
            .strip_prefix('s')
            .and_then(|rest| rest.chars().next())
            .is_some_and(|delimiter| "#|/,@!%".contains(delimiter))
}

/// Whether `word` contains `<config base>/asx` as a whole path component. The base may be
/// literal or spelled the way startup files do: `~/.config`, `${XDG_CONFIG_HOME:-$HOME/.config}`,
/// `Application\ Support`.
fn names_legacy_dir(word: &str, base: &str) -> bool {
    let plain: String = word
        .chars()
        .filter(|c| !matches!(c, '"' | '\'' | '\\' | '{' | '}'))
        .collect();
    let needle = format!("/{}", platform::LEGACY_CONFIG_DIR_NAME);
    plain.match_indices(&needle).any(|(at, _)| {
        let ends = plain[at + needle.len()..]
            .chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || "_-.".contains(c)));
        let parent = &plain[..at];
        ends && (parent.ends_with("/Application Support")
            || parent.ends_with("/.config")
            || parent.ends_with("$XDG_CONFIG_HOME")
            || (!base.is_empty() && parent.ends_with(base)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "/custom/base";

    #[test]
    fn finds_every_spelling_of_the_old_directory() {
        for line in [
            r#"  _root="${AAS_CONFIG_DIR:-$HOME/Library/Application Support/asx}""#,
            r#"  _root="${AAS_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/asx}""#,
            r#"export PATH="$HOME/.config/asx/shims:$PATH""#,
            r"path=(~/Library/Application\ Support/asx/shims $path)",
            r#"export CODEX_HOME="$XDG_CONFIG_HOME"/asx/profiles/x"#,
            r#"export CODEX_HOME="${XDG_CONFIG_HOME}/asx/profiles/x""#,
            "export PATH=/custom/base/asx/shims:$PATH",
            "[ -d ~/.config/asx ] && echo hi # comment",
        ] {
            assert!(uses_legacy_dir(line, BASE), "{line}");
        }
    }

    #[test]
    fn ignores_other_paths_and_comments() {
        for line in [
            "",
            r#"export PATH="$HOME/.config/aas/shims:$PATH""#,
            "# export PATH=~/.config/asx/shims:$PATH",
            "export PATH=/usr/bin # was ~/.config/asx/shims",
            "alias asx=aas",
            "cd ~/src/asx",
            "cat ~/.config/asx-notes ~/.config/asx.bak ~/.config/asxy",
            "cd ~/my.config/asx",
        ] {
            assert!(!uses_legacy_dir(line, BASE), "{line}");
        }
    }

    #[test]
    fn ignores_code_that_rewrites_the_old_path() {
        let block = r##"# aas: processes started before the asx -> aas state move hand old paths to their children.
for __aas_v in CLAUDE_CONFIG_DIR CODEX_HOME GROK_HOME PI_CODING_AGENT_DIR PATH; do
  eval "__aas_p=\${$__aas_v-}"
  case "$__aas_p" in *"Application Support/asx"*|*"/.config/asx"*)
    export "$__aas_v=$(printf %s "$__aas_p" | sed -E "s#(Application Support|/\\.config)/asx(/|:|\$)#\\1/aas\\2#g")" ;;
  esac
done
unset __aas_v __aas_p
[[ $PATH == *"$HOME/.config/asx/shims"* ]] && echo old
PATH=$(echo "$PATH" | sed 's#/.config/asx#/.config/aas#g')"##;
        for line in block.lines() {
            assert!(!uses_legacy_dir(line, BASE), "{line}");
        }
    }

    #[test]
    fn zsh_files_come_from_zdotdir_except_the_first_zshenv() {
        let files = startup_files(Path::new("/h"), Some(Path::new("/z")));
        for expected in ["/h/.zshenv", "/z/.zshenv", "/z/.zshrc.local", "/h/.bashrc"] {
            assert!(files.contains(&PathBuf::from(expected)), "{expected}");
        }
        assert!(!files.contains(&PathBuf::from("/h/.zshrc")));
        assert!(startup_files(Path::new("/h"), None).contains(&PathBuf::from("/h/.zshrc")));
    }

    #[test]
    fn scan_numbers_lines_and_skips_unreadable_and_repeated_files() {
        let dir = std::env::temp_dir().join(format!("aas-startup-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".bashrc")).unwrap();
        let rc = dir.join(".zshrc");
        std::fs::write(&rc, b"\xff\n\nPATH=~/.config/asx/shims:$PATH\n").unwrap();
        let files = [
            rc.clone(),
            rc.clone(),
            dir.join(".bashrc"),
            dir.join("none"),
        ];
        assert_eq!(
            scan(&files, BASE),
            vec![StaleReference { file: rc, line: 3 }]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
