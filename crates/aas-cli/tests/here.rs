//! `aas here`: a folder keeps to its accounts. Every CLI and login is a local fixture.
#![cfg(all(unix, debug_assertions))]

#[path = "../../../tests/test_program.rs"]
mod test_program;

use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

/// The Keychain as a directory: what is written can be read.
const SECURITY: &str = r#"
dir=$(dirname "$0")/items; mkdir -p "$dir"
if [ "$1" = -q ]; then
  read -r line
  service=$(printf '%s' "$line" | sed 's/^add-generic-password -s "\([^"]*\)".*/\1/')
  printf '%s' "$line" | sed 's/.* -X //' | xxd -r -p > "$dir/$service"
  exit
fi
[ "$1" = find-generic-password ] && [ -e "$dir/$3" ] && exec cat "$dir/$3"
exit 44
"#;

struct Fixture {
    dir: PathBuf,
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

impl Fixture {
    /// Three Claude accounts and two of Codex; none is active, and no server answers.
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("aas-here-{}", uuid::Uuid::new_v4()));
        for part in ["bin", "home/client/api", "home/mine"] {
            std::fs::create_dir_all(dir.join(part)).unwrap();
        }
        let f = Self {
            dir: dir.canonicalize().unwrap(),
        };
        f.program("security", SECURITY);
        // Says whose login it runs with.
        f.program(
            "claude",
            "sed -n 's/.*\"accessToken\":\"\\([^\"]*\\)\".*/ran \\1/p' \
             \"${CLAUDE_CONFIG_DIR:-$HOME/.claude}/.credentials.json\" 2>/dev/null || echo ran nobody; echo",
        );
        f.program(
            "codex",
            "sed -n 's/.*\"refresh_token\":\"\\([^\"]*\\)\".*/ran \\1/p' \"$CODEX_HOME/auth.json\"; echo",
        );
        let claude = |name: &str| {
            json!({"claudeAiOauth":{"accessToken":name,"refreshToken":format!("r-{name}"),
                "expiresAt":4_000_000_000_000i64}})
            .to_string()
        };
        // {"exp":4000000000}
        let jwt = "e30.eyJleHAiOjQwMDAwMDAwMDB9.sig";
        let codex = |name: &str| {
            json!({"tokens":{"access_token":jwt,"id_token":jwt,"refresh_token":name}}).to_string()
        };
        let account = |provider: &str, name: &str, credential: String| {
            json!({"provider":provider,"name":name,"addedAt":"2026-01-01",
                "profileType":"isolated","credential":credential})
        };
        let bundle = json!({"version":1,"accounts":[
            account("claude", "client", claude("client")),
            account("claude", "home", claude("home")),
            account("claude", "spare", claude("spare")),
            account("codex", "client.codex", codex("client.codex")),
            account("codex", "home.codex", codex("home.codex")),
        ]});
        std::fs::write(f.dir.join("bundle.json"), bundle.to_string()).unwrap();
        f.ok(
            "home",
            &["import", f.dir.join("bundle.json").to_str().unwrap()],
        );
        f
    }

    fn program(&self, name: &str, body: &str) {
        let path = self.dir.join("bin").join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        crate::test_program::settle(&path);
    }

    fn start(&self, program: &str, shims: bool, folder: &str, args: &[&str]) -> Output {
        self.command(program, shims, folder, args).output().unwrap()
    }

    fn command(&self, program: &str, shims: bool, folder: &str, args: &[&str]) -> Command {
        let bin = self.dir.join("bin");
        let shim_dir = self.dir.join("aas/shims");
        let first = if shims {
            format!("{}:", shim_dir.display())
        } else {
            String::new()
        };
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(self.dir.join(folder))
            .env_clear()
            .env("PATH", format!("{first}{}:/usr/bin:/bin", bin.display()))
            .env("HOME", self.dir.join("home"))
            .env("SHELL", "/bin/zsh")
            .env("TMPDIR", "/nowhere")
            .env("AAS_CONFIG_DIR", self.dir.join("aas"))
            .env("AAS_NO_KEYCHAIN", "1")
            .env("AAS_TEST_USAGE_BASE", "http://127.0.0.1:9")
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .stdin(Stdio::null());
        command
    }

    fn aas(&self, folder: &str, args: &[&str]) -> Output {
        self.start(env!("CARGO_BIN_EXE_aas"), false, folder, args)
    }

    fn ok(&self, folder: &str, args: &[&str]) -> String {
        let output = self.aas(folder, args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        text(&output)
    }

    /// Fails without starting an agent.
    fn refused(&self, folder: &str, args: &[&str]) -> String {
        let output = self.aas(folder, args);
        assert!(!output.status.success(), "{args:?}: {output:?}");
        assert!(!text(&output).contains("ran "), "{args:?}: {output:?}");
        text(&output)
    }

    /// Plain `claude` typed in a shell that has the shims.
    fn plain(&self, program: &str, folder: &str) -> Output {
        let shim = self.dir.join("aas/shims").join(program);
        crate::test_program::settle(&shim);
        self.start(shim.to_str().unwrap(), true, folder, &["hello"])
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn a_folder_runs_only_its_accounts() {
    let f = Fixture::new();
    f.ok("home", &["switch", "home.codex"]);
    let said = f.ok("home/client", &["here", "client", "--exec-only"]);
    assert!(said.contains("~/client and everything below it"), "{said}");
    assert!(said.contains("not limited here: codex"), "{said}");
    for folder in ["home/client", "home/client/api"] {
        // Usage is not available, and still no other account runs.
        let ran = f.ok(folder, &["exec", "claude"]);
        assert!(ran.contains("ran client"), "{ran}");
        let why = f.refused(folder, &["exec", "home"]);
        assert!(why.contains("aas exec home --anyway"), "{why}");
        f.refused(folder, &["exec", "client", "--fallback", "home"]);
        let ran = f.ok(folder, &["exec", "home", "--anyway"]);
        assert!(ran.contains("ran home"), "{ran}");
        let ran = f.ok(folder, &["exec", "home.codex"]);
        assert!(ran.contains("ran home.codex"), "{ran}");
    }
    // Elsewhere it runs only when named.
    f.ok("home", &["hide", "home"]);
    let ran = f.ok("home/mine", &["exec", "claude"]);
    assert!(ran.contains("ran spare"), "{ran}");
    let ran = f.ok("home/mine", &["exec", "client"]);
    assert!(ran.contains("ran client"), "{ran}");
}

/// A folder for a client's Claude account does not start the private Codex account by itself.
#[test]
fn a_folder_keeps_the_providers_it_does_not_name_to_its_owners() {
    let f = Fixture::new();
    let emails = |of: &[(&str, &str)]| {
        for (name, email) in of {
            f.ok("home", &["email", name, email]);
        }
    };
    emails(&[
        ("client", "me@client.example"),
        ("home", "me@home.example"),
        ("client.codex", "me@client.example"),
        ("home.codex", "me@home.example"),
    ]);
    f.ok("home", &["switch", "home.codex"]);
    f.ok("home", &["shim", "install"]);
    let there = "home/client/api";
    let said = f.ok("home/client", &["here", "client", "--exec-only"]);
    assert!(
        said.contains(
            "codex: picked only among those of client.example. By its name also runs: home.codex"
        ),
        "{said}"
    );
    // The folder's owner has one: it is picked, though the default one is another's.
    let ran = f.ok(there, &["exec", "codex"]);
    assert!(ran.contains("ran client.codex"), "{ran}");
    let ran = text(&f.plain("codex", there));
    assert!(ran.contains("ran client.codex"), "{ran}");
    let said = f.ok(there, &["status"]);
    assert!(
        said.contains("not home.codex, which is of home.example"),
        "{said}"
    );
    // Plain `codex` is said to keep to it or not, as plain `claude` is.
    let said = f.ok("home/client", &["here"]);
    assert!(
        said.contains("plain `claude` and `codex` do not keep to this yet"),
        "{said}"
    );
    // A conversation may be one of the default account: it is not opened on the client's.
    for go_on in [
        &["exec", "codex", "--", "resume", "--last"][..],
        &["exec", "codex", "exec", "resume", "--last"],
    ] {
        let why = f.refused(there, go_on);
        assert!(
            why.contains("the default codex account is of home.example")
                && why.contains("client.codex of client.example"),
            "{why}"
        );
    }
    let shim = f.dir.join("aas/shims/codex");
    let resumed = f.start(shim.to_str().unwrap(), true, there, &["resume", "--last"]);
    assert!(
        !resumed.status.success() && !text(&resumed).contains("ran "),
        "{resumed:?}"
    );
    f.ok("home", &["switch", "client.codex"]);
    let ran = f.ok(there, &["exec", "codex", "--", "resume", "--last"]);
    assert!(ran.contains("ran client.codex"), "{ran}");
    f.ok("home", &["switch", "home.codex"]);
    // One that is hidden is named, too.
    f.ok("home", &["hide", "client.codex"]);
    let why = f.refused(there, &["exec", "codex"]);
    assert!(why.contains("client.codex (hidden)"), "{why}");
    let said = f.ok(there, &["here"]);
    assert!(said.contains("codex: none is picked"), "{said}");
    f.ok("home", &["unhide", "client.codex"]);
    // Two owners: with the default account of one of them only that one's are picked.
    f.ok("home/client", &["here", "client", "home", "--exec-only"]);
    let ran = f.ok(there, &["exec", "codex"]);
    assert!(ran.contains("ran home.codex"), "{ran}");
    // With one of a third, aas does not choose between them.
    emails(&[
        ("home.codex", "me@third.example"),
        ("spare", "me@home.example"),
    ]);
    let why = f.refused(there, &["exec", "codex"]);
    assert!(why.contains("is of third.example"), "{why}");
    let said = f.ok(there, &["here"]);
    assert!(
        said.contains("the default one is of third.example"),
        "{said}"
    );
    emails(&[("home.codex", "me@home.example")]);
    f.ok("home", &["email", "spare", "--clear"]);
    f.ok("home/client", &["here", "client", "--exec-only"]);
    // What was said for the folder counts more than a word about all accounts.
    let said_file = f.dir.join("aas/together.json");
    let said = f.ok("home", &["owner", "--together"]);
    assert!(
        said.contains("Not for codex in ")
            && said.contains("client, which you gave to accounts of client.example"),
        "{said}"
    );
    for args in [
        &["exec", "codex"][..],
        &["exec", "codex", "exec", "hi"],
        &["exec", "codex", "--spread"],
    ] {
        let ran = f.ok(there, args);
        assert!(ran.contains("ran client.codex"), "{args:?}: {ran}");
    }
    let ran = text(&f.plain("codex", there));
    assert!(ran.contains("ran client.codex"), "{ran}");
    let said = f.ok(there, &["here"]);
    assert!(
        said.contains("codex: picked only among those of client.example"),
        "{said}"
    );
    // With none of the folder's owner a script stops, and the command that is named runs.
    emails(&[("client.codex", "you@home.example")]);
    for args in [
        &["exec", "codex"][..],
        &["exec", "codex", "exec", "hi"],
        &["exec", "codex", "exec", "resume", "--last"],
        &["exec", "codex", "--fallback", "spare", "--", "exec", "hi"],
    ] {
        let why = f.refused(there, args);
        assert!(
            why.contains("aas exec <account> --anyway"),
            "{args:?}: {why}"
        );
    }
    let plain = f.plain("codex", there);
    assert!(
        !plain.status.success() && !text(&plain).contains("ran "),
        "{plain:?}"
    );
    for args in [
        &["exec", "home.codex", "--anyway"][..],
        &["exec", "home.codex"],
        &["exec", "codex", "--anyway"],
    ] {
        let ran = f.ok(there, args);
        assert!(ran.contains("ran home.codex"), "{args:?}: {ran}");
    }
    // Elsewhere, and in a folder that is free, `--together` picks among all as before.
    for folder in ["home", "home/mine"] {
        let ran = f.ok(folder, &["exec", "codex", "exec", "hi"]);
        assert!(ran.contains("ran home.codex"), "{ran}");
    }
    // An account named for the folder is one of its accounts.
    f.ok(
        "home/client",
        &["here", "--shared", "home.codex", "--exec-only"],
    );
    let ran = f.ok(there, &["exec", "codex"]);
    assert!(ran.contains("ran home.codex"), "{ran}");
    let said = f.ok("home", &["owner", "--together"]);
    assert!(!said.contains("Not for"), "{said}");
    f.ok("home/client", &["here", "--clear"]);
    // Without a rule nothing is left out.
    let ran = f.ok(there, &["exec", "codex"]);
    assert!(ran.contains("ran home.codex"), "{ran}");
    f.ok("home/client", &["here", "client", "--exec-only"]);
    // Not where the owners leave nobody out.
    f.ok("home", &["hide", "home.codex"]);
    f.ok("home", &["hide", "client.codex"]);
    f.ok("home", &["hide", "spare"]);
    let said = f.ok("home", &["owner", "--together"]);
    assert!(!said.contains("Not for"), "{said}");
    for name in ["home.codex", "client.codex", "spare"] {
        f.ok("home", &["unhide", name]);
    }
    std::fs::remove_file(&said_file).unwrap();
    emails(&[("client.codex", "me@client.example")]);
    // Outside nothing changes.
    let ran = f.ok("home/mine", &["exec", "codex"]);
    assert!(ran.contains("ran home.codex"), "{ran}");
    let ran = text(&f.plain("codex", "home/mine"));
    assert!(ran.contains("ran home.codex"), "{ran}");

    // It has none: nothing starts, and what does is named.
    emails(&[("client.codex", "you@home.example")]);
    let why = f.refused(there, &["exec", "codex"]);
    for part in [
        "~/client is for accounts of client.example. There are",
        "home.codex of home.example",
        "aas exec <account>",
        "aas here <account>",
    ] {
        assert!(why.contains(part), "{part}: {why}");
    }
    let plain = f.plain("codex", there);
    assert!(
        !plain.status.success() && !text(&plain).contains("ran "),
        "{plain:?}"
    );
    let said = f.ok(there, &["here"]);
    assert!(
        said.contains("codex: none is picked, as this is for accounts of client.example"),
        "{said}"
    );
    let said = f.ok(there, &["candidates", "codex"]);
    assert_eq!(said.matches("other_owner").count(), 2, "{said}");
    // By its name each runs, with nothing more to say.
    for name in ["home.codex", "client.codex"] {
        for args in [&["exec", name][..], &[name]] {
            let ran = f.ok(there, args);
            assert_eq!(ran, f.ok("home/mine", args), "{args:?}");
            assert!(ran.contains(&format!("ran {name}")), "{ran}");
        }
    }
    let ran = f.ok(there, &["exec", "codex", "--anyway"]);
    assert!(ran.contains("ran home.codex"), "{ran}");

    // Without a default account the folder's owner is still the one that is named and picked.
    let active = f.dir.join("aas/.active.json");
    let default = std::fs::read(&active).unwrap();
    std::fs::remove_file(&active).unwrap();
    f.ok("home", &["owner", "client.codex", "client.example"]);
    let ran = f.ok(there, &["exec", "codex"]);
    assert!(ran.contains("ran client.codex"), "{ran}");
    f.ok("home", &["owner", "client.codex", "other"]);
    let why = f.refused(there, &["exec", "codex"]);
    assert!(why.contains("is for accounts of client.example."), "{why}");
    f.ok("home", &["owner", "client.codex", "--clear"]);
    std::fs::write(&active, default).unwrap();

    // No answer about all accounts opens the folder, whenever it was given.
    for before in ["true", "false"] {
        std::fs::write(&said_file, before).unwrap();
        f.refused(there, &["exec", "codex"]);
        let said = f.ok(there, &["here"]);
        assert!(said.contains("codex: none is picked"), "{said}");
    }

    // Named for the folder, it is one of its accounts.
    f.ok(
        "home/client",
        &[
            "here",
            "home.codex",
            "--shared",
            "home.codex",
            "--exec-only",
        ],
    );
    let ran = f.ok(there, &["exec", "codex"]);
    assert!(ran.contains("ran home.codex"), "{ran}");
    f.ok("home/client", &["here", "--clear"]);

    // An account whose email is not known says nothing about the others.
    f.ok("home", &["email", "client", "--clear"]);
    f.ok("home/client", &["here", "client", "--exec-only"]);
    let ran = f.ok(there, &["exec", "codex"]);
    assert!(ran.contains("ran home.codex"), "{ran}");
}

#[test]
fn an_account_is_picked_elsewhere_only_if_shared_and_never_when_it_is_the_last() {
    let f = Fixture::new();
    f.ok(
        "home/client",
        &["here", "client", "home", "spare", "--exec-only"],
    );
    let why = f.refused("home/mine", &["exec", "claude"]);
    assert!(why.contains("--shared"), "{why}");
    f.ok(
        "home/client",
        &["here", "client", "home", "--shared", "spare", "--exec-only"],
    );
    let ran = f.ok("home/mine", &["exec", "claude"]);
    assert!(ran.contains("ran spare"), "{ran}");
    f.ok("home/client", &["here", "--clear"]);
    f.ok("home/client", &["exec", "home"]);
}

#[test]
fn a_rule_survives_a_rename_and_fails_closed_after_a_removal() {
    let f = Fixture::new();
    f.ok("home/client", &["here", "client", "--exec-only"]);
    f.ok("home", &["rename", "client", "acme"]);
    let why = f.refused("home", &["remove", "acme"]);
    assert!(why.contains("aas remove claude acme --yes"), "{why}");
    let ran = f.ok("home/client", &["exec", "claude"]);
    assert!(ran.contains("ran client"), "{ran}");
    f.ok("home", &["remove", "acme", "--yes"]);
    f.refused("home/client", &["exec", "claude"]);
    std::fs::write(f.dir.join("aas/folders.json"), "{").unwrap();
    f.refused("home/client", &["exec", "claude"]);
    f.refused("home/client", &["exec", "home"]);
}

#[test]
fn the_plain_command_keeps_to_the_folder() {
    let f = Fixture::new();
    // Half a rule is not made unless that is what was asked for.
    let why = f.refused(
        "home/client",
        &["here", "client", "--shared", "client.codex"],
    );
    for choice in ["--setup", "--exec-only"] {
        let command = format!("aas here client --shared client.codex {choice}");
        assert!(why.contains(&command), "{why}");
    }
    assert!(f.ok("home", &["here", "--list"]).contains("No folder"));
    // No account is active yet, which must not let the bare CLI run past the rule.
    let said = f.ok(
        "home/client",
        &["here", "client", "client.codex", "--exec-only"],
    );
    assert!(said.contains("aas here --setup"), "{said}");
    let rc = f.dir.join("home/.zshrc");
    assert!(!rc.exists(), "changed without having been asked to");
    std::fs::write(&rc, "alias ll='ls -l'").unwrap();
    for _ in 0..2 {
        f.ok("home/mine", &["here", "--setup"]);
    }
    let startup = std::fs::read_to_string(&rc).unwrap();
    assert!(startup.starts_with("alias ll='ls -l'\n"), "{startup}");
    assert_eq!(startup.matches("export PATH=").count(), 1, "{startup}");
    let ran = text(&f.plain("claude", "home/client/api"));
    assert!(ran.contains("ran client\n"), "{ran}");
    f.ok("home", &["switch", "home"]);
    f.ok("home", &["switch", "home.codex"]);
    for (program, folder, whose) in [
        ("claude", "home/client/api", "client"),
        ("codex", "home/client/api", "client.codex"),
        ("claude", "home/mine", "home"),
        ("codex", "home/mine", "home.codex"),
    ] {
        let ran = text(&f.plain(program, folder));
        assert!(ran.contains(&format!("ran {whose}\n")), "{program}: {ran}");
    }
    // The default account, once it is kept for a folder, is not used outside it either.
    f.ok("home", &["switch", "client"]);
    let ran = text(&f.plain("claude", "home/mine"));
    assert!(!ran.contains("ran client") && ran.contains("ran "), "{ran}");
}

#[test]
fn a_shell_left_on_another_account_does_not_get_past_the_rule() {
    let f = Fixture::new();
    f.ok("home/client", &["here", "client", "--exec-only"]);
    let shim = f.dir.join("aas/shims/claude");
    crate::test_program::settle(&shim);
    let run = |account: &str, folder: &str| {
        let home = aas_core::naming::safe_profile_dir_name("claude", account);
        // As `eval "$(aas export <account>)"` leaves it.
        let output = f
            .command(shim.to_str().unwrap(), true, folder, &["hello"])
            .env("CLAUDE_CONFIG_DIR", f.dir.join("aas/profiles").join(home))
            .output()
            .unwrap();
        text(&output)
    };
    assert!(run("client", "home/client").contains("ran client\n"));
    assert!(run("home", "home/mine").contains("ran home\n"));
    let why = run("home", "home/client/api");
    assert!(
        !why.contains("ran ") && why.contains("claude/home"),
        "{why}"
    );
}

#[test]
fn an_import_does_not_replace_the_login_of_someone_else() {
    let f = Fixture::new();
    let bundle = |email: &str, token: &str| {
        let credential = json!({"claudeAiOauth":{"accessToken":token,"refreshToken":"r",
            "expiresAt":4_000_000_000_000i64}});
        let document = json!({"version":1,"accounts":[{"provider":"claude","name":"home",
            "addedAt":"2026-01-01","email":email,"credential":credential.to_string()}]});
        std::fs::write(f.dir.join("other.json"), document.to_string()).unwrap();
        text(&f.aas(
            "home",
            &["import", f.dir.join("other.json").to_str().unwrap()],
        ))
    };
    bundle("me@home.example", "mine");
    let said = bundle("you@home.example", "yours");
    assert!(said.contains("aas rename home"), "{said}");
    let ran = f.ok("home", &["exec", "home"]);
    assert!(ran.contains("ran mine"), "{ran}");
    // One's own, renewed on the other computer.
    bundle("me@home.example", "newer");
    let ran = f.ok("home", &["exec", "home"]);
    assert!(ran.contains("ran newer"), "{ran}");
}

#[test]
fn candidates_and_the_list_say_what_a_folder_keeps() {
    let f = Fixture::new();
    f.ok("home/client", &["here", "claude/client", "--exec-only"]);
    let inside = f.ok("home/client", &["candidates", "--provider", "claude"]);
    assert_eq!(inside.matches("not_for_this_folder").count(), 2, "{inside}");
    let outside = f.ok("home/mine", &["candidates", "--provider", "claude"]);
    assert_eq!(
        outside.matches("kept_for_another_folder").count(),
        1,
        "{outside}"
    );
    let list = f.ok("home/mine", &["list", "claude"]);
    assert!(list.contains("for ~/client"), "{list}");
    let why = f.refused("home/mine", &["here", "clent"]);
    assert!(why.contains("aas here client"), "{why}");
}

#[test]
fn a_switch_says_that_the_folder_does_not_follow_it() {
    let f = Fixture::new();
    f.ok("home/client", &["here", "client", "--exec-only"]);
    let told = "still goes by the folder: ~/client (client)";
    let said = f.ok("home/client", &["switch", "home"]);
    assert!(said.contains(told), "{said}");
    assert!(!f.ok("home/client", &["switch", "client"]).contains(told));
    assert!(!f.ok("home/mine", &["switch", "home"]).contains(told));
    // A folder that names no account of the provider is for its owner's all the same.
    f.ok("home", &["email", "client.codex", "me@client.example"]);
    f.ok("home", &["email", "home.codex", "me@home.example"]);
    f.ok("home", &["email", "client", "me@client.example"]);
    let said = f.ok("home/client", &["switch", "home.codex"]);
    assert!(
        said.contains("not home.codex, which is of home.example"),
        "{said}"
    );
    // The switch is done, whatever the rules are.
    std::fs::write(f.dir.join("aas/folders.json"), "{").unwrap();
    f.ok("home/client", &["switch", "client.codex"]);
}

#[test]
fn it_is_said_which_account_runs() {
    let f = Fixture::new();
    f.ok("home/client", &["here", "client", "--exec-only"]);
    f.ok("home", &["switch", "home"]);
    // The active account is not what runs in the folder, nor one that is kept for another.
    let said = f.ok("home/client", &["status"]);
    assert!(said.contains("only client"), "{said}");
    assert!(said.contains("plain `claude` is on home"), "{said}");
    assert!(said.contains("no account: "), "{said}");
    assert!(!f.ok("home/mine", &["status"]).contains("Here"));
    f.ok("home", &["switch", "client"]);
    let said = f.ok("home/mine", &["status"]);
    assert!(said.contains("not client, which is for ~/client"), "{said}");
    // One is left to pick, then none but the hidden active one.
    f.ok("home", &["switch", "home"]);
    f.ok("home", &["hide", "home"]);
    let said = f.ok("home/mine", &["exec", "claude"]);
    assert!(said.contains("aas: → claude/spare"), "{said}");
    f.ok("home", &["hide", "spare"]);
    let said = f.ok("home/mine", &["exec", "claude"]);
    assert!(
        said.contains("aas: → claude/home") && said.contains("hidden"),
        "{said}"
    );
}

#[test]
fn what_would_be_lost_or_misunderstood_stops_first() {
    let f = Fixture::new();
    f.ok("home", &["switch", "home"]);
    f.refused("home", &["remove", "home"]);
    f.refused("home", &["login", "claude"]);
    f.ok("home", &["exec", "home"]);
    f.refused("home", &["remove", "spare"]);
    f.ok("home", &["exec", "spare"]);
    f.ok("home", &["remove", "spare", "--yes"]);
    let why = f.refused("home", &["exec", "claud"]);
    assert!(why.contains("aas exec claude"), "{why}");
    // Options of aas on either side of the name; a mistyped one is not the agent's.
    for args in [
        &["exec", "--pick", "active", "claude"][..],
        &["exec", "claude", "--pick", "active"],
        &["exec", "--anyway", "home", "--", "-b"],
    ] {
        assert!(f.ok("home", args).contains("ran home"), "{args:?}");
    }
    let why = f.refused("home", &["exec", "claude", "--pik", "active"]);
    assert!(why.contains("--pick"), "{why}");
    f.ok("home", &["exec", "claude", "--", "--pik", "active"]);
    assert!(f.ok("home", &["exec", "--help"]).contains("--fallback"));
    // A terminal that `aas export` has put on another account.
    let output = f
        .command(env!("CARGO_BIN_EXE_aas"), false, "home", &["status"])
        .env(
            "CLAUDE_CONFIG_DIR",
            f.dir
                .join("aas/profiles")
                .join(aas_core::naming::safe_profile_dir_name("claude", "client")),
        )
        .output()
        .unwrap();
    assert!(
        text(&output).contains("this terminal is on client"),
        "{output:?}"
    );
    f.ok("home", &["switch", "home"]);
    let output = f
        .command(
            env!("CARGO_BIN_EXE_aas"),
            false,
            "home",
            &["switch", "client"],
        )
        .env(
            "CLAUDE_CONFIG_DIR",
            f.dir
                .join("aas/profiles")
                .join(aas_core::naming::safe_profile_dir_name("claude", "home")),
        )
        .output()
        .unwrap();
    assert!(text(&output).contains("stays on claude/home"), "{output:?}");
    let why = f.refused("home", &["login", "work", "claude"]);
    assert!(why.contains("aas login claude work"), "{why}");
    let why = f.refused("home", &["usage", "clent"]);
    assert!(why.contains("aas usage client"), "{why}");
    let why = f.refused("home", &["exec", "home", "--fallback", "clent"]);
    assert!(why.contains("--fallback client"), "{why}");
    let said = f.ok("home", &["switch", "home"]);
    assert!(said.contains("back: aas switch claude client"), "{said}");
    for command in ["exec", "switch"] {
        let why = f.refused("home", &[command]);
        assert!(
            why.contains("Which account?") && why.contains("home.codex"),
            "{why}"
        );
    }
    // Known from the last reading; one of a window that has ended since says nothing.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let cache = f.dir.join("aas/usage-cache.json");
    for (reset, says) in [(now + 3_600_000, true), (now - 1_000, false)] {
        let entry = json!({"fetchedAtMs":now - 60_000,"usage":{"headline":"","meters":[
            {"label":"5h","used_pct":96.0,"reset_ms":reset}],"notes":[]}});
        let file = json!({"version":1,"entries":{"claude/home":entry}});
        std::fs::write(&cache, file.to_string()).unwrap();
        let said = f.ok("home", &["exec", "home"]);
        assert_eq!(said.contains("nearly out: 5h 4% left"), says, "{said}");
    }
}

#[test]
fn a_kept_account_that_the_cli_is_signed_in_to_does_not_run_elsewhere() {
    let f = Fixture::new();
    let native = f.dir.join("home/.claude");
    std::fs::create_dir_all(&native).unwrap();
    let login = json!({"claudeAiOauth":{"accessToken":"native","refreshToken":"r-native",
        "expiresAt":4_000_000_000_000i64}});
    std::fs::write(native.join(".credentials.json"), login.to_string()).unwrap();
    f.ok("home", &["load", "claude", "native"]);
    f.ok("home/client", &["here", "native", "--setup"]);
    let ran = text(&f.plain("claude", "home/client"));
    assert!(ran.contains("ran native"), "{ran}");
    // Nothing was switched to, so no account is active.
    let ran = text(&f.plain("claude", "home/mine"));
    assert!(ran.contains("ran ") && !ran.contains("ran native"), "{ran}");
    // The CLI has renewed its login since, so the stored one is no longer the same.
    let renewed = login.to_string().replace("native", "renewed");
    std::fs::write(native.join(".credentials.json"), renewed).unwrap();
    let ran = text(&f.plain("claude", "home/mine"));
    assert!(
        ran.contains("ran ") && !ran.contains("ran renewed"),
        "{ran}"
    );
    // Signed out, the CLI may ask for a login of its own.
    std::fs::remove_file(native.join(".credentials.json")).unwrap();
    let ran = text(&f.plain("claude", "home/mine"));
    assert!(ran.contains("ran nobody"), "{ran}");
    // Rules that cannot be read stop it, too.
    std::fs::write(f.dir.join("aas/folders.json"), "{").unwrap();
    let stopped = f.plain("claude", "home/client");
    assert!(!stopped.status.success(), "{stopped:?}");
    assert!(!text(&stopped).contains("ran "), "{stopped:?}");
    assert!(text(&stopped).contains("✗"), "{stopped:?}");
}

#[test]
fn before_the_first_switch_the_owner_is_the_one_of_the_login_in_use() {
    let f = Fixture::new();
    let native = f.dir.join("home/.claude");
    std::fs::create_dir_all(&native).unwrap();
    let login = json!({"claudeAiOauth":{"accessToken":"native","refreshToken":"r-native",
        "expiresAt":4_000_000_000_000i64}});
    std::fs::write(native.join(".credentials.json"), login.to_string()).unwrap();
    f.ok("home", &["load", "claude", "native"]);
    f.ok("home", &["owner", "native", "company"]);
    let ran = f.ok("home", &["exec", "claude"]);
    assert!(ran.contains("ran native"), "{ran}");
    // Plain `claude` keeps the login it has.
    f.ok("home", &["shim", "install"]);
    let ran = text(&f.plain("claude", "home/mine"));
    assert!(ran.contains("ran native"), "{ran}");
    // Claude renewed its login, and nobody can be asked: it may be `native`, so nothing is picked.
    let renewed = login.to_string().replace("native", "renewed");
    std::fs::write(native.join(".credentials.json"), renewed).unwrap();
    let said = f.refused("home", &["exec", "claude"]);
    assert!(
        said.contains("cannot tell") && said.contains("native of company"),
        "{said}"
    );
    assert!(!said.contains("ran "), "{said}");
    assert!(f.ok("home", &["exec", "client"]).contains("ran client"));
    let said = f.ok("home", &["candidates", "claude"]);
    assert_eq!(said.matches("owner_unclear").count(), 4, "{said}");
    // The refresh token is still the same, so it is certainly `native`.
    let renewed = login.to_string().replace("\"native\"", "\"renewed\"");
    std::fs::write(native.join(".credentials.json"), renewed).unwrap();
    let said = f.ok("home", &["candidates", "claude"]);
    assert_eq!(said.matches("other_owner").count(), 3, "{said}");
    // An account that is signed out says nothing about the login in use.
    let signed_out = f.dir.join("aas/profiles/claude-spare/.credentials.json");
    assert!(signed_out.is_file());
    std::fs::write(&signed_out, r#"{"mcpOAuth":{}}"#).unwrap();
    let said = f.ok("home", &["candidates", "claude"]);
    assert_eq!(said.matches("other_owner").count(), 3, "{said}");
    let renewed = login.to_string().replace("native", "renewed");
    std::fs::write(native.join(".credentials.json"), renewed).unwrap();
    let said = f.refused("home", &["exec", "claude"]);
    assert!(said.contains("cannot tell"), "{said}");
    // It is in a Keychain that cannot be read, which is not the same as signed out.
    if cfg!(target_os = "macos") {
        std::fs::remove_file(native.join(".credentials.json")).unwrap();
        f.program("security", "exit 36");
        let said = f.refused("home", &["exec", "claude"]);
        assert!(
            said.contains("cannot tell") && !said.contains("ran "),
            "{said}"
        );
        f.program("security", SECURITY);
    }
    let renewed = login.to_string().replace("native", "renewed");
    std::fs::write(native.join(".credentials.json"), renewed).unwrap();
    // It is no other than `native` once each account is known to be of the same owner.
    for name in ["client", "home", "spare"] {
        f.ok("home", &["owner", name, "Company"]);
    }
    f.ok("home", &["exec", "claude"]);
    for name in ["client", "home", "spare"] {
        f.ok("home", &["owner", name, "--clear"]);
    }
    // Signed out: those without an owner belong together.
    std::fs::remove_file(native.join(".credentials.json")).unwrap();
    let ran = f.ok("home", &["exec", "claude"]);
    assert!(ran.contains("ran client"), "{ran}");
    for (name, owner) in [("client", "acme"), ("home", "me"), ("spare", "me")] {
        f.ok("home", &["owner", name, owner]);
    }
    let said = f.refused("home", &["exec", "claude"]);
    assert!(
        said.contains("client of acme") && said.contains("--anyway"),
        "{said}"
    );
}

#[test]
fn the_login_the_cli_has_is_kept_if_it_is_not_the_one_of_the_folder() {
    let f = Fixture::new();
    let home = f.dir.join("home");
    // Expired overnight: only what Claude Code noted says whose it is.
    let login =
        json!({"claudeAiOauth":{"accessToken":"mine","refreshToken":"r-mine","expiresAt":1}});
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::write(home.join(".claude/.credentials.json"), login.to_string()).unwrap();
    let noted = |folder: PathBuf, email: &str, organization: &str| {
        std::fs::create_dir_all(&folder).unwrap();
        let config = json!({"oauthAccount":{"emailAddress":email,"organizationUuid":organization}});
        std::fs::write(folder.join(".claude.json"), config.to_string()).unwrap();
    };
    f.ok("home/client", &["here", "client", "--setup"]);
    f.ok("home/client", &["exec", "client"]);
    let profile = f.dir.join("aas/profiles/claude-client");
    assert!(profile.is_dir());
    noted(profile, "me@client.example", "client-org");
    noted(home.clone(), "me@home.example", "home-org");
    let ran = text(&f.plain("claude", "home/mine"));
    assert!(ran.contains("ran mine"), "{ran}");
    // The folder's own account does not run here, though it can no longer be asked for either.
    noted(home, "me@client.example", "client-org");
    let ran = text(&f.plain("claude", "home/mine"));
    assert!(ran.contains("ran ") && !ran.contains("ran mine"), "{ran}");
}

#[test]
fn a_line_that_something_after_it_overrides_is_not_taken_for_set_up() {
    let f = Fixture::new();
    let startup = f.dir.join("home/.zshrc");
    f.ok("home/client", &["here", "client", "--setup"]);
    let mut text_now = std::fs::read_to_string(&startup).unwrap();
    text_now.push_str("export PATH=/somewhere:$PATH\n");
    std::fs::write(&startup, &text_now).unwrap();
    // A terminal that read it: aas's directory is there, but after the real CLI.
    let new_terminal = |args: &[&str]| {
        let mut command = f.command(env!("CARGO_BIN_EXE_aas"), false, "home/mine", args);
        let (bin, shims) = (f.dir.join("bin"), f.dir.join("aas/shims"));
        let path = format!("{}:{}:/usr/bin:/bin", bin.display(), shims.display());
        command.env("PATH", path).output().unwrap()
    };
    let refused = new_terminal(&["here", "home"]);
    assert!(!refused.status.success(), "{refused:?}");
    let again = new_terminal(&["here", "home", "--setup"]);
    assert!(again.status.success(), "{again:?}");
    let after = std::fs::read_to_string(&startup).unwrap();
    assert!(after.starts_with(&text_now), "{after}");
    assert!(after.trim_end().ends_with("shims:$PATH\""), "{after}");
    // It is the last line now: this terminal is older, or something else comes after it.
    let warned = new_terminal(&["here", "home", "--setup"]);
    assert!(warned.status.success(), "{warned:?}");
    let said = text(&warned);
    assert!(said.contains("such as another startup file"), "{said}");
    assert!(!said.contains("in every new terminal"), "{said}");
    assert_eq!(std::fs::read_to_string(&startup).unwrap(), after);
}

#[cfg(target_os = "macos")]
#[test]
fn a_login_shell_keeps_its_own_startup_file() {
    let f = Fixture::new();
    let own = f.dir.join("home/.profile");
    std::fs::write(&own, "export MINE=1\n").unwrap();
    let mut command = f.command(
        env!("CARGO_BIN_EXE_aas"),
        false,
        "home/client",
        &["here", "client", "--setup"],
    );
    let output = command.env("SHELL", "/bin/bash").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = std::fs::read_to_string(&own).unwrap();
    assert!(
        text.starts_with("export MINE=1\n") && text.contains("shims"),
        "{text}"
    );
    assert!(!f.dir.join("home/.bash_profile").exists());
}

#[test]
fn a_renewed_login_keeps_its_owner() {
    let f = Fixture::new();
    let home = f.dir.join("home");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    let login = |token: &str| {
        let login = json!({"claudeAiOauth":{"accessToken":token,"refreshToken":format!("r-{token}"),
            "expiresAt":4_000_000_000_000i64}});
        std::fs::write(home.join(".claude/.credentials.json"), login.to_string()).unwrap();
    };
    login("native");
    f.ok("home", &["load", "claude", "native"]);
    f.ok("home", &["owner", "native", "company"]);
    // What Claude Code noted at the sign-in says that it is none of the others.
    let config = |email: &str, organization: &str| {
        json!({"oauthAccount":{"emailAddress":email,"organizationUuid":organization}}).to_string()
    };
    for name in ["client", "home", "spare"] {
        let profile = f.dir.join(format!("aas/profiles/claude-{name}"));
        std::fs::create_dir_all(&profile).unwrap();
        let theirs = config(&format!("{name}@example.com"), "org-2");
        std::fs::write(profile.join(".claude.json"), theirs).unwrap();
    }
    std::fs::write(home.join(".claude.json"), config("n@example.com", "org-1")).unwrap();
    login("renewed");
    let output = text(&f.aas("home", &["exec", "claude"]));
    for name in ["client", "home", "spare"] {
        assert!(!output.contains(&format!("ran {name}")), "{output}");
    }
    let said = f.ok("home", &["candidates", "claude"]);
    let of = |name: &str| {
        let line = said
            .lines()
            .find(|line| line.contains(&format!("claude/{name}")));
        line.unwrap().to_string()
    };
    assert!(!of("native").contains("other_owner"), "{said}");
    assert!(of("home").contains("other_owner"), "{said}");
}

#[test]
fn an_owner_does_not_stand_for_hidden_accounts_or_an_account_of_its_name() {
    let f = Fixture::new();
    for name in ["client", "home", "client.codex"] {
        f.ok("home", &["owner", name, "acme"]);
    }
    f.ok("home", &["hide", "home"]);
    let said = f.ok("home/mine", &["here", "acme", "--exec-only"]);
    assert!(said.contains("left out, as hidden: home"), "{said}");
    let rules = std::fs::read_to_string(f.dir.join("aas/folders.json")).unwrap();
    assert!(!rules.contains("\"home\""), "{rules}");
    f.ok("home", &["rename", "client", "acme"]);
    let said = f.refused("home/client", &["here", "acme", "--exec-only"]);
    assert!(
        said.contains("claude/acme") && said.contains("client.codex"),
        "{said}"
    );
    f.ok("home/client", &["here", "claude/acme", "--exec-only"]);
}

#[test]
fn a_damaged_store_does_not_keep_the_bare_cli_from_starting() {
    let f = Fixture::new();
    std::fs::write(f.dir.join("aas/accounts.json"), "{").unwrap();
    let held = f.aas("home", &["here", "--holds", "claude"]);
    assert_eq!(held.status.code(), Some(0), "{held:?}");
}

#[test]
fn a_fallback_of_the_only_owner_account_says_what_to_name() {
    let f = Fixture::new();
    f.ok("home", &["switch", "home"]);
    f.ok("home", &["owner", "home", "me"]);
    let said = f.refused("home", &["exec", "claude", "--fallback", "home"]);
    assert!(said.contains("of me is left to start with"), "{said}");
}

#[test]
fn an_owner_before_its_account_is_told_the_order() {
    let f = Fixture::new();
    let said = f.refused("home", &["owner", "acme", "client"]);
    assert!(said.contains("aas owner client acme"), "{said}");
    // An owner may be called as an account is.
    f.ok("home", &["owner", "claude/client", "home"]);
    assert_eq!(f.ok("home", &["owner", "client"]).trim(), "home");
    let said = f.refused("home", &["owner", "clinet", "home"]);
    assert!(said.contains("not found: clinet"), "{said}");
}
