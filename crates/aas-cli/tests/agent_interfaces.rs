use serde_json::{json, Value};
use std::{path::PathBuf, process::Command};

#[cfg(unix)]
#[path = "../../../tests/test_program.rs"]
mod test_program;
/// Never the real Keychain, which `AAS_NO_KEYCHAIN` leaves to Claude's own login.
#[cfg(target_os = "macos")]
fn no_keychain(command: &mut Command, dir: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("no-keychain");
    let security = bin.join("security");
    if !security.exists() {
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(&security, "#!/bin/sh\nexit 44\n").unwrap();
        std::fs::set_permissions(&security, std::fs::Permissions::from_mode(0o700)).unwrap();
        crate::test_program::settle(&security);
    }
    let path = std::env::var("PATH").unwrap();
    command.env("PATH", format!("{}:{path}", bin.display()));
}

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("aas-agent-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let accounts: Vec<_> = [("codex", "primary"), ("codex", "backup"), ("kimi", "other")]
            .into_iter().map(|(provider, name)| json!({"provider":provider,"name":name,"addedAt":"2026-01-01","profileType":"isolated"})).collect();
        std::fs::write(
            dir.join("accounts.json"),
            json!({"version":1,"accounts":accounts}).to_string(),
        )
        .unwrap();
        Self(dir)
    }
    fn command(&self) -> Command {
        // A private HOME keeps the run off the real agent homes: `exec` links a profile's
        // shared state from the system home and records hook trust in its config.
        let home = self.0.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_aas"));
        cmd.env("AAS_CONFIG_DIR", &self.0)
            .env("AAS_NO_KEYCHAIN", "1")
            .env("HOME", &home)
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("GROK_HOME")
            .env_remove("PI_CODING_AGENT_DIR")
            // Run from inside an aas session, these would lead back to the real home and accounts.
            .env_remove("AAS_REAL_HOME")
            .env_remove("AAS_SHIM")
            .env_remove("AAS_SHIM_BIN")
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .env_remove("XAI_API_KEY")
            .env_remove("GROK_API_KEY")
            .env_remove("GROK_KEY")
            .env_remove("ZAI_API_KEY")
            .env_remove("ZAI_KEY")
            .env_remove("KIMI_API_KEY")
            .env_remove("KIMI_KEY")
            .env_remove("MOONSHOT_API_KEY")
            .env_remove("MOONSHOT_KEY");
        #[cfg(target_os = "macos")]
        no_keychain(&mut cmd, &home);
        if cfg!(windows) {
            // Windows does not take the home from a variable.
            for (name, dir) in [
                ("CODEX_HOME", ".codex"),
                ("CLAUDE_CONFIG_DIR", ".claude"),
                ("GROK_HOME", ".grok"),
                ("PI_CODING_AGENT_DIR", ".pi"),
            ] {
                cmd.env(name, home.join(dir));
            }
        }
        cmd
    }
    /// Add accounts, each with a synthetic `credential`.
    #[cfg(unix)]
    fn import(&self, accounts: Value) {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = self
            .command()
            .args(["import", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                json!({"version":1,"accounts":accounts})
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    /// The credential stored for `name`, or an empty string.
    #[cfg(unix)]
    fn credential(&self, name: &str) -> String {
        let output = self.command().args(["export", "--all"]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let bundle: Value = serde_json::from_slice(&output.stdout).unwrap();
        bundle["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|account| account["name"] == name)
            .and_then(|account| account["credential"].as_str())
            .unwrap_or_default()
            .to_string()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `AAS_NO_KEYCHAIN` moves aas's copy to a file, but Claude Code still keeps its own Keychain item for
/// the profile and reads that first.
#[cfg(target_os = "macos")]
mod claude_keychain_item {
    use super::*;
    use std::path::Path;

    /// One file per Keychain item, named after its service. `locked` makes every call fail.
    const SECURITY: &str = r#"#!/bin/sh
dir=$(dirname "$0")/items
echo "$*" >> "$dir/../arguments"
[ -e "$dir/locked" ] && exit 36
if [ "$1" = -q ]; then
  read -r line
  service=$(printf '%s' "$line" | sed 's/^add-generic-password -s "\([^"]*\)".*/\1/')
  then=
  [ -e "$dir/unwritable" ] && then=$(cat "$dir/unwritable")
  [ "$then" = refused ] && exit 36
  printf '%s' "$line" | sed 's/.* -X //' | xxd -r -p > "$dir/$service"
  [ "$then" = locked ] && : > "$dir/locked"
  [ -z "$then" ] || exit 36
  exit
fi
[ -e "$dir/$3" ] || exit 44
if [ "$1" = delete-generic-password ] && [ -e "$dir/undeletable" ]; then
  case $(cat "$dir/undeletable") in
    gone) rm "$dir/$3" ;;
    locked) : > "$dir/locked" ;;
  esac
  exit 36
fi
case $1 in
  find-generic-password) cat "$dir/$3" ;;
  delete-generic-password) rm "$dir/$3" ;;
esac
"#;

    struct Mac {
        fixture: Fixture,
        bin: PathBuf,
    }
    impl Mac {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;
            let fixture = Fixture::new();
            let bin = fixture.0.join("bin");
            std::fs::create_dir_all(bin.join("items")).unwrap();
            let security = bin.join("security");
            std::fs::write(&security, SECURITY).unwrap();
            std::fs::set_permissions(&security, std::fs::Permissions::from_mode(0o700)).unwrap();
            crate::test_program::settle(&security);
            Self { fixture, bin }
        }
        fn item(&self, name: &str) -> PathBuf {
            let home = self
                .fixture
                .0
                .join("profiles")
                .join(format!("claude-{name}"));
            self.bin
                .join("items")
                .join(aas_core::keychain::claude_keychain_service(Some(&home)))
        }
        fn run(&self, args: &[&str]) -> String {
            let output = self
                .command(args)
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stderr).unwrap() + &String::from_utf8(output.stdout).unwrap()
        }
        fn command(&self, args: &[&str]) -> Command {
            let mut command = self.fixture.command();
            let path = std::env::var("PATH").unwrap();
            command
                .env("PATH", format!("{}:{path}", self.bin.display()))
                .args(args);
            command
        }
        fn import(&self, name: &str, credential: &str) {
            let output = self.try_import(name, credential);
            assert!(output.status.success(), "{output:?}");
        }
        fn try_import(&self, name: &str, credential: &str) -> std::process::Output {
            let bundle = self.fixture.0.join("bundle.json");
            let account = json!({"provider":"claude","name":name,"addedAt":"2026-01-01",
                "profileType":"isolated","credential":credential});
            std::fs::write(
                &bundle,
                json!({"version":1,"accounts":[account]}).to_string(),
            )
            .unwrap();
            self.command(&["import", bundle.to_str().unwrap()])
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap()
        }
    }

    fn login(token: &str) -> Value {
        json!({"accessToken":token,"refreshToken":format!("r-{token}"),"expiresAt":4_000_000_000_000_i64})
    }
    fn document(token: &str) -> String {
        json!({ "claudeAiOauth": login(token) }).to_string()
    }
    fn read(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// Signing out may clear both places.
    #[test]
    fn a_login_in_the_file_is_moved_aside_before_signing_out_of_the_keychain() {
        let service = aas_core::keychain::claude_keychain_service(None);
        for in_file in [true, false] {
            let mac = Mac::new();
            mac.import("work", &document("first"));
            std::fs::write(mac.bin.join("items").join(&service), document("first")).unwrap();
            let file = mac.fixture.0.join("home/.claude/.credentials.json");
            if in_file {
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(&file, document("another")).unwrap();
            }
            let text = mac.run(&["remove", "claude", "work", "--yes"]);
            assert!(text.contains("AAS_SHIM=1 claude auth logout"), "{text}");
            let first = format!("first move this file aside: {}", file.display());
            assert_eq!(text.contains(&first), in_file, "{text}");
        }
    }

    /// After `aas export`, or inside `aas exec`, Claude Code would sign out that account instead.
    #[test]
    fn the_printed_sign_out_reaches_the_native_login_and_not_a_stored_account() {
        use std::os::unix::fs::PermissionsExt;
        let own_folder =
            std::env::temp_dir().join(format!("aas-own-claude-{}", std::process::id()));
        for (managed, token) in [(true, false), (true, true), (false, false)] {
            let mac = Mac::new();
            mac.import("work", &document("first"));
            mac.import("home", &document("other"));
            let folder = if managed {
                mac.fixture.0.join("profiles/claude-home")
            } else {
                own_folder.clone()
            };
            let service =
                aas_core::keychain::claude_keychain_service((!managed).then_some(&*own_folder));
            std::fs::write(mac.bin.join("items").join(service), document("first")).unwrap();
            let claude = mac.bin.join("claude");
            std::fs::write(
                &claude,
                "#!/bin/sh\necho \"${CLAUDE_CONFIG_DIR-native} ${CLAUDE_CODE_OAUTH_TOKEN-none} \
                 $AAS_SHIM $*\"\n",
            )
            .unwrap();
            std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();
            crate::test_program::settle(&claude);

            let in_shell = |mut command: Command| {
                command.env("CLAUDE_CONFIG_DIR", &folder);
                if token {
                    command.env("CLAUDE_CODE_OAUTH_TOKEN", "t");
                }
                let output = command.output().unwrap();
                assert!(output.status.success(), "{output:?}");
                String::from_utf8(output.stderr).unwrap()
                    + &String::from_utf8(output.stdout).unwrap()
            };
            let text = in_shell(mac.command(&["remove", "claude", "work", "--yes"]));
            let printed = text
                .split_once("sign out for good with: ")
                .and_then(|(_, rest)| rest.lines().next())
                .unwrap_or_else(|| panic!("{text}"));
            assert!(
                text.contains("keep it with: aas load claude <new-name>"),
                "{text}"
            );
            let place = if managed {
                "native".to_string()
            } else {
                own_folder.display().to_string()
            };
            let mut shell = Command::new("/bin/sh");
            shell
                .args(["-c", printed])
                .env("PATH", format!("{}:/usr/bin:/bin", mac.bin.display()));
            assert_eq!(
                in_shell(shell).trim(),
                format!("{place} none 1 auth logout")
            );
        }
    }

    #[test]
    fn a_switch_leaves_the_mcp_logins_in_the_native_item() {
        let mac = Mac::new();
        mac.import("work", &document("first"));
        mac.import("home", &document("other"));
        let service = aas_core::keychain::claude_keychain_service(None);
        let native = mac.bin.join("items").join(service);
        for size in [100, 4000] {
            let logins = json!({"server":{"accessToken":"m".repeat(size)}});
            let item = json!({"claudeAiOauth":login("first"),"mcpOAuth":logins});
            std::fs::write(&native, item.to_string()).unwrap();
            mac.run(&["switch", "claude", "home"]);
            // Too long for the Keychain tool: all of it is in the file, which Claude reads next.
            let file = mac.fixture.0.join("home/.claude/.credentials.json");
            assert_eq!(native.exists(), size == 100);
            let now = read(if size == 100 { &native } else { &file });
            assert_eq!(
                now,
                json!({"claudeAiOauth":login("other"),"mcpOAuth":logins})
            );
            assert_eq!(mac.fixture.credential("work"), document("first"));
            assert_eq!(mac.fixture.credential("home"), document("other"));
        }
        // Other users of the machine can see the arguments of a program.
        let arguments = std::fs::read_to_string(mac.bin.join("arguments")).unwrap();
        assert!(arguments.contains("find-generic-password"), "{arguments}");
        for text in ["mmmm", "6d6d6d6d", "accessToken"] {
            assert!(!arguments.contains(text), "{arguments}");
        }
    }

    /// Claude can leave a copy in the Keychain and another in the file.
    #[test]
    fn a_failed_switch_leaves_both_native_copies() {
        let service = aas_core::keychain::claude_keychain_service(None);
        for (marker_fails, size) in [(true, 1), (true, 4000), (false, 4000)] {
            let mac = Mac::new();
            mac.import("work", &document("first"));
            mac.import("home", &document("other"));
            let item = mac.bin.join("items").join(&service);
            let file = mac.fixture.0.join("home/.claude/.credentials.json");
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            // Too long for the Keychain tool, a switch also has to delete the item.
            let in_item = json!({"claudeAiOauth":login("first"),
                "mcpOAuth":{"item":{"accessToken":"m".repeat(size)}}});
            let in_file = json!({"mcpOAuth":{"file":{"accessToken":"m"}}});
            std::fs::write(&item, in_item.to_string()).unwrap();
            std::fs::write(&file, in_file.to_string()).unwrap();
            if marker_fails {
                std::fs::write(mac.fixture.0.join(".active.json"), "{broken").unwrap();
            } else {
                std::fs::write(mac.bin.join("items/undeletable"), "").unwrap();
            }
            let output = mac
                .command(&["switch", "claude", "home"])
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert!(!output.status.success(), "{output:?}");
            assert_eq!(read(&item), in_item, "{output:?}");
            assert_eq!(read(&file), in_file, "{output:?}");
            if !marker_fails {
                let marker = read(&mac.fixture.0.join(".active.json"));
                assert!(marker.get("claude").is_none(), "{marker}");
            }
        }
    }

    /// The Keychain tool can fail after it deleted the item, or leave it unknown whether it did.
    #[test]
    fn a_switch_that_cannot_tell_whether_the_item_is_left_keeps_the_file() {
        let service = aas_core::keychain::claude_keychain_service(None);
        for (then, succeeds) in [("gone", true), ("locked", false)] {
            let mac = Mac::new();
            mac.import("work", &document("first"));
            mac.import("home", &document("other"));
            let item = mac.bin.join("items").join(&service);
            let file = mac.fixture.0.join("home/.claude/.credentials.json");
            let logins = json!({"item":{"accessToken":"m".repeat(4000)}});
            let in_item = json!({"claudeAiOauth":login("first"),"mcpOAuth":logins});
            std::fs::write(&item, in_item.to_string()).unwrap();
            std::fs::write(mac.bin.join("items/undeletable"), then).unwrap();
            let output = mac
                .command(&["switch", "claude", "home"])
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert_eq!(output.status.success(), succeeds, "{output:?}");
            // It can be the only copy of the MCP logins.
            assert_eq!(
                read(&file),
                json!({"claudeAiOauth":login("other"),"mcpOAuth":logins}),
                "{output:?}"
            );
            assert_eq!(item.exists(), !succeeds);
            let marker = read(&mac.fixture.0.join(".active.json"));
            let active = marker.get("claude").and_then(Value::as_str);
            assert_eq!(active, succeeds.then_some("home"), "{marker}");
        }
    }

    /// The active account is the one whose login Claude uses, also when a step of the switch fails.
    #[test]
    fn a_switch_that_reports_an_error_marks_the_account_claude_uses() {
        use std::os::unix::fs::PermissionsExt;
        let service = aas_core::keychain::claude_keychain_service(None);
        let mut wrong = Vec::new();
        for (then, switched, file_stays) in [
            ("written", true, false),
            ("undeletable file", true, true),
            ("refused", false, true),
            ("locked", false, true),
        ] {
            let mac = Mac::new();
            mac.import("work", &document("first"));
            mac.import("home", &document("other"));
            mac.run(&["switch", "claude", "work"]);
            let item = mac.bin.join("items").join(&service);
            let file = mac.fixture.0.join("home/.claude/.credentials.json");
            let folder = file.parent().unwrap();
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(&file, document("first")).unwrap();
            let mode = |mode| {
                std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap()
            };
            if then == "undeletable file" {
                mode(0o500);
            } else {
                std::fs::write(mac.bin.join("items/unwritable"), then).unwrap();
            }
            let output = mac
                .command(&["switch", "claude", "home"])
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            mode(0o700);

            let in_item = if then == "refused" { "first" } else { "other" };
            assert_eq!(read(&item)["claudeAiOauth"], login(in_item), "{then}");
            let marker = read(&mac.fixture.0.join(".active.json"));
            let text = String::from_utf8(output.stderr).unwrap();
            // Only with the Keychain locked can nobody tell which login Claude uses.
            let unsure = text.contains("could not be read back");
            if output.status.success() != switched
                || marker["claude"] != if switched { "home" } else { "work" }
                || file.exists() != file_stays
                || unsure != (then == "locked")
            {
                wrong.push(format!("{then}: {marker} {text}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Inside `aas exec`, a plain `claude` would renew that account and not the expired login.
    #[test]
    fn the_printed_renewal_starts_claude_on_the_native_login() {
        use std::os::unix::fs::PermissionsExt;
        let mac = Mac::new();
        mac.import("work", &document("first"));
        mac.import("home", &document("other"));
        let native = mac.fixture.0.join("home/.claude");
        std::fs::create_dir_all(&native).unwrap();
        let mut expired = login("expired");
        expired["expiresAt"] = json!(1);
        std::fs::write(
            native.join(".credentials.json"),
            json!({ "claudeAiOauth": expired }).to_string(),
        )
        .unwrap();
        let claude = mac.bin.join("claude");
        std::fs::write(
            &claude,
            "#!/bin/sh\necho \"${CLAUDE_CONFIG_DIR-native} $AAS_SHIM $#\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();
        crate::test_program::settle(&claude);

        let folder = mac.fixture.0.join("profiles/claude-home");
        let output = mac
            .command(&["switch", "claude", "work"])
            .env("CLAUDE_CONFIG_DIR", &folder)
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success(), "{text}");
        let printed = text
            .split_once("cannot be looked up: start `")
            .and_then(|(_, rest)| rest.split('`').next())
            .unwrap_or_else(|| panic!("{text}"));
        let shell = Command::new("/bin/sh")
            .args(["-c", printed])
            .env("PATH", format!("{}:/usr/bin:/bin", mac.bin.display()))
            .env("CLAUDE_CONFIG_DIR", &folder)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(shell.stdout).unwrap(), "native 1 0\n");
    }

    #[test]
    fn follows_a_new_login_and_keeps_the_rest() {
        let mac = Mac::new();
        mac.import("work", &document("first"));
        assert!(!mac.item("work").exists(), "aas must not create one");

        let old = json!({"claudeAiOauth":login("first"),"mcpOAuth":{"server":"kept"}});
        std::fs::write(mac.item("work"), old.to_string()).unwrap();
        mac.import("work", &document("second"));
        let item = read(&mac.item("work"));
        assert_eq!(item["claudeAiOauth"], login("second"));
        assert_eq!(item["mcpOAuth"]["server"], "kept");

        // A session renewed it since. Storing what aas already has must not bring the old one back.
        let mut renewed = login("renewed");
        renewed["expiresAt"] = json!(5_000_000_000_000_i64);
        let item = json!({"claudeAiOauth":renewed}).to_string();
        std::fs::write(mac.item("work"), item).unwrap();
        mac.import("work", &document("second"));
        assert_eq!(read(&mac.item("work"))["claudeAiOauth"], renewed);

        // An item that kept an older login, as earlier versions left it, is put right.
        let mut older = login("older");
        older["expiresAt"] = json!(3_000_000_000_000_i64);
        let item = json!({"claudeAiOauth":older,"mcpOAuth":"x".repeat(1900)}).to_string();
        std::fs::write(mac.item("work"), item).unwrap();
        mac.import("work", &document("second"));
        // Too long for the Keychain tool: all of it is in the file, which Claude reads next.
        assert!(!mac.item("work").exists());
        let stored: Value = serde_json::from_str(&mac.fixture.credential("work")).unwrap();
        assert_eq!(stored["claudeAiOauth"], login("second"));
        assert_eq!(stored["mcpOAuth"], "x".repeat(1900));

        // A long-lived token has no place in Claude's item, so the replaced login goes.
        std::fs::write(mac.item("work"), document("second")).unwrap();
        let long_lived = json!({"type":"claude-code-oauth-token","token":"t"}).to_string();
        mac.import("work", &long_lived);
        assert!(!mac.item("work").exists());
    }

    #[test]
    fn moves_with_a_rename_and_goes_with_the_account() {
        let mac = Mac::new();
        mac.import("work", &document("first"));
        std::fs::write(mac.item("work"), document("renewed")).unwrap();
        // Left by an earlier version when an account of that name was removed.
        std::fs::write(mac.item("home"), document("removed")).unwrap();
        mac.run(&["rename", "work", "home"]);
        assert!(!mac.item("work").exists());
        assert_eq!(read(&mac.item("home"))["claudeAiOauth"], login("renewed"));

        std::fs::remove_file(mac.item("home")).unwrap();
        std::fs::write(mac.item("again"), document("removed")).unwrap();
        mac.run(&["rename", "home", "again"]);
        assert!(!mac.item("again").exists(), "a removed account's login");

        std::fs::write(mac.item("again"), document("first")).unwrap();
        mac.run(&["remove", "again", "--yes"]);
        assert!(!mac.item("again").exists());
    }

    #[test]
    fn that_cannot_be_opened_is_named() {
        let mac = Mac::new();
        mac.import("work", &document("first"));
        std::fs::write(mac.item("work"), document("first")).unwrap();
        std::fs::write(mac.bin.join("items/locked"), "").unwrap();
        let service = mac.item("work");
        let service = service.file_name().unwrap().to_str().unwrap();
        let bundle = mac.fixture.0.join("bundle.json");
        let output = mac.run(&["import", bundle.to_str().unwrap()]);
        assert!(output.contains(service), "{output}");
        let output = mac.run(&["remove", "work", "--yes"]);
        assert!(output.contains(service), "{output}");
        assert!(!mac.run(&["list"]).contains("work"));
    }

    /// Only a debug build can be sent to a server of ours.
    #[cfg(debug_assertions)]
    mod missed_by_a_renewal {
        use super::*;
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::os::unix::process::ExitStatusExt;
        use std::process::Stdio;

        /// Accounts with an expired login, and a Keychain locked since.
        fn locked(names: &[&str]) -> Mac {
            let mac = Mac::new();
            for name in names {
                let mut old = login("old");
                old["expiresAt"] = json!(1);
                let old = json!({ "claudeAiOauth": old }).to_string();
                mac.import(name, &old);
                std::fs::write(mac.item(name), old).unwrap();
            }
            std::fs::write(mac.bin.join("items/locked"), "").unwrap();
            mac
        }
        fn command(mac: &Mac, server: &TcpListener, args: &[&str]) -> Command {
            let mut command = mac.command(args);
            let url = format!("http://{}/token", server.local_addr().unwrap());
            command
                .env("AAS_TEST_CLAUDE_TOKEN_URL", url)
                .env_remove("ALL_PROXY")
                .env_remove("all_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("http_proxy")
                .env_remove("NO_PROXY")
                .env_remove("no_proxy")
                // Nothing else, such as a usage check, may reach the network.
                .env("HTTPS_PROXY", "http://127.0.0.1:9")
                .env("https_proxy", "http://127.0.0.1:9")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            command
        }
        /// Wait for a renewal to ask for its new login.
        fn asked(server: &TcpListener) -> TcpStream {
            let limit = std::time::Duration::from_secs(30);
            let began = std::time::Instant::now();
            server.set_nonblocking(true).unwrap();
            let mut stream = loop {
                match server.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) => assert!(began.elapsed() < limit, "no renewal: {error}"),
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            };
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(limit)).unwrap();
            let mut request = Vec::new();
            while !String::from_utf8_lossy(&request).contains("r-old") {
                let mut part = [0; 1024];
                let read = stream.read(&mut part).unwrap();
                assert!(read > 0, "the request ended early");
                request.extend_from_slice(&part[..read]);
            }
            stream
        }
        fn answer(mut stream: TcpStream) {
            let body = json!({"access_token":"new","refresh_token":"r-new","expires_in":3600});
            let body = body.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        fn service(mac: &Mac, name: &str) -> String {
            let item = mac.item(name);
            item.file_name().unwrap().to_str().unwrap().to_owned()
        }

        #[test]
        fn is_named_before_the_agent_starts() {
            use std::os::unix::fs::PermissionsExt;
            // Named, and picked among several.
            for (names, target) in [(&["work"][..], "work"), (&["work", "home"], "claude")] {
                let mac = locked(names);
                let agent = mac.bin.join("claude");
                std::fs::write(&agent, "#!/bin/sh\necho the agent runs >&2\n").unwrap();
                std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o700)).unwrap();
                crate::test_program::settle(&agent);
                let active = json!({"claude":"work"}).to_string();
                std::fs::write(mac.fixture.0.join(".active.json"), active).unwrap();
                let server = TcpListener::bind("127.0.0.1:0").unwrap();
                let child = command(&mac, &server, &["exec", target]).spawn().unwrap();
                for _ in names {
                    answer(asked(&server));
                }
                let output = child.wait_with_output().unwrap();
                let text = String::from_utf8_lossy(&output.stderr);
                let agent = text
                    .find("the agent runs")
                    .unwrap_or_else(|| panic!("{text}"));
                for name in names {
                    let service = service(&mac, name);
                    assert_eq!(text.matches(&service).count(), 1, "{text}");
                    assert!(text.find(&service).unwrap() < agent, "{text}");
                    assert!(mac.fixture.credential(name).contains("r-new"));
                }
            }
        }

        #[test]
        fn is_named_although_a_signal_ends_aas() {
            let mac = locked(&["work"]);
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let child = command(&mac, &server, &["refresh", "work"])
                .spawn()
                .unwrap();
            let request = asked(&server);
            // Like Ctrl+C, but never ignored from the start, as SIGINT is under `cargo test &`.
            // SAFETY: the child has not been waited for, so its id is still its own.
            assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
            // Let it arrive before the answer does.
            std::thread::sleep(std::time::Duration::from_millis(200));
            answer(request);
            let output = child.wait_with_output().unwrap();
            assert_eq!(output.status.signal(), Some(libc::SIGTERM), "{output:?}");
            let text = String::from_utf8_lossy(&output.stderr);
            assert_eq!(text.matches(&service(&mac, "work")).count(), 1, "{text}");
            assert!(mac.fixture.credential("work").contains("r-new"));
        }
    }

    /// The item may hold a login that a session renewed and that is stored nowhere else.
    #[test]
    fn survives_an_import_that_fails() {
        let mac = Mac::new();
        mac.import("work", &document("first"));
        std::fs::write(mac.item("work"), document("renewed")).unwrap();
        std::fs::write(mac.item("new"), document("only here")).unwrap();
        // The account list is copied here before it changes, so now it cannot be saved.
        let backup = mac.fixture.0.join("accounts.json.bak");
        let _ = std::fs::remove_file(&backup);
        std::fs::create_dir_all(backup.join("in the way")).unwrap();
        for name in ["work", "new"] {
            let output = mac.try_import(name, &document("imported"));
            let error = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(error.contains("account rollback"), "{output:?}");
        }
        assert_eq!(mac.fixture.credential("work"), document("first"));
        assert_eq!(read(&mac.item("work"))["claudeAiOauth"], login("renewed"));
        assert_eq!(read(&mac.item("new"))["claudeAiOauth"], login("only here"));
    }

    /// The temporary profile a login runs in has an item of its own.
    #[test]
    fn of_a_finished_login_is_not_left_behind() {
        use std::os::unix::fs::PermissionsExt;
        let mac = Mac::new();
        let claude = mac.bin.join("claude");
        let script = format!(
            "#!/bin/sh\nhash=$(printf '%s' \"$CLAUDE_CONFIG_DIR\" | shasum -a 256 | cut -c1-8)\n\
             printf '%s' '{}' > \"{}/items/Claude Code-credentials-$hash\"\n",
            document("fresh"),
            mac.bin.display()
        );
        std::fs::write(&claude, script).unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();
        crate::test_program::settle(&claude);
        mac.command(&["login", "claude", "work"])
            // The profile lookup must not reach the network.
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .output()
            .unwrap();
        assert!(mac.fixture.credential("work").contains("fresh"));
        let items: Vec<_> = std::fs::read_dir(mac.bin.join("items"))
            .unwrap()
            .map(|item| item.unwrap().file_name())
            .collect();
        assert!(items.is_empty(), "{items:?}");
    }
}

/// What another machine left behind: a 429 read as 100% whose Retry-After runs to the reset.
#[test]
fn a_reading_held_by_a_429_is_dated_and_marked_uncertain() {
    const HOUR: i64 = 3_600_000;
    let fixture = Fixture::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let entry = |used: f64, age: i64| json!({"fetchedAtMs":now - age,"usage":{"headline":"test","plan":null,"meters":[{"label":"7d","used_pct":used,"reset_ms":now + 77 * HOUR}],"notes":[],"error":null}});
    std::fs::write(
        fixture.0.join("usage-cache.json"),
        json!({"version":1,"entries":{"codex/primary":entry(100.0, 38 * HOUR),"codex/backup":entry(29.0, 60_000)}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        fixture.0.join("usage-backoff.json"),
        json!({"version":2,"entries":{"codex/primary":{"until_ms":now + 77 * HOUR,"recorded_at_ms":now - 38 * HOUR}}}).to_string(),
    )
    .unwrap();
    let run = |args: &[&str]| {
        let output = fixture.command().args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };

    let table = run(&["usage", "codex"]);
    assert!(table.contains("~100% used"), "{table}");
    assert!(
        table.contains("(1d 14h ago); may have changed since"),
        "{table}"
    );
    assert!(table.contains("  29% used"), "{table}");

    let usage: Value = serde_json::from_str(&run(&["usage", "codex", "--json"])).unwrap();
    let candidates: Value =
        serde_json::from_str(&run(&["candidates", "--provider", "codex", "--json"])).unwrap();
    assert_eq!(usage["worstRemainingPct"], 0.0);
    assert_eq!(usage["worstRemainingUncertain"], true);
    assert_eq!(usage["worstConfirmedRemainingPct"], 71.0);
    for response in [usage, candidates] {
        for account in response["accounts"].as_array().unwrap() {
            assert_eq!(
                account["uncertain"],
                account["name"] == "primary",
                "{account}"
            );
        }
    }
}

/// A long-lived Claude account measures again an hour after its last probe although Retry-After
/// still has days to run. Requests go to a local proxy that refuses them, so nothing leaves.
#[test]
fn a_long_lived_account_held_by_a_429_is_measured_again_hourly() {
    use std::io::{Read, Write};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    const MINUTE: i64 = 60_000;
    const DAY: i64 = 24 * 60 * MINUTE;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            seen.fetch_add(1, Ordering::SeqCst);
            let _ = stream.read(&mut [0; 1024]);
            let _ = stream.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n");
        }
    });

    let fixture = Fixture::new();
    let run = |args: &[&str], input: &str| {
        let mut command = fixture.command();
        for name in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
            command.env(name, &proxy);
        }
        let mut child = command
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let long_lived = r#"{"type":"claude-code-oauth-token","token":"synthetic-token"}"#;
    let oauth =
        r#"{"claudeAiOauth":{"accessToken":"synthetic","refreshToken":"synthetic","expiresAt":1}}"#;
    let account = |name: &str, credential: &str| json!({"provider":"claude","name":name,"addedAt":"2026-01-01T00:00:00Z","profileType":"isolated","credential":credential});
    run(
        &["import", "-"],
        &json!({"version":1,"accounts":[account("due", long_lived),account("waiting", long_lived),account("signed-in", oauth)]}).to_string(),
    );

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let reading = |age: i64| json!({"fetchedAtMs":now - age,"usage":{"headline":"long-lived token","plan":null,"meters":[{"label":"7d","used_pct":100.0,"reset_ms":now + 3 * DAY}],"notes":["Inference probe was rate limited (HTTP 429); usage read from response headers. Automatic refresh respects Retry-After."],"error":null}});
    let gate = |age: i64| json!({"until_ms":now + 3 * DAY,"recorded_at_ms":now - age});
    let gates = fixture.0.join("usage-backoff.json");
    std::fs::write(
        fixture.0.join("usage-cache.json"),
        json!({"version":1,"entries":{"claude/due":reading(2 * DAY),"claude/waiting":reading(30 * MINUTE),"claude/signed-in":reading(2 * DAY)}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        &gates,
        json!({"version":2,"entries":{"claude/due":gate(2 * DAY),"claude/waiting":gate(30 * MINUTE),"claude/signed-in":gate(2 * DAY)}}).to_string(),
    )
    .unwrap();
    requests.store(0, Ordering::SeqCst);

    let usage: Value = serde_json::from_str(&run(&["usage", "claude", "--json"], "")).unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 1, "{usage}");
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&gates).unwrap()).unwrap();
    let gate = |name: &str| &saved["entries"][format!("claude/{name}")];
    // The attempt is recorded even though it failed, and does not shorten the provider's wait.
    assert!(gate("due")["recorded_at_ms"].as_i64().unwrap() >= now);
    assert!((gate("due")["until_ms"].as_i64().unwrap() - now - 3 * DAY).abs() < MINUTE);
    assert_eq!(gate("waiting")["recorded_at_ms"], now - 30 * MINUTE);
    assert_eq!(gate("signed-in")["recorded_at_ms"], now - 2 * DAY);

    let notes = |name: &str| {
        let account = usage["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|account| account["name"] == name)
            .unwrap();
        assert_eq!(account["meters"][0]["usedPct"], 100.0, "{account}");
        assert_eq!(account["uncertain"], true, "{account}");
        account["notes"].to_string()
    };
    notes("due");
    let waiting = notes("waiting");
    assert!(
        waiting.contains("retry in 29m.") || waiting.contains("retry in 30m."),
        "{waiting}"
    );
    assert!(!waiting.contains("Inference probe"), "{waiting}");
    assert!(
        notes("signed-in").contains("retry in 2d 23h.")
            || notes("signed-in").contains("retry in 3d")
    );

    // Every later automatic call waits another hour once the short failure cache has passed.
    let cache = fixture.0.join("usage-cache.json");
    let mut saved: Value = serde_json::from_str(&std::fs::read_to_string(&cache).unwrap()).unwrap();
    assert!(saved["failures"]["claude/due"].is_object(), "{saved}");
    saved["failures"] = json!({});
    std::fs::write(&cache, saved.to_string()).unwrap();
    run(&["usage", "claude", "--json"], "");
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

/// A probe that hangs must not make `aas exec <provider>` time out and ignore the account beside it.
#[test]
fn a_hanging_recheck_does_not_hold_up_the_other_accounts() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = requests.clone();
    std::thread::spawn(move || {
        // Accept and never answer.
        let mut held = Vec::new();
        for stream in listener.incoming() {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            held.push(stream);
        }
    });
    let fixture = Fixture::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    const DAY: i64 = 86_400_000;
    let run = |args: &[&str], input: &str| {
        use std::io::Write;
        let mut command = fixture.command();
        for name in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
            command.env(name, &proxy);
        }
        let mut child = command
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let account = |name: &str| json!({"provider":"claude","name":name,"addedAt":"2026-01-01T00:00:00Z","profileType":"isolated","credential":r#"{"type":"claude-code-oauth-token","token":"synthetic-token"}"#});
    run(
        &["import", "-"],
        &json!({"version":1,"accounts":[account("held"),account("ready")]}).to_string(),
    );
    let reading = |used: f64, age: i64| json!({"fetchedAtMs":now - age,"usage":{"headline":"long-lived token","plan":null,"meters":[{"label":"7d","used_pct":used,"reset_ms":now + 3 * DAY}],"notes":[],"error":null}});
    std::fs::write(
        fixture.0.join("usage-cache.json"),
        json!({"version":1,"entries":{"claude/held":reading(100.0, DAY),"claude/ready":reading(10.0, 1_000)}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        fixture.0.join("usage-backoff.json"),
        json!({"version":2,"entries":{"claude/held":{"until_ms":now + 3 * DAY,"recorded_at_ms":now - DAY}}}).to_string(),
    )
    .unwrap();

    let ranked: Value =
        serde_json::from_str(&run(&["candidates", "--provider", "claude", "--json"], "")).unwrap();
    let accounts = ranked["accounts"].as_array().unwrap();
    assert_eq!(accounts[0]["name"], "ready", "{ranked}");
    assert_eq!(accounts[0]["eligible"], true, "{ranked}");
    // Cut off after its 2.5 s rather than reqwest's 20: the last reading, not an HTTP error.
    assert_eq!(accounts[1]["reason"], "usage_rate_limited", "{ranked}");
    assert_eq!(accounts[1]["uncertain"], true, "{ranked}");
    let usage: Value = serde_json::from_str(&run(&["usage", "claude", "--json"], "")).unwrap();
    for account in usage["accounts"].as_array().unwrap() {
        assert!(account["error"].is_null(), "{account}");
    }
    // The probe that was cut off was sent, and counts as this hour's attempt.
    assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    let gates: Value = serde_json::from_str(
        &std::fs::read_to_string(fixture.0.join("usage-backoff.json")).unwrap(),
    )
    .unwrap();
    let held = &gates["entries"]["claude/held"];
    assert!(held["recorded_at_ms"].as_i64().unwrap() >= now, "{gates}");
    assert_eq!(held["until_ms"], now + 3 * DAY, "{gates}");
}

#[test]
fn credential_bundle_imports_from_stdin_and_exports_again() {
    use std::io::Write;
    use std::process::Stdio;

    let fixture = Fixture::new();
    let credential = r#"{"OPENAI_API_KEY":"synthetic-test-key"}"#;
    let bundle = json!({
        "version": 1,
        "accounts": [{
            "provider": "codex",
            "name": "restored",
            "addedAt": "2026-01-01T00:00:00Z",
            "profileType": "isolated",
            "credential": credential
        }]
    });
    let mut child = fixture
        .command()
        .args(["import", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(bundle.to_string().as_bytes())
        .unwrap();
    let imported = child.wait_with_output().unwrap();
    assert!(imported.status.success(), "{imported:?}");

    let exported = fixture
        .command()
        .args(["export", "--all"])
        .output()
        .unwrap();
    assert!(exported.status.success(), "{exported:?}");
    let round_trip: Value = serde_json::from_slice(&exported.stdout).unwrap();
    let restored = round_trip["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|account| account["name"] == "restored")
        .unwrap();
    assert_eq!(*restored, bundle["accounts"][0]);
}

#[cfg(unix)]
#[test]
fn shim_selection_and_status_follow_the_pinned_launcher() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let fixture = Fixture::new();
    let release = fixture.0.join("release");
    std::fs::write(&release, "#!/bin/sh\necho chosen-version\n").unwrap();
    std::fs::set_permissions(&release, std::fs::Permissions::from_mode(0o755)).unwrap();
    crate::test_program::settle(&release);
    let launcher = fixture.0.join("codex");
    symlink(&release, &launcher).unwrap();
    let output = fixture
        .command()
        .args(["shim", "install", "codex", "--bin"])
        .arg(&launcher)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let shim = fixture.0.join("shims/codex");
    let output = Command::new(&shim)
        .env_clear()
        .env("AAS_CONFIG_DIR", &fixture.0)
        .env("AAS_NO_KEYCHAIN", "1")
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "chosen-version\n");
    // Status must still show the recorded launcher even when PATH cannot resolve it.
    let output = fixture
        .command()
        .env("PATH", "")
        .args(["shim", "status"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains(&format!("{} (pinned)", launcher.display())));
    std::fs::remove_file(release).unwrap();
    let output = fixture.command().args(["shim", "status"]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let report = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        report.contains("pinned CLI is missing or not executable"),
        "{report}"
    );
}

#[cfg(windows)]
#[test]
fn exec_finds_npm_cmd_launcher_on_windows() {
    let fixture = Fixture::new();
    let npm = fixture.0.join("npm");
    std::fs::create_dir(&npm).unwrap();
    std::fs::write(
        npm.join("codex.cmd"),
        "@echo off\r\necho %CODEX_HOME%\r\necho %1\r\n",
    )
    .unwrap();
    let path = std::env::join_paths(std::iter::once(npm).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap();
    let output = fixture
        .command()
        .env("PATH", path)
        .env_remove("AAS_SHIM_BIN")
        .args(["exec", "primary", "--", "--version"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines = stdout.lines();
    let home = fixture.0.join("profiles").join("codex-primary");
    assert_eq!(lines.next(), home.to_str());
    assert_eq!(lines.next(), Some("--version"));
}

#[cfg(windows)]
#[test]
fn exec_shares_the_system_home_on_windows() {
    let fixture = Fixture::new();
    let npm = fixture.0.join("npm");
    let native = fixture.0.join("native");
    std::fs::create_dir(&npm).unwrap();
    std::fs::create_dir_all(native.join("skills").join("mine")).unwrap();
    std::fs::write(native.join("skills").join("mine").join("SKILL.md"), "skill").unwrap();
    // Codex writes a key that has backslashes between single quotes.
    let config = native.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "model = \"shared\"\n\n[[hooks.Stop]]\nhooks = [{{ type = \"mcp_tool\", server = \"s\", tool = \"t\" }}]\n\n[hooks.state.'{}:stop:0:0']\ntrusted_hash = \"sha256:bbb\"\n",
            config.display()
        ),
    )
    .unwrap();
    std::fs::write(
        npm.join("codex.cmd"),
        "@echo off\r\ntype \"%CODEX_HOME%\\config.toml\"\r\ntype \"%CODEX_HOME%\\skills\\mine\\SKILL.md\"\r\necho session>\"%CODEX_HOME%\\sessions\\new.jsonl\"\r\necho # from the session>>\"%CODEX_HOME%\\config.toml\"\r\n",
    )
    .unwrap();
    // What Codex left in the profiles of an aas that shared nothing.
    let home = fixture.0.join("profiles").join("codex-primary");
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::fs::create_dir_all(home.join("rules")).unwrap();
    std::fs::write(home.join("rules").join("own.rules"), "own").unwrap();
    let path = std::env::join_paths(std::iter::once(npm).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap();
    let output = fixture
        .command()
        .env("PATH", path)
        .env("CODEX_HOME", &native)
        .env_remove("AAS_SHIM_BIN")
        .args(["exec", "primary"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("model = \"shared\""), "{output:?}");
    assert!(stdout.contains("skill"), "{output:?}");
    assert!(native.join("sessions").join("new.jsonl").exists());
    let body = std::fs::read_to_string(&config).unwrap();
    assert!(body.contains("# from the session"), "{body}");
    let trusted = format!("{}:stop:0:0", home.join("config.toml").display());
    assert!(body.contains(&trusted.replace('\\', "\\\\")), "{body}");
    assert!(!native.join("rules").join("own.rules").exists());

    let output = fixture
        .command()
        .env("CODEX_HOME", &native)
        .args(["sharing", "primary"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(said.contains("has its own rules,"), "{said}");

    // Neither isolating nor removing the profile reaches into the system home.
    let output = fixture
        .command()
        .env("CODEX_HOME", &native)
        .args(["sharing", "primary", "--isolated"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!home.join("sessions").exists());
    assert!(!home.join("config.toml").exists());
    assert!(home.join("rules").join("own.rules").exists());
    let output = fixture
        .command()
        .env("CODEX_HOME", &native)
        .args(["sharing", "primary", "--shared"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(home.join("sessions").join("new.jsonl").exists());
    let remove = || {
        fixture
            .command()
            .env("CODEX_HOME", &native)
            .args(["remove", "codex", "primary", "--yes"])
            .output()
            .unwrap()
    };
    // A change that only the profile has goes with it only if the user says so.
    let kept = home.join("config.toml.aas-kept-1");
    std::fs::write(&kept, "kept").unwrap();
    let output = remove();
    assert!(!output.status.success(), "{output:?}");
    assert!(kept.exists());
    std::fs::remove_file(&kept).unwrap();
    let output = remove();
    assert!(output.status.success(), "{output:?}");
    assert!(!home.exists());
    assert!(native.join("sessions").join("new.jsonl").exists());
    assert!(native.join("skills").join("mine").join("SKILL.md").exists());
    assert!(config.exists());
}

#[cfg(windows)]
#[test]
fn codex_refresh_finds_npm_cmd_launcher_on_windows() {
    let fixture = Fixture::new();
    let home = fixture.0.join("profiles").join("codex-primary");
    let npm = fixture.0.join("npm");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir(&npm).unwrap();
    let credential = home.join("auth.json");
    std::fs::write(&credential, r#"{"OPENAI_API_KEY":"synthetic-before"}"#).unwrap();
    std::fs::write(
        npm.join("codex.cmd"),
        "@echo off\r\nif \"%~1\" neq \"doctor\" exit /b 2\r\necho {\"OPENAI_API_KEY\":\"synthetic-after\"}>\"%CODEX_HOME%\\auth.json\"\r\n",
    )
    .unwrap();
    let path = std::env::join_paths(std::iter::once(npm).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap();
    let output = fixture
        .command()
        .env("PATH", path)
        .args(["refresh", "primary", "--no-login"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let updated: Value = serde_json::from_slice(&std::fs::read(credential).unwrap()).unwrap();
    assert_eq!(updated["OPENAI_API_KEY"], "synthetic-after");
}

#[cfg(unix)]
#[test]
fn codex_long_profile_launch_uses_supported_fallback_without_moving_home() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let bin = fixture.0.join("codex");
    std::fs::write(
        &bin,
        "#!/bin/sh\nif [ \"$1\" = --help ]; then\n  printf '  --no-daemon  Run without server\\n'\nelse\n  printf '%s\\n' \"$CODEX_HOME\" \"$@\"\nfi\n",
    ).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    crate::test_program::settle(&bin);
    let native = fixture.0.join("native");
    std::fs::create_dir(&native).unwrap();
    let output = fixture
        .command()
        .env("AAS_SHIM_BIN", &bin)
        .env("CODEX_HOME", &native)
        .args(["e", "primary", "resume", "--last"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected_home = fixture.0.join("profiles/codex-primary");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("{}\n--no-daemon\nresume\n--last\n", expected_home.display())
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("running with --no-daemon"));
}

#[test]
fn candidates_json_ranks_cached_accounts_and_honors_exclusions() {
    let fixture = Fixture::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let entry = |used| json!({"fetchedAtMs":now,"usage":{"headline":"test","plan":null,"meters":[{"label":"5h","used_pct":used,"reset_ms":null}],"notes":[],"error":null}});
    std::fs::write(
        fixture.0.join("usage-cache.json"),
        json!({"version":1,"entries":{"codex/primary":entry(80),"codex/backup":entry(10)}})
            .to_string(),
    )
    .unwrap();
    let output = fixture
        .command()
        .args(["candidates", "--provider", "codex", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["schemaVersion"], 1);
    assert_eq!(body["accounts"].as_array().unwrap().len(), 2);
    assert_eq!(body["accounts"][0]["name"], "backup");
    assert_eq!(body["accounts"][0]["cached"], true);
    let output = fixture
        .command()
        .args([
            "candidates",
            "--provider",
            "codex",
            "--exclude",
            "backup",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["accounts"][0]["name"], "primary");
    assert_eq!(body["accounts"][1]["reason"], "excluded");
}

#[cfg(unix)]
#[test]
fn timed_out_auto_pick_exits_while_usage_locks_are_still_held() {
    use std::os::{fd::AsRawFd, unix::fs::PermissionsExt};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let fixture = Fixture::new();
    let initialized = fixture
        .command()
        .args(["usage", "codex", "--json", "--fresh"])
        .output()
        .unwrap();
    assert!(initialized.status.success(), "{initialized:?}");
    std::fs::remove_file(fixture.0.join("usage-cache.json")).unwrap();
    std::fs::write(fixture.0.join(".active.json"), r#"{"codex":"primary"}"#).unwrap();

    let usage_locks: Vec<_> = std::fs::read_dir(&fixture.0)
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".operation-")
        })
        .map(|entry| {
            let file = std::fs::File::open(entry.path()).unwrap();
            assert_eq!(
                unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
                0
            );
            file
        })
        .collect();
    assert_eq!(usage_locks.len(), 2);

    let mock = fixture.0.join("codex");
    std::fs::write(&mock, "#!/bin/sh\nprintf '%s\\n' \"$CODEX_HOME\"\n").unwrap();
    std::fs::set_permissions(&mock, std::fs::Permissions::from_mode(0o700)).unwrap();
    crate::test_program::settle(&mock);
    let mut child = fixture
        .command()
        .env("AAS_SHIM_BIN", mock)
        .args(["exec", "codex"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(9);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!("aas did not exit while usage locks were held: {output:?}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("usage timed out"));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        fixture
            .0
            .join("profiles/codex-primary")
            .display()
            .to_string()
    );
    drop(usage_locks);
}

#[cfg(unix)]
#[test]
fn provider_exec_auto_picks_the_best_paced_account_unless_told_active() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let bin = fixture.0.join("codex");
    std::fs::write(&bin, "#!/bin/sh\nprintf '%s\\n' \"$CODEX_HOME\" \"$@\"\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    crate::test_program::settle(&bin);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let day = 86_400_000_i64;
    // primary: 70% of the week left but 6 days to go (pace ~0.82).
    // backup: 40% left, expiring in 1 day (pace 2.8) — spend it first.
    let entry = |used: f64, reset: i64| json!({"fetchedAtMs":now,"usage":{"headline":"test","plan":null,"meters":[{"label":"7d","used_pct":used,"reset_ms":reset}],"notes":[],"error":null}});
    std::fs::write(
        fixture.0.join("usage-cache.json"),
        json!({"version":1,"entries":{
            "codex/primary":entry(30.0, now + 6 * day),
            "codex/backup":entry(60.0, now + day),
        }})
        .to_string(),
    )
    .unwrap();
    std::fs::write(fixture.0.join(".active.json"), r#"{"codex":"primary"}"#).unwrap();
    let run = |args: &[&str]| {
        let output = fixture
            .command()
            .env("AAS_SHIM_BIN", &bin)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        (
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let home = |name: &str| fixture.0.join(format!("profiles/codex-{name}"));

    let (stdout, stderr) = run(&["codex", "resume", "--last"]);
    assert_eq!(
        stdout,
        format!("{}\nresume\n--last\n", home("backup").display())
    );
    assert!(stderr.contains("→ codex/backup"), "{stderr}");
    assert!(stderr.contains("pace 2.80×"), "{stderr}");

    let (stdout, _) = run(&["e", "codex", "--pick", "active", "resume"]);
    assert_eq!(stdout, format!("{}\nresume\n", home("primary").display()));

    // Naming an account never auto-picks, and `--pick` then belongs to the agent.
    let (stdout, _) = run(&["e", "primary", "resume", "--pick", "active"]);
    assert_eq!(
        stdout,
        format!("{}\nresume\n--pick\nactive\n", home("primary").display())
    );

    // A `--fallback` account is never auto-picked as the primary (which would be a duplicate).
    let output = fixture
        .command()
        .env("AAS_SHIM_BIN", &bin)
        .args(["e", "codex", "--fallback", "backup", "resume"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("Duplicate fallback"), "{stderr}");
    assert!(stderr.contains("fallback account: backup"), "{stderr}");

    let (stdout, _) = run(&["candidates", "--provider", "codex", "--json"]);
    let body: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(body["accounts"][0]["name"], "backup");
    assert!((body["accounts"][0]["paceScore"].as_f64().unwrap() - 2.8).abs() < 1e-3);
}

#[cfg(unix)]
#[test]
fn hidden_accounts_run_only_when_named() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let bin = fixture.0.join("codex");
    std::fs::write(&bin, "#!/bin/sh\nprintf '%s\\n' \"$CODEX_HOME\"\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    crate::test_program::settle(&bin);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    // backup has far more quota left, so it would win the pick if it were visible.
    let entry = |used| json!({"fetchedAtMs":now,"usage":{"headline":"test","plan":null,"meters":[{"label":"5h","used_pct":used,"reset_ms":null}],"notes":[],"error":null}});
    std::fs::write(
        fixture.0.join("usage-cache.json"),
        json!({"version":1,"entries":{"codex/primary":entry(80),"codex/backup":entry(10)}})
            .to_string(),
    )
    .unwrap();
    let run = |args: &[&str]| {
        let output = fixture
            .command()
            .env("AAS_SHIM_BIN", &bin)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let home = |name: &str| {
        format!(
            "{}\n",
            fixture.0.join(format!("profiles/codex-{name}")).display()
        )
    };

    run(&["hide", "backup"]);
    let stored: Value =
        serde_json::from_str(&std::fs::read_to_string(fixture.0.join("accounts.json")).unwrap())
            .unwrap();
    let backup = stored["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "backup")
        .unwrap();
    assert_eq!(backup["hidden"], true);

    assert_eq!(run(&["e", "codex"]), home("primary"));
    assert_eq!(run(&["e", "backup"]), home("backup"));
    let body: Value =
        serde_json::from_str(&run(&["candidates", "--provider", "codex", "--json"])).unwrap();
    assert_eq!(body["accounts"][0]["name"], "primary");
    assert_eq!(body["accounts"][1]["name"], "backup");
    assert_eq!(body["accounts"][1]["eligible"], false);
    assert_eq!(body["accounts"][1]["reason"], "hidden");
    assert!(run(&["list", "codex"]).contains("hidden"));

    // With only hidden accounts left, the provider falls back to its active account as before.
    run(&["hide", "codex", "primary"]);
    // Without an active account either, nothing runs: a hidden account is never the stand-in.
    let refused = fixture
        .command()
        .env("AAS_SHIM_BIN", &bin)
        .args(["e", "codex"])
        .output()
        .unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    assert!(String::from_utf8_lossy(&refused.stderr).contains("No active account"));
    std::fs::write(fixture.0.join(".active.json"), r#"{"codex":"primary"}"#).unwrap();
    assert_eq!(run(&["e", "codex"]), home("primary"));

    run(&["unhide", "backup"]);
    assert_eq!(run(&["e", "codex"]), home("backup"));
}

#[test]
fn invalid_fallback_pools_fail_before_launch_or_refresh() {
    let fixture = Fixture::new();
    for (account, message) in [
        ("primary", "Duplicate fallback"),
        ("other", "same provider and endpoint"),
        ("missing", "not found"),
    ] {
        let output = fixture
            .command()
            .args(["exec", "primary", "--fallback", account, "--", "--version"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(message),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn update_runs_the_pinned_cli_outside_profiles_and_prunes_superseded_releases() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let fixture = Fixture::new();
    let root = fixture.0.join("standalone");
    let releases = root.join("releases");
    let launcher = fixture.0.join("bin/codex");
    std::fs::create_dir_all(launcher.parent().unwrap()).unwrap();
    let (root_s, launcher_s) = (root.display(), launcher.display());
    let script = format!(
        "#!/bin/sh\ncase \"$1\" in\n--version) echo \"codex-cli $(basename \"$(dirname \"$(dirname \"$(readlink {launcher_s})\")\")\")\";;\nupdate) echo \"CODEX_HOME=${{CODEX_HOME:-unset}}\" > {root_s}/update.log; mkdir -p {root_s}/releases/2.0.0/bin; cp \"$(readlink {launcher_s})\" {root_s}/releases/2.0.0/bin/codex; ln -sfn {root_s}/releases/2.0.0/bin/codex {launcher_s};;\nesac\n"
    );
    for release in ["0.9.0", "1.0.0"] {
        let bin = releases.join(release).join("bin/codex");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, &script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::test_program::settle(&bin);
    }
    symlink(releases.join("1.0.0/bin/codex"), &launcher).unwrap();
    let pin = fixture
        .command()
        .args(["shim", "install", "codex", "--bin"])
        .arg(&launcher)
        .output()
        .unwrap();
    assert!(pin.status.success(), "{pin:?}");

    let dry = fixture
        .command()
        .args(["update", "codex", "--dry-run"])
        .output()
        .unwrap();
    let dry_out =
        String::from_utf8_lossy(&dry.stdout).into_owned() + &String::from_utf8_lossy(&dry.stderr);
    assert!(dry.status.success(), "{dry_out}");
    assert!(dry_out.contains("codex 1.0.0 (standalone)"), "{dry_out}");
    assert!(dry_out.contains("would prune 0.9.0"), "{dry_out}");
    assert!(releases.join("0.9.0").exists() && !root.join("update.log").exists());

    let output = fixture
        .command()
        .env("CODEX_HOME", fixture.0.join("profiles/codex-primary"))
        .args(["update", "codex"])
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{report}");
    assert!(report.contains("codex 1.0.0 → 2.0.0"), "{report}");
    assert_eq!(
        std::fs::read_to_string(root.join("update.log")).unwrap(),
        "CODEX_HOME=unset\n"
    );
    assert!(releases.join("2.0.0").exists());
    assert!(!releases.join("1.0.0").exists() && !releases.join("0.9.0").exists());
}

#[cfg(unix)]
#[test]
fn state_moves_from_the_old_directory_and_the_link_is_removed_on_finish() {
    let root = std::env::temp_dir().join(format!("aas-migrate-test-{}", uuid::Uuid::new_v4()));
    let base = if cfg!(target_os = "macos") {
        root.join("Library/Application Support")
    } else {
        root.join(".config")
    };
    let legacy = base.join("asx");
    std::fs::create_dir_all(legacy.join("profiles/codex-primary")).unwrap();
    std::fs::write(
        legacy.join("accounts.json"),
        json!({"version":1,"accounts":[{"provider":"codex","name":"primary","addedAt":"2026-01-01","profileType":"isolated"}]}).to_string(),
    )
    .unwrap();
    let aas = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aas"));
        #[cfg(target_os = "macos")]
        no_keychain(&mut command, &root);
        command
            .env("HOME", &root)
            .env("AAS_NO_KEYCHAIN", "1")
            .env_remove("AAS_CONFIG_DIR")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("ZDOTDIR")
            .env_remove("AAS_REAL_HOME")
            .args(args)
            .output()
            .unwrap()
    };

    let output = aas(&["list"]);
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("moved state"));
    assert!(String::from_utf8_lossy(&output.stdout).contains("primary"));
    assert!(base.join("aas/accounts.json").is_file());
    // Agents started from the old path still reach their profile.
    assert!(std::fs::symlink_metadata(&legacy)
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(legacy.join("profiles/codex-primary").is_dir());

    // A second run neither moves nor announces anything.
    let output = aas(&["list"]);
    assert!(output.status.success(), "{output:?}");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("moved state"));

    let output = aas(&["migrate"]);
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("--finish"));

    let output = aas(&["migrate", "--finish"]);
    assert!(output.status.success(), "{output:?}");
    assert!(std::fs::symlink_metadata(&legacy).is_err());
    assert!(base.join("aas/profiles/codex-primary").is_dir());

    let output = aas(&["list"]);
    assert!(String::from_utf8_lossy(&output.stdout).contains("primary"));

    let output = aas(&["migrate"]);
    assert!(String::from_utf8_lossy(&output.stdout).contains("Nothing left"));

    // A startup file that still uses the old path is located, not quoted or edited.
    let rc = root.join(".zshrc.local");
    let body = "\nTOKEN=synthetic-secret PATH=\"$HOME/.config/asx/shims:$PATH\"\n";
    std::fs::write(&rc, body).unwrap();
    for args in [&["migrate"][..], &["shim", "status"]] {
        let output = aas(args);
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!("{}:2", rc.display())),
            "{args:?}: {stderr}"
        );
        assert!(!stdout.contains("Nothing left"), "{stdout}");
        assert!(!format!("{stdout}{stderr}").contains("synthetic-secret"));
    }
    assert_eq!(std::fs::read_to_string(&rc).unwrap(), body);
    let _ = std::fs::remove_dir_all(&root);
}

/// A native CLI stand-in whose `login` writes the given files into the profile home.
#[cfg(unix)]
fn fake_cli(fixture: &Fixture, name: &str, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = fixture.0.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let path = bin.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    crate::test_program::settle(&path);
    bin
}

#[cfg(unix)]
#[test]
fn login_never_replaces_another_persons_account() {
    let fixture = Fixture::new();
    let bin = fake_cli(
        &fixture,
        "codex",
        r#"printf '{"email":"%s","tokens":{"access_token":"token-%s"}}' "$WHO" "$WHO" > "$CODEX_HOME/auth.json""#,
    );
    let aas = |who: &str, args: &[&str]| {
        let output = fixture
            .command()
            .env("PATH", &bin)
            .env("WHO", who)
            .args(args)
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.success(), text)
    };
    let stored = |token: &str| aas("", &["export", "--all"]).1.contains(token);

    assert!(aas("alice@example.com", &["login", "codex", "work"]).0);
    let (ok, text) = aas("bob@example.com", &["login", "codex", "work"]);
    assert!(!ok, "{text}");
    assert!(text.contains("belongs to alice@example.com"), "{text}");
    assert!(stored("token-alice@example.com") && !stored("token-bob@example.com"));
    // The same person signs in again whatever the case; handing the name over is explicit.
    assert!(aas("Alice@example.com", &["login", "codex", "work"]).0);
    assert!(aas("", &["email", "work", "bob@example.com"]).0);
    assert!(aas("bob@example.com", &["login", "codex", "work"]).0);
    assert!(stored("token-bob@example.com"));

    // Unnamed logins share one default name, so the second is refused before it signs in.
    // With another account stored, that name has to be chosen by whoever signs in.
    let (ok, text) = aas("carol@example.com", &["login", "codex"]);
    assert!(!ok && text.contains("aas login codex <new-name>"), "{text}");
    assert!(!text.contains("Signing in"), "{text}");
    assert!(!stored("token-carol@example.com"));
    assert!(aas("alice@example.com", &["login", "codex", "personal.codex"]).0);
    let (ok, text) = aas("carol@example.com", &["login", "codex"]);
    assert!(
        !ok && text.contains("personal.codex already exists"),
        "{text}"
    );
    assert!(!text.contains("Signing in"), "{text}");
    assert!(stored("token-alice@example.com"));
}

#[cfg(unix)]
#[test]
fn claude_login_inside_a_session_stores_the_new_sign_in() {
    let fixture = Fixture::new();
    let bin = fake_cli(
        &fixture,
        "claude",
        r#"printf '{"claudeAiOauth":{"accessToken":"new-sign-in"}}' > "$CLAUDE_CONFIG_DIR/.credentials.json"
printf '{"oauthAccount":{"emailAddress":"new@example.com"}}' > "$CLAUDE_CONFIG_DIR/.claude.json""#,
    );
    let run = |args: &[&str]| {
        fixture
            .command()
            .env("PATH", &bin)
            // What `aas exec` leaves in a session's shells; the proxy keeps the test offline.
            .env("CLAUDE_CODE_OAUTH_TOKEN", "parent-session")
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .args(args)
            .output()
            .unwrap()
    };
    let output = run(&["login", "claude", "fresh"]);
    assert!(output.status.success(), "{output:?}");
    let dump = String::from_utf8(run(&["export", "--all"]).stdout).unwrap();
    assert!(dump.contains("new-sign-in"), "{dump}");
    assert!(!dump.contains("parent-session"), "{dump}");
    // The profile request failed; the email Claude recorded is used instead.
    let email = run(&["email", "fresh"]);
    assert_eq!(
        String::from_utf8_lossy(&email.stdout).trim(),
        "new@example.com"
    );
}

#[test]
fn email_command_records_what_a_login_could_not() {
    let fixture = Fixture::new();
    let run = |args: &[&str]| fixture.command().args(args).output().unwrap();
    assert!(!run(&["email", "primary"]).status.success());
    assert!(!run(&["email", "primary", "not-an-address"])
        .status
        .success());
    assert!(!run(&["email", "missing", "me@example.com"])
        .status
        .success());
    assert!(run(&["email", "primary", "me@example.com"])
        .status
        .success());
    let list = run(&["list"]);
    assert!(String::from_utf8_lossy(&list.stdout).contains("me@example.com"));
    assert!(run(&["email", "primary", "--clear"]).status.success());
    assert!(!run(&["email", "primary"]).status.success());
}

/// Signing in to a system account from inside another account's session, or through the shim,
/// reaches the system install and leaves the other account alone.
#[cfg(unix)]
#[test]
fn system_login_never_lands_in_another_accounts_profile() {
    let fixture = Fixture::new();
    let bin = fake_cli(
        &fixture,
        "codex",
        r#"printf '{"email":"main@example.com","tokens":{"access_token":"%s"}}' "$TOKEN" > "${CODEX_HOME:-$HOME/.codex}/auth.json""#,
    );
    fixture.import(json!([
        {"provider":"codex","name":"alice","addedAt":"2026-01-01T00:00:00Z","profileType":"isolated",
         "credential":r#"{"tokens":{"access_token":"token-alice"}}"#},
        {"provider":"codex","name":"main","addedAt":"2026-01-01T00:00:00Z","profileType":"system",
         "credential":r#"{"tokens":{"access_token":"token-main"}}"#},
    ]));
    let system_home = fixture.0.join("home/.codex");
    std::fs::create_dir_all(&system_home).unwrap();
    std::fs::write(
        system_home.join("auth.json"),
        r#"{"tokens":{"access_token":"token-old-system"}}"#,
    )
    .unwrap();
    let login = |path: &PathBuf, codex_home: Option<&PathBuf>, token: &str| {
        let mut command = fixture.command();
        command.env("PATH", path).env("TOKEN", token);
        if let Some(home) = codex_home {
            command.env("CODEX_HOME", home);
        }
        let output = command.args(["login", "codex", "main"]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(fixture.credential("main").contains(token), "{output:?}");
        assert!(fixture.credential("alice").contains("token-alice"));
    };

    // Inside `aas exec alice`.
    let alice = fixture.0.join("profiles/codex-alice");
    login(&bin, Some(&alice), "token-from-session");

    // The shim comes first on PATH and alice is active.
    let output = fixture
        .command()
        .args(["shim", "install", "codex", "--bin"])
        .arg(bin.join("codex"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    std::fs::write(fixture.0.join(".active.json"), r#"{"codex":"alice"}"#).unwrap();
    login(&fixture.0.join("shims"), None, "token-through-shim");

    // A home the user picked is still where their system install lives.
    let own = fixture.0.join("own-codex");
    std::fs::create_dir(&own).unwrap();
    login(&bin, Some(&own), "token-own-home");
    assert!(std::fs::read_to_string(own.join("auth.json"))
        .unwrap()
        .contains("token-own-home"));
}

#[cfg(unix)]
#[test]
fn load_never_replaces_another_persons_account() {
    let fixture = Fixture::new();
    fixture.import(json!([
        {"provider":"codex","name":"work","email":"alice@example.com","addedAt":"2026-01-01T00:00:00Z",
         "profileType":"isolated","credential":r#"{"tokens":{"access_token":"token-work"}}"#},
        {"provider":"codex","name":"bob.codex","email":"bob@one.example","addedAt":"2026-01-01T00:00:00Z",
         "profileType":"isolated","credential":r#"{"tokens":{"access_token":"token-bob-one"}}"#},
    ]));
    let native = fixture.0.join("home/.codex");
    std::fs::create_dir_all(&native).unwrap();
    let load = |email: &str, token: &str, args: &[&str]| {
        std::fs::write(
            native.join("auth.json"),
            json!({"email":email,"tokens":{"access_token":token}}).to_string(),
        )
        .unwrap();
        let output = fixture
            .command()
            .args(["load", "codex"])
            .args(args)
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.success(), text)
    };

    // A name given for someone else's account.
    let accounts = std::fs::read(fixture.0.join("accounts.json")).unwrap();
    let (ok, text) = load("bob@two.example", "token-bob-two", &["work"]);
    assert!(!ok, "{text}");
    assert!(text.contains("belongs to alice@example.com"), "{text}");
    assert!(text.contains("aas load codex <new-name>"), "{text}");
    assert!(
        text.contains("aas email work bob@two.example"),
        "the deliberate way must be named: {text}"
    );
    assert!(fixture.credential("work").contains("token-work"));

    // A name derived from the address, which another domain's address shares.
    let (ok, text) = load("bob@two.example", "token-bob-two", &[]);
    assert!(!ok, "{text}");
    assert!(text.contains("belongs to bob@one.example"), "{text}");
    assert!(fixture.credential("bob.codex").contains("token-bob-one"));
    assert_eq!(
        std::fs::read(fixture.0.join("accounts.json")).unwrap(),
        accounts
    );

    // The same person again, an account without a recorded email, and a handover.
    let (ok, text) = load("Alice@example.com", "token-renewed", &["work"]);
    assert!(ok, "{text}");
    assert!(fixture.credential("work").contains("token-renewed"));
    let (ok, text) = load("bob@two.example", "token-bob-two", &["primary"]);
    assert!(ok, "{text}");
    assert!(fixture.credential("primary").contains("token-bob-two"));
    let handover = fixture
        .command()
        .args(["email", "work", "bob@two.example"])
        .output()
        .unwrap();
    assert!(handover.status.success(), "{handover:?}");
    let (ok, text) = load("bob@two.example", "token-handover", &["work"]);
    assert!(ok, "{text}");
    assert!(fixture.credential("work").contains("token-handover"));
}

#[cfg(unix)]
#[test]
fn grok_login_stores_the_sign_in_and_load_the_key_in_the_environment() {
    let fixture = Fixture::new();
    let bin = fake_cli(
        &fixture,
        "grok",
        r#"printf '{"key":"new-sign-in","email":"new@example.com"}' > "$GROK_HOME/auth.json""#,
    );
    let run = |variable: &str, args: &[&str]| {
        fixture
            .command()
            .env("PATH", &bin)
            .env(variable, "shell-key")
            .args(args)
            .output()
            .unwrap()
    };
    let email = |name: &str| {
        let output = run("XAI_API_KEY", &["email", name]);
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    for (variable, name) in [
        ("XAI_API_KEY", "one"),
        ("GROK_API_KEY", "two"),
        ("GROK_KEY", "three"),
    ] {
        let output = run(variable, &["login", "grok", name]);
        assert!(output.status.success(), "{variable}: {output:?}");
        let stored = fixture.credential(name);
        assert!(stored.contains("new-sign-in"), "{variable}: {stored}");
        assert_eq!(email(name), "new@example.com");
    }

    // `load` still takes the key, and does not credit it to whoever Grok's file names.
    let native = fixture.0.join("home/.grok");
    std::fs::create_dir_all(&native).unwrap();
    std::fs::write(
        native.join("auth.json"),
        r#"{"key":"file-sign-in","email":"file@example.com"}"#,
    )
    .unwrap();
    let output = run("XAI_API_KEY", &["load", "grok", "keyed"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fixture.credential("keyed"), "shell-key");
    assert_eq!(email("keyed"), "");
    // Nor does it replace a sign-in known to be someone's: the key could be anyone's.
    let output = run("XAI_API_KEY", &["load", "grok", "one"]);
    assert!(!output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(text.contains("one belongs to new@example.com"), "{text}");
    assert!(fixture.credential("one").contains("new-sign-in"));
    // What Grok's own file holds makes no difference, as the key is what would be stored.
    for file in [Some(fixture.credential("one")), None] {
        match file {
            Some(signed_in) => std::fs::write(native.join("auth.json"), signed_in).unwrap(),
            None => std::fs::remove_file(native.join("auth.json")).unwrap(),
        }
        let output = run("XAI_API_KEY", &["load", "grok", "one"]);
        assert!(!output.status.success(), "{output:?}");
        assert!(fixture.credential("one").contains("new-sign-in"));
    }
    std::fs::write(
        native.join("auth.json"),
        r#"{"key":"file-sign-in","email":"file@example.com"}"#,
    )
    .unwrap();
    // The same key again is no change of owner.
    let output = run("XAI_API_KEY", &["email", "keyed", "keyed@example.com"]);
    assert!(output.status.success(), "{output:?}");
    let output = run("XAI_API_KEY", &["load", "grok", "keyed"]);
    assert!(output.status.success(), "{output:?}");
    // A scan takes neither: the key was not asked for, and it hides the sign-in. Claude is pointed
    // at an empty home, which on macOS also keeps the scan off the real Keychain item.
    let empty = fixture.0.join("empty-claude");
    std::fs::create_dir_all(&empty).unwrap();
    let scan = |variable: &str| {
        fixture
            .command()
            .env("PATH", &bin)
            .env("CLAUDE_CONFIG_DIR", &empty)
            .env(variable, "shell-key")
            .arg("load")
            .output()
            .unwrap()
    };
    let output = scan("XAI_API_KEY");
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(text.contains("skipped grok"), "{output:?}");
    assert!(!fixture.0.join("profiles/grok-personal.grok").exists());
    let output = scan("UNRELATED_KEY");
    assert!(output.status.success(), "{output:?}");
    assert!(fixture.credential("file.grok").contains("file-sign-in"));
    let output = run("UNRELATED_KEY", &["load", "grok", "from-file"]);
    assert!(output.status.success(), "{output:?}");
    assert!(fixture.credential("from-file").contains("file-sign-in"));
    assert_eq!(email("from-file"), "file@example.com");
}

#[cfg(unix)]
#[test]
fn exporting_a_second_account_replaces_the_first_in_the_shell() {
    let fixture = Fixture::new();
    let account = |provider: &str, name: &str, kind: &str, credential: &str| json!({"provider":provider,"name":name,"addedAt":"2026-01-01T00:00:00Z","profileType":kind,"credential":credential});
    let oauth = r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#;
    fixture.import(json!([
        account(
            "claude",
            "token",
            "isolated",
            r#"{"type":"claude-code-oauth-token","token":"long-lived"}"#
        ),
        account("claude", "signed-in", "isolated", oauth),
        account("claude", "main", "system", oauth),
        account("zai", "glm", "isolated", "zai-key"),
    ]));
    // What a shell holds after evaluating each account's export in turn.
    let shell = |claude_home: Option<&str>, names: &str| {
        let mut command = std::process::Command::new("/bin/sh");
        for (name, value) in fixture.command().get_envs() {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        if let Some(home) = claude_home {
            command.env("CLAUDE_CONFIG_DIR", home);
        }
        let output = command
            .env("AAS", env!("CARGO_BIN_EXE_aas"))
            .args([
                "-c",
                r#"for name in $1; do eval "$("$AAS" export "$name")"; done
printf '%s|%s|%s' "${CLAUDE_CODE_OAUTH_TOKEN-unset}" "${CLAUDE_CONFIG_DIR-unset}" "${ZAI_API_KEY-unset}""#,
                "sh",
                names,
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let home = |name: &str| {
        fixture
            .0
            .join(format!("profiles/claude-{name}"))
            .display()
            .to_string()
    };

    // The other provider's export stays in place throughout.
    assert_eq!(
        shell(None, "glm token"),
        format!("long-lived|{}|zai-key", home("token"))
    );
    assert_eq!(
        shell(None, "glm token signed-in"),
        format!("unset|{}|zai-key", home("signed-in"))
    );
    assert_eq!(shell(None, "glm token main"), "unset|unset|zai-key");
    // A home the user picked is not aas's to remove.
    assert_eq!(
        shell(Some("/own/claude"), "glm main"),
        "unset|/own/claude|zai-key"
    );
}

#[cfg(unix)]
#[test]
fn two_proxies_for_one_account_keep_their_own_settings() {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Stdio};

    /// A running `aas proxy`, stopped when dropped.
    struct Proxy {
        child: Child,
        url: String,
        home: PathBuf,
    }
    impl Drop for Proxy {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
    impl Proxy {
        fn settings(&self) -> String {
            std::fs::read_to_string(self.home.join("config.toml")).unwrap()
        }
    }

    let fixture = Fixture::new();
    fixture.import(json!([
        {"provider":"kimi","name":"api","addedAt":"2026-01-01T00:00:00Z","profileType":"isolated",
         "credential":"kimi-key"},
    ]));
    let start = || {
        let mut child = fixture
            .command()
            // A pinned model list keeps the proxy from asking the real server for one.
            .env("AAS_KIMI_MODELS", "test-model")
            .args(["proxy", "api", "codex"])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let (mut url, mut home) = (String::new(), PathBuf::new());
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            let line = line.unwrap();
            if let Some(value) = line.strip_prefix("aas proxy: ") {
                url = value.to_string();
            } else if let Some(value) = line.strip_prefix("  export CODEX_HOME=") {
                home = PathBuf::from(value.trim_matches('"'));
            } else if line.starts_with("Press Ctrl+C") {
                break;
            }
        }
        Proxy { child, url, home }
    };

    let first = start();
    assert!(first.settings().contains(&first.url));
    let second = start();
    assert!(
        first.settings().contains(&first.url),
        "the second proxy replaced the first one's settings"
    );
    assert!(second.settings().contains(&second.url));
    assert_ne!(first.home, second.home);

    // A folder keeps its sessions, so a later proxy takes the first free one again.
    let (first_home, second_home) = (first.home.clone(), second.home.clone());
    drop(first);
    let third = start();
    assert_eq!(third.home, first_home);
    drop(second);
    let fourth = start();
    assert_eq!(fourth.home, second_home);
}

#[test]
fn a_new_user_is_told_what_to_do_next() {
    let fixture = Fixture::new();
    let empty = json!({"version":1,"accounts":[]}).to_string();
    std::fs::write(fixture.0.join("accounts.json"), empty).unwrap();
    let run = |args: &[&str]| {
        let mut command = fixture.command();
        // No agent CLI is installed here.
        let output = command.env("PATH", &fixture.0).args(args).output().unwrap();
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).trim().to_string(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    for args in [["list"], ["usage"]] {
        let (ok, stdout, stderr) = run(&args);
        assert!(ok, "{args:?}: {stderr}");
        assert_eq!(stdout, "(no accounts)");
        assert!(stderr.contains("aas load"), "{args:?}: {stderr}");
        assert!(stderr.contains("aas login"), "{args:?}: {stderr}");
    }
    for (args, expected) in [
        (&["exec", "codex"][..], "aas login codex"),
        (&["login", "codex", "work"], "`codex` was not found on PATH"),
        (&["switch", "work"], "Account not found: work"),
        (&["switch", "codex"], "Name the account too"),
    ] {
        let (ok, _, stderr) = run(args);
        assert!(!ok, "{args:?}");
        assert!(stderr.contains(expected), "{args:?}: {stderr}");
    }
}
