//! Credential maintenance regressions. Every CLI and token is a local fixture; no network/login.
#![cfg(unix)]

#[path = "../../../tests/test_program.rs"]
mod test_program;

use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("aas-maintenance-{}", uuid::Uuid::new_v4()));
        let home = dir.join("profiles/codex-work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir(dir.join("bin")).unwrap();
        std::fs::create_dir(dir.join("native")).unwrap();
        std::fs::write(dir.join("accounts.json"), json!({"version":1,"accounts":[{"provider":"codex","name":"work","addedAt":"2026-01-01","profileType":"isolated"}]}).to_string()).unwrap();
        let f = Self(dir);
        f.auth("e30.eyJleHAiOjF9.sig"); // exp=1
        f.cli("exit 0\n");
        // Never the real Keychain, which `AAS_NO_KEYCHAIN` leaves to Claude's own login.
        let security = f.0.join("bin/security");
        std::fs::write(&security, "#!/bin/sh\nexit 44\n").unwrap();
        std::fs::set_permissions(&security, std::fs::Permissions::from_mode(0o700)).unwrap();
        crate::test_program::settle(&security);
        f
    }
    fn auth(&self, token: &str) {
        std::fs::write(self.0.join("profiles/codex-work/auth.json"), json!({"auth_mode":"chatgpt","tokens":{"access_token":token,"refresh_token":"synthetic"}}).to_string()).unwrap();
    }
    fn cli(&self, body: &str) {
        let p = self.0.join("bin/codex");
        std::fs::write(&p, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        crate::test_program::settle(&p);
    }
    fn command(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_aas"));
        c.env("AAS_CONFIG_DIR", &self.0)
            .env("AAS_NO_KEYCHAIN", "1")
            .env("CODEX_HOME", self.0.join("native"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.0.join("bin").display()),
            )
            .env("AAS_TEST_ROOT", &self.0)
            .env_remove("AAS_SHIM_BIN")
            .env_remove("AAS_SHIM");
        c
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn switching_a_profile_preserves_its_explicit_isolation() {
    let f = Fixture::new();
    f.auth("synthetic-unexpired-token");
    f.cli("printf '%s\\n' \"$CODEX_HOME\"\n");
    let switched = f.command().args(["switch", "work"]).output().unwrap();
    assert!(switched.status.success(), "{switched:?}");

    let run = f.command().args(["exec", "work"]).output().unwrap();
    assert!(run.status.success(), "{run:?}");
    assert_eq!(
        String::from_utf8_lossy(&run.stdout).trim(),
        f.0.join("profiles/codex-work").to_str().unwrap()
    );
}

/// An unsigned token carrying `claims`.
fn jwt(claims: serde_json::Value) -> String {
    use base64::Engine;
    let body = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
    format!("e30.{body}.sig")
}

/// A codex login of `email`, in the one workspace every fixture account shares.
fn codex_login(email: &str, refresh: &str, exp: i64) -> String {
    json!({"auth_mode":"chatgpt","tokens":{
        "id_token": jwt(json!({"email": email})),
        "access_token": jwt(json!({"exp": exp})),
        "refresh_token": refresh,
        "account_id": "synthetic-workspace",
    }})
    .to_string()
}

/// Two stored codex accounts, `work` and `home`, with `native` in the native store.
fn two_accounts(native: &str) -> (Fixture, PathBuf, PathBuf, PathBuf) {
    let f = Fixture::new();
    std::fs::create_dir_all(f.0.join("profiles/codex-home")).unwrap();
    std::fs::write(
        f.0.join("accounts.json"),
        json!({"version":1,"accounts":[
            {"provider":"codex","name":"work","addedAt":"2026-01-01","profileType":"isolated"},
            {"provider":"codex","name":"home","addedAt":"2026-01-01","profileType":"isolated"},
        ]})
        .to_string(),
    )
    .unwrap();
    let work = f.0.join("profiles/codex-work/auth.json");
    let home = f.0.join("profiles/codex-home/auth.json");
    let live = f.0.join("native/auth.json");
    std::fs::write(&work, codex_login("work@example.com", "w1", 4_000_000_000)).unwrap();
    std::fs::write(&home, codex_login("home@example.com", "h1", 4_000_000_000)).unwrap();
    std::fs::write(&live, native).unwrap();
    (f, work, home, live)
}

#[test]
fn switching_first_saves_the_renewed_login_to_its_own_account() {
    let renewed = codex_login("work@example.com", "w2", 4_100_000_000);
    let read = |path: &PathBuf| std::fs::read_to_string(path).unwrap();

    let (f, work, home, live) = two_accounts(&renewed);
    let r = f.command().args(["switch", "home"]).output().unwrap();
    assert!(r.status.success(), "{r:?}");
    assert_eq!(read(&work), renewed);
    assert_eq!(read(&live), read(&home));

    // Switching to the very account that was renewed must not put its older login back.
    let (f, work, _, live) = two_accounts(&renewed);
    let r = f.command().args(["switch", "work"]).output().unwrap();
    assert!(r.status.success(), "{r:?}");
    assert_eq!(read(&work), renewed);
    assert_eq!(read(&live), renewed);
}

#[test]
fn switching_refuses_to_replace_a_login_nobody_owns() {
    let stranger = codex_login("other@example.com", "x1", 4_100_000_000);
    let (f, work, home, live) = two_accounts(&stranger);
    let read = |path: &PathBuf| std::fs::read_to_string(path).unwrap();
    let before = (read(&work), read(&home));

    let r = f.command().args(["switch", "home"]).output().unwrap();
    assert!(!r.status.success());
    let stderr = String::from_utf8_lossy(&r.stderr);
    assert!(stderr.contains("aas load codex <new-name>"), "{stderr}");
    assert_eq!((read(&work), read(&home)), before);
    assert_eq!(read(&live), stranger);
    assert!(!f.0.join(".active.json").exists());

    // The advice it gives has to lead out.
    let r = f
        .command()
        .args(["load", "codex", "other"])
        .output()
        .unwrap();
    assert!(r.status.success(), "{r:?}");
    let r = f.command().args(["switch", "home"]).output().unwrap();
    assert!(r.status.success(), "{r:?}");
    assert_eq!(read(&live), before.1);
}

/// The Keychain item and the file can hold different logins, and a switch replaces both. The
/// login has expired, so nothing is asked over the network.
#[test]
fn switching_claude_does_not_drop_a_login_left_in_the_file() {
    let f = Fixture::new();
    let login = |token: &str| {
        json!({"claudeAiOauth":{"accessToken":token,"refreshToken":token,"expiresAt":1}})
            .to_string()
    };
    let bundle = f.0.join("bundle.json");
    std::fs::write(
        &bundle,
        json!({"version":1,"accounts":[{"provider":"claude","name":"main","addedAt":"2026-01-01","profileType":"isolated","credential":login("stored")}]}).to_string(),
    )
    .unwrap();
    let native = f.0.join("claude");
    std::fs::create_dir(&native).unwrap();
    let file = native.join(".credentials.json");
    std::fs::write(&file, login("stranger")).unwrap();
    let run = |args: &[&str]| {
        f.command()
            .env("CLAUDE_CONFIG_DIR", &native)
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .args(args)
            .output()
            .unwrap()
    };
    let r = run(&["import", bundle.to_str().unwrap()]);
    assert!(r.status.success(), "{r:?}");
    let r = run(&["switch", "main"]);
    assert!(!r.status.success(), "{r:?}");
    let stderr = String::from_utf8_lossy(&r.stderr);
    assert!(stderr.contains("It has expired"), "{stderr}");
    assert!(!stderr.contains("stranger"), "{stderr}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), login("stranger"));
}

#[test]
fn an_unreadable_login_is_not_replaced() {
    let (f, _, _, live) = two_accounts("{broken");
    let r = f.command().args(["switch", "home"]).output().unwrap();
    assert!(!r.status.success());
    let stderr = String::from_utf8_lossy(&r.stderr);
    assert!(stderr.contains("move that file aside"), "{stderr}");
    assert_eq!(std::fs::read_to_string(&live).unwrap(), "{broken");
}

#[test]
fn exporting_everything_refuses_a_terminal_only() {
    let f = Fixture::new();
    f.auth("synthetic-access-token");
    let piped = f.command().args(["export", "--all"]).output().unwrap();
    assert!(piped.status.success(), "{piped:?}");
    assert!(String::from_utf8_lossy(&piped.stdout).contains("synthetic-access-token"));

    // `script` gives the command a terminal; its arguments differ between BSD and util-linux.
    let aas = env!("CARGO_BIN_EXE_aas");
    let mut c = Command::new("script");
    if cfg!(target_os = "macos") {
        c.args(["-q", "/dev/null", aas, "export", "--all"]);
    } else {
        c.args(["-qec", &format!("'{aas}' export --all"), "/dev/null"]);
    }
    for (name, value) in f.command().get_envs() {
        match value {
            Some(value) => c.env(name, value),
            None => c.env_remove(name),
        };
    }
    let shown = c.stdin(std::process::Stdio::null()).output().unwrap();
    let text = String::from_utf8_lossy(&shown.stdout);
    assert!(text.contains("refusing to print"), "{shown:?}");
    assert!(!text.contains("synthetic-access-token"), "{text}");
}

#[test]
fn listing_with_debug_never_prints_a_credential() {
    let f = Fixture::new();
    f.auth("synthetic-access-token");
    let r = f
        .command()
        .args(["list", "codex", "--debug"])
        .output()
        .unwrap();
    assert!(r.status.success(), "{r:?}");
    let stdout = String::from_utf8_lossy(&r.stdout);
    assert!(
        stdout.contains("work") && stdout.contains("not shown"),
        "{stdout}"
    );
    assert!(!stdout.contains("synthetic"), "{stdout}");
}

#[test]
fn sharing_command_removes_an_existing_link_from_the_profile() {
    let f = Fixture::new();
    f.auth("synthetic-unexpired-token");
    let native_config = f.0.join("native/config.toml");
    std::fs::write(&native_config, "# native fixture\n").unwrap();
    let profile_config = f.0.join("profiles/codex-work/config.toml");

    let run = f.command().args(["exec", "work"]).output().unwrap();
    assert!(run.status.success(), "{run:?}");
    assert_eq!(std::fs::read_link(&profile_config).unwrap(), native_config);

    let isolate = f
        .command()
        .args(["sharing", "work", "--isolated"])
        .output()
        .unwrap();
    assert!(isolate.status.success(), "{isolate:?}");
    assert!(!profile_config.is_symlink());
    assert!(native_config.is_file());

    let run = f.command().args(["exec", "work"]).output().unwrap();
    assert!(run.status.success(), "{run:?}");
    assert!(!profile_config.is_symlink());
}

#[test]
fn imported_system_profile_requires_its_native_credential_before_launch() {
    let f = Fixture::new();
    f.auth("synthetic-unexpired-token");
    f.cli("printf '%s\\n' \"$CODEX_HOME\"\n");
    let credential = std::fs::read_to_string(f.0.join("profiles/codex-work/auth.json")).unwrap();
    let bundle = f.0.join("bundle.json");
    std::fs::write(
        &bundle,
        json!({"version":1,"accounts":[{"provider":"codex","name":"restored","addedAt":"2026-01-01","profileType":"system","credential":credential}]}).to_string(),
    ).unwrap();
    let imported = f.command().arg("import").arg(bundle).output().unwrap();
    assert!(imported.status.success(), "{imported:?}");

    let run = || f.command().args(["exec", "restored"]).output().unwrap();
    let missing = run();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("aas switch restored"));
    assert!(missing.stdout.is_empty());

    let switched = f.command().args(["switch", "restored"]).output().unwrap();
    assert!(switched.status.success(), "{switched:?}");
    let activated = run();
    assert!(activated.status.success(), "{activated:?}");
    assert_eq!(
        String::from_utf8_lossy(&activated.stdout).trim(),
        f.0.join("native").to_str().unwrap()
    );
}

#[test]
fn successful_native_command_does_not_report_an_expired_credential_as_refreshed() {
    let f = Fixture::new();
    let r = f
        .command()
        .args(["refresh", "work", "--no-login"])
        .output()
        .unwrap();
    assert!(!r.status.success());
    assert!(String::from_utf8_lossy(&r.stderr).contains("still expired"));
    assert!(!String::from_utf8_lossy(&r.stdout).contains('✓'));
}

#[test]
fn refreshed_token_must_have_a_valid_expiration() {
    let f = Fixture::new();
    let fresh = json!({"auth_mode":"chatgpt","tokens":{"access_token":"e30.eyJleHAiOjQxMDI0NDQ4MDB9.sig","refresh_token":"rotated"}}).to_string();
    std::fs::write(f.0.join("fresh.json"), &fresh).unwrap();
    f.cli("cp \"$AAS_TEST_ROOT/fresh.json\" \"$CODEX_HOME/auth.json\"\n");
    let r = f
        .command()
        .args(["refresh", "work", "--no-login"])
        .output()
        .unwrap();
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    assert!(String::from_utf8_lossy(&r.stdout).contains("refreshed via native codex"));
    assert_eq!(
        std::fs::read_to_string(f.0.join("profiles/codex-work/auth.json")).unwrap(),
        fresh
    );
}

#[test]
fn expired_credential_stops_exec_and_proxy_before_launching_an_agent() {
    let f = Fixture::new();
    f.cli("if [ \"$1\" = doctor ] || [ \"$1\" = login ]; then exit 0; fi\ntouch \"$AAS_TEST_ROOT/agent-launched\"\n");
    for args in [
        vec!["exec", "work", "--", "--version"],
        vec!["proxy", "work", "claude"],
    ] {
        let r = f.command().args(args).output().unwrap();
        assert!(!r.status.success());
        assert!(String::from_utf8_lossy(&r.stderr).contains("still expired"));
        assert!(!f.0.join("agent-launched").exists());
    }
}

#[test]
fn native_command_failure_does_not_start_a_relogin_flow() {
    let f = Fixture::new();
    f.cli("if [ \"$1\" = login ] && [ \"$2\" != status ]; then touch \"$AAS_TEST_ROOT/login-started\"; fi\nexit 1\n");
    let r = f.command().args(["refresh", "work"]).output().unwrap();
    assert!(!r.status.success());
    assert!(String::from_utf8_lossy(&r.stderr).contains("check CLI availability"));
    assert!(!f.0.join("login-started").exists());
}

#[test]
fn usage_never_launches_native_codex_and_reuses_failures_until_credentials_change() {
    let f = Fixture::new();
    f.cli("touch \"$AAS_TEST_ROOT/native-launched\"\nexit 1\n");
    let usage = |fresh: bool| {
        let mut command = f.command();
        command.args(["usage", "work", "--json"]);
        if fresh {
            command.arg("--fresh");
        }
        let r = command.output().unwrap();
        assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
        serde_json::from_slice::<serde_json::Value>(&r.stdout).unwrap()["accounts"][0].clone()
    };
    let first = usage(false);
    assert!(first["error"]
        .as_str()
        .unwrap()
        .contains("access token expired"));
    assert_eq!(first["cached"], false);
    assert_eq!(usage(false)["cached"], true);
    std::thread::sleep(std::time::Duration::from_millis(3));
    assert_eq!(
        usage(true)["cached"],
        false,
        "--fresh must bypass an earlier failure"
    );
    f.auth("e30.eyJleHAiOjJ9.sig"); // Different (also expired) credential; no network needed.
    assert_eq!(
        usage(false)["cached"],
        false,
        "native auth changes must invalidate failure reuse"
    );
    let cache: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(f.0.join("usage-cache.json")).unwrap())
            .unwrap();
    assert!(cache["failures"]["codex/work"]["credentialFingerprint"].is_string());
    assert!(!cache.to_string().contains("synthetic"));
    assert!(!f.0.join("native-launched").exists());
}

#[test]
fn expired_auth_does_not_show_a_fresh_success_snapshot_from_an_earlier_credential() {
    let f = Fixture::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    // --fresh discovers the local expiry, invalidating even a still-fresh success observation.
    std::fs::write(f.0.join("usage-cache.json"), json!({"version":1,"entries":{"codex/work":{"fetchedAtMs":now,"usage":{"headline":"old success","meters":[],"notes":[],"error":null}}}}).to_string()).unwrap();
    let r = f
        .command()
        .args(["usage", "work", "--json", "--fresh"])
        .output()
        .unwrap();
    assert!(r.status.success());
    let v: serde_json::Value = serde_json::from_slice(&r.stdout).unwrap();
    assert!(v["accounts"][0]["error"]
        .as_str()
        .unwrap()
        .contains("expired"));
    let cache: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(f.0.join("usage-cache.json")).unwrap())
            .unwrap();
    assert!(cache["entries"]["codex/work"].is_null());
}

/// Runs the commands aas gives, from the first login to the way back to the login before it.
#[test]
fn a_first_account_can_be_added_and_switched_to_by_following_the_hints() {
    let f = Fixture::new();
    std::fs::remove_file(f.0.join("accounts.json")).unwrap();
    let mine = codex_login("me@home.example", "h1", 4_000_000_000);
    let work = codex_login("me@work.example", "w1", 4_000_000_000);
    let live = f.0.join("native/auth.json");
    std::fs::write(&live, &mine).unwrap();
    f.cli(&format!("printf '%s' '{work}' > \"$CODEX_HOME/auth.json\""));
    let run = |command: &str| {
        let args = command.strip_prefix("aas ").unwrap().split_whitespace();
        let r = f.command().args(args).output().unwrap();
        (
            r.status.success(),
            String::from_utf8_lossy(&r.stderr).into_owned(),
        )
    };
    let command = |text: &str, start: &str| {
        let line = text.lines().find(|line| line.contains(start));
        let line = line.unwrap_or_else(|| panic!("no `{start}` in {text}"));
        line[line.find(start).unwrap()..].to_string()
    };

    let (ok, hints) = run("aas login codex my-work");
    assert!(ok, "{hints}");
    assert_eq!(std::fs::read_to_string(&live).unwrap(), mine);
    let load = command(&hints, "aas load");
    let switch = command(&hints, "aas switch");
    assert_eq!(command(&hints, "aas exec"), "aas exec my-work");

    // Whoever skips the first hint gets the same command from the switch.
    let (ok, refusal) = run(&switch);
    assert!(!ok, "{refusal}");
    assert!(refusal.contains("(me@home.example)"), "{refusal}");
    assert_eq!(command(&refusal, "aas load"), load);
    assert_eq!(std::fs::read_to_string(&live).unwrap(), mine);

    for (step, login) in [(&load, &mine), (&switch, &work)] {
        let (ok, text) = run(step);
        assert!(ok, "{step}: {text}");
        assert_eq!(&std::fs::read_to_string(&live).unwrap(), login);
    }
    let (ok, text) = run("aas switch codex me.codex");
    assert!(ok, "{text}");
    assert_eq!(std::fs::read_to_string(&live).unwrap(), mine);

    // Signing in to it again is nothing new.
    let (ok, hints) = run("aas login codex my-work");
    assert!(ok && !hints.contains("aas switch"), "{hints}");
}

#[test]
fn the_name_given_for_a_first_login_is_never_one_that_is_taken() {
    let native = codex_login("work@example.com", "x1", 4_100_000_000);
    let (f, _, _, _) = two_accounts(&native);
    let accounts = json!({"version":1,"accounts":[
        {"provider":"codex","name":"work.codex","email":"work@other.example","addedAt":"2026-01-01",
         "profileType":"isolated"},
        {"provider":"codex","name":"home","email":"home@example.com","addedAt":"2026-01-01",
         "profileType":"isolated"}]});
    std::fs::write(f.0.join("accounts.json"), accounts.to_string()).unwrap();
    let r = f.command().args(["switch", "home"]).output().unwrap();
    let text = String::from_utf8_lossy(&r.stderr);
    assert!(!r.status.success(), "{text}");
    assert!(text.contains("(work@example.com)"), "{text}");
    assert!(
        text.trim_end().ends_with("aas load codex <new-name>"),
        "{text}"
    );
}

/// `codex_login`, in one of the workspaces of that address.
fn in_workspace(email: &str, workspace: &str) -> String {
    let mut login: serde_json::Value =
        serde_json::from_str(&codex_login(email, workspace, 4_000_000_000)).unwrap();
    login["tokens"]["account_id"] = json!(workspace);
    login.to_string()
}

#[test]
fn loading_does_not_replace_the_same_persons_login_of_another_workspace() {
    let team = in_workspace("me@home.example", "team");
    let own = in_workspace("me@home.example", "own");
    let f = Fixture::new();
    std::fs::remove_file(f.0.join("accounts.json")).unwrap();
    let live = f.0.join("native/auth.json");
    let run = |args: &[&str]| {
        let r = f.command().args(args).output().unwrap();
        let text = String::from_utf8_lossy(&r.stderr).into_owned();
        (r.status.success(), text)
    };
    let stored = |name: &str| {
        std::fs::read_to_string(f.0.join(format!("profiles/codex-{name}/auth.json"))).unwrap()
    };
    std::fs::write(&live, &own).unwrap();
    f.cli(&format!("printf '%s' '{team}' > \"$CODEX_HOME/auth.json\""));

    // The hint, the refusal and the plain command all keep both.
    let (ok, text) = run(&["login", "codex", "team"]);
    assert!(ok && text.contains("aas load codex me.codex"), "{text}");
    let (ok, text) = run(&["switch", "team"]);
    assert!(!ok && text.contains("aas load codex me.codex"), "{text}");
    let (ok, text) = run(&["load", "codex", "team"]);
    assert!(!ok && text.contains("aas load codex <new-name>"), "{text}");
    let (ok, text) = run(&["load"]);
    assert!(ok, "{text}");
    assert_eq!((stored("team"), stored("me.codex")), (team, own));

    // An API key has no email, and must not take an account's place either.
    std::fs::write(&live, json!({"OPENAI_API_KEY":"key"}).to_string()).unwrap();
    let (ok, text) = run(&["load", "codex", "team"]);
    assert!(!ok, "{text}");
    // A renewed login of the same workspace still does.
    let renewed = in_workspace("me@home.example", "own")
        .replace(r#""refresh_token":"own""#, r#""refresh_token":"own2""#);
    assert_ne!(renewed, stored("me.codex"));
    std::fs::write(&live, &renewed).unwrap();
    let (ok, text) = run(&["load", "codex"]);
    assert!(ok, "{text}");
    assert_eq!(stored("me.codex"), renewed);
}

#[test]
fn loading_replaces_a_key_or_another_persons_login_only_when_told_to() {
    let f = Fixture::new();
    std::fs::remove_file(f.0.join("accounts.json")).unwrap();
    let key = |key: &str| json!({"OPENAI_API_KEY": key}).to_string();
    let load = |login: &str, args: &[&str]| {
        std::fs::write(f.0.join("native/auth.json"), login).unwrap();
        let r = f.command().args(["load", "codex"]).args(args).output();
        let r = r.unwrap();
        let text = String::from_utf8_lossy(&r.stderr).into_owned();
        (r.status.success(), text)
    };
    let stored = |name: &str| {
        std::fs::read_to_string(f.0.join(format!("profiles/codex-{name}/auth.json"))).unwrap()
    };

    // A key does not say whose it is.
    let (ok, text) = load(&key("k1"), &[]);
    assert!(ok, "{text}");
    let (ok, text) = load(&key("k2"), &[]);
    assert!(
        !ok && text.contains("aas load codex personal.codex"),
        "{text}"
    );
    assert_eq!(stored("personal.codex"), key("k1"));
    let me = in_workspace("me@home.example", "own");
    let (ok, text) = load(&me, &["personal.codex"]);
    assert!(!ok && text.contains("aas load codex <new-name>"), "{text}");
    assert_eq!(stored("personal.codex"), key("k1"));
    let (ok, text) = load(&key("k2"), &["personal.codex"]);
    assert!(ok, "{text}");
    assert_eq!(stored("personal.codex"), key("k2"));

    // The advice for an account that is now someone else's works.
    let (ok, text) = load(&me, &["work"]);
    assert!(ok, "{text}");
    let new = in_workspace("new@home.example", "new");
    let (ok, text) = load(&new, &["work"]);
    assert!(
        !ok && text.contains("aas email") && stored("work") == me,
        "{text}"
    );
    let email = ["email", "work", "new@home.example"];
    let r = f.command().args(email).output().unwrap();
    assert!(r.status.success(), "{r:?}");
    let (ok, text) = load(&new, &["work"]);
    assert!(ok && stored("work") == new, "{text}");
}

#[test]
fn what_a_credential_holds_does_not_reach_the_terminal_raw() {
    let odd = codex_login(
        "\u{1b}]0;x\u{7}me\n  aas load codex work@x",
        "x1",
        4_100_000_000,
    );
    let (f, _, _, _) = two_accounts(&odd);
    let accounts = json!({"version":1,"accounts":[
        {"provider":"codex","name":"work","email":"work@example.com","addedAt":"2026-01-01",
         "profileType":"isolated"}]});
    std::fs::write(f.0.join("accounts.json"), accounts.to_string()).unwrap();
    for args in [&["switch", "work"][..], &["load", "codex", "work"]] {
        let r = f.command().args(args).output().unwrap();
        let text = String::from_utf8_lossy(&r.stderr);
        assert!(!r.status.success(), "{text}");
        assert!(!text.trim_end().contains(char::is_control), "{text:?}");
    }

    // A name with a leading dash would be taken for an option.
    let dash = codex_login("-x@example.com", "x1", 4_100_000_000);
    std::fs::write(f.0.join("native/auth.json"), dash).unwrap();
    let r = f.command().args(["switch", "work"]).output().unwrap();
    let text = String::from_utf8_lossy(&r.stderr);
    assert!(text.contains("aas load codex <new-name>"), "{text}");
}

#[test]
fn signing_in_again_to_the_active_account_says_how_the_cli_gets_the_new_login() {
    let f = Fixture::new();
    std::fs::remove_file(f.0.join("accounts.json")).unwrap();
    for (command, hint) in [
        ("login codex w --long-lived", true), // the flag means nothing to codex
        ("switch w", false),
        ("login codex w", true),
    ] {
        let login = codex_login("me@work.example", command, 4_000_000_000);
        f.cli(&format!(
            "printf '%s' '{login}' > \"$CODEX_HOME/auth.json\""
        ));
        let r = f.command().args(command.split(' ')).output().unwrap();
        let text = String::from_utf8_lossy(&r.stderr);
        assert!(r.status.success(), "{text}");
        assert_eq!(text.contains("aas switch codex w"), hint, "{text}");
    }
}

/// The agent renews its login on its own, so the one it uses can be the only copy that works.
#[test]
fn signing_in_again_to_a_loaded_account_keeps_the_login_the_cli_uses() {
    let me = |refresh: &str, exp| codex_login("me@home.example", refresh, exp);
    let other = |refresh: &str, exp| codex_login("other@work.example", refresh, exp);
    let f = Fixture::new();
    std::fs::remove_file(f.0.join("accounts.json")).unwrap();
    let live = f.0.join("native/auth.json");
    let read = |path: PathBuf| std::fs::read_to_string(path).unwrap_or_default();
    let stored = |name: &str| read(f.0.join(format!("profiles/codex-{name}/auth.json")));
    let run = |args: &[&str]| {
        let r = f.command().args(args).output().unwrap();
        let text = String::from_utf8_lossy(&r.stderr).into_owned();
        assert!(r.status.success(), "{args:?}: {text}");
        text
    };
    let sign_in = |login: &str| {
        f.cli(&format!(
            "printf '%s' '{login}' > \"$CODEX_HOME/auth.json\""
        ));
        run(&["login", "codex", "me"])
    };
    std::fs::write(&live, other("o1", 4_000_000_000)).unwrap();
    run(&["load", "codex", "other"]);
    std::fs::write(&live, me("m1", 4_000_000_000)).unwrap();
    run(&["load", "codex", "me"]);

    // The CLI uses this very account, renewed or not, so it gets the new login.
    for (before, new) in [("m1", "m2"), ("renewed", "m3")] {
        std::fs::write(&live, me(before, 4_000_000_000)).unwrap();
        let text = sign_in(&me(new, 4_100_000_000));
        assert!(!text.contains("aas switch"), "{text}");
        assert_eq!(read(live.clone()), me(new, 4_100_000_000));
        assert_eq!(stored("me"), read(live.clone()));
        assert!(!read(f.0.join(".active.json")).contains("me"), "{text}");
    }

    // It has renewed the login of another account, which has only the older one.
    std::fs::write(&live, other("o2", 4_100_000_000)).unwrap();
    let text = sign_in(&me("m4", 4_200_000_000));
    assert!(text.contains("aas switch codex me"), "{text}");
    assert_eq!(read(live.clone()), other("o2", 4_100_000_000));
    assert_eq!(stored("me"), me("m4", 4_200_000_000));
    // The command it gives saves that one first.
    run(&["switch", "codex", "me"]);
    assert_eq!(stored("other"), other("o2", 4_100_000_000));
    assert_eq!(read(live.clone()), me("m4", 4_200_000_000));

    // With this account active, the CLI gets the login, and the other one is saved all the same.
    std::fs::write(&live, other("o3", 4_200_000_000)).unwrap();
    sign_in(&me("m5", 4_300_000_000));
    assert_eq!(stored("other"), other("o3", 4_200_000_000));
    assert_eq!(read(live.clone()), me("m5", 4_300_000_000));

    // A login nobody has stored stays.
    let unknown = codex_login("new@else.example", "n1", 4_000_000_000);
    std::fs::write(&live, &unknown).unwrap();
    sign_in(&me("m6", 4_400_000_000));
    assert_eq!(read(live.clone()), unknown);
    assert_eq!(stored("me"), me("m6", 4_400_000_000));

    // Signed out, the CLI gets it.
    std::fs::remove_file(&live).unwrap();
    sign_in(&me("m7", 4_500_000_000));
    assert_eq!(read(live), me("m7", 4_500_000_000));
}

#[test]
fn removing_the_account_the_cli_uses_says_how_to_switch_afterwards() {
    let work = codex_login("work@example.com", "w1", 4_000_000_000);
    let (f, _, home, live) = two_accounts(&work);
    let aside = format!("move this file aside: {}", live.display());
    let run = |args: &[&str]| {
        let r = f.command().args(args).output().unwrap();
        let text = String::from_utf8_lossy(&r.stderr).into_owned();
        (r.status.success(), text)
    };
    let (ok, text) = run(&["remove", "codex", "work", "--yes"]);
    assert!(ok && text.contains(&aside), "{text}");
    assert_eq!(std::fs::read_to_string(&live).unwrap(), work);
    let (ok, text) = run(&["switch", "codex", "home"]);
    assert!(!ok && text.contains(&aside), "{text}");
    std::fs::rename(&live, f.0.join("aside")).unwrap();
    let (ok, text) = run(&["switch", "codex", "home"]);
    assert!(ok, "{text}");
    assert_eq!(
        std::fs::read_to_string(&live).unwrap(),
        std::fs::read_to_string(&home).unwrap()
    );
    // Another account has the same login, so nothing stands in the way.
    let (ok, text) = run(&["load", "codex", "again"]);
    assert!(ok, "{text}");
    let (ok, text) = run(&["remove", "codex", "again", "--yes"]);
    assert!(ok && !text.contains("aside"), "{text}");
    // The CLI uses another account's login.
    let (f, _, _, _) = two_accounts(&work);
    let r = f
        .command()
        .args(["remove", "codex", "home", "--yes"])
        .output();
    let text = String::from_utf8(r.unwrap().stderr).unwrap();
    assert!(!text.contains("aside"), "{text}");
    // The active account's CLI has been signed in to another one since, which must not be given up.
    let stranger = codex_login("new@else.example", "n1", 4_000_000_000);
    let (f, _, _, live) = two_accounts(&work);
    let run = |args: &[&str]| f.command().args(args).output().unwrap();
    assert!(run(&["switch", "codex", "work"]).status.success());
    std::fs::write(&live, stranger).unwrap();
    let text = String::from_utf8(run(&["remove", "codex", "work", "--yes"]).stderr).unwrap();
    assert!(!text.contains("aside"), "{text}");
}

/// The browser signs in to the workspace used last, which need not be the account's.
#[test]
fn signing_in_again_does_not_replace_the_login_of_another_workspace() {
    let f = Fixture::new();
    std::fs::remove_file(f.0.join("accounts.json")).unwrap();
    let stored = |provider: &str, name: &str| {
        let home = f.0.join(format!("profiles/{provider}-{name}"));
        std::fs::read_to_string(home.join("auth.json")).unwrap_or_default()
    };
    let sign_in = |provider: &str, login: &str, name: &str| {
        let home = if provider == "codex" {
            "CODEX_HOME"
        } else {
            "GROK_HOME"
        };
        let cli = f.0.join("bin").join(provider);
        std::fs::write(
            &cli,
            format!("#!/bin/sh\nprintf '%s' '{login}' > \"${home}/auth.json\"\n"),
        )
        .unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o700);
        std::fs::set_permissions(&cli, mode).unwrap();
        crate::test_program::settle(&cli);
        let mut command = f.command();
        for name in ["GROK_HOME", "GROK_API_KEY", "GROK_KEY", "XAI_API_KEY"] {
            command.env_remove(name);
        }
        command.args(["login", provider]).args(name.split(' '));
        let r = command.output().unwrap();
        let text = String::from_utf8_lossy(&r.stderr).into_owned();
        (r.status.success(), text)
    };
    let grok = |team: &str, refresh: &str| {
        json!({"issuer":{"key":format!("k-{refresh}"),"refresh_token":refresh,"team_id":team,
            "email":"me@home.example"}})
        .to_string()
    };
    // A team that only the token names.
    let grok_token = |team: &str, refresh: &str| {
        json!({"issuer":{"key":jwt(json!({"team_id":team,"n":refresh})),"refresh_token":refresh,
            "email":"me@home.example"}})
        .to_string()
    };
    let codex = |workspace: &str, refresh: &str| {
        let mut login: serde_json::Value =
            serde_json::from_str(&in_workspace("me@home.example", workspace)).unwrap();
        login["tokens"]["refresh_token"] = json!(refresh);
        login.to_string()
    };
    for (provider, name, first, renewed, other) in [
        (
            "codex",
            "c",
            codex("own", "a"),
            codex("own", "b"),
            codex("team", "c"),
        ),
        (
            "grok",
            "g",
            grok("own", "a"),
            grok("own", "b"),
            grok("team", "c"),
        ),
        (
            "grok",
            "t",
            grok_token("own", "a"),
            grok_token("own", "b"),
            grok_token("team", "c"),
        ),
    ] {
        let (ok, text) = sign_in(provider, &first, name);
        assert!(ok, "{text}");
        let (ok, text) = sign_in(provider, &renewed, name);
        assert!(ok && stored(provider, name) == renewed, "{text}");
        let (ok, text) = sign_in(provider, &other, name);
        assert!(!ok && stored(provider, name) == renewed, "{text}");
        assert!(
            text.contains(&format!("aas login {provider} <new-name>")),
            "{text}"
        );

        // Both ways out that it names.
        let (ok, text) = sign_in(provider, &other, &format!("{name}2"));
        assert!(
            ok && stored(provider, &format!("{name}2")) == other,
            "{text}"
        );
        assert_eq!(stored(provider, name), renewed);
        let kept = f.0.join(format!("profiles/{provider}-{name}/kept"));
        std::fs::write(&kept, "").unwrap();
        let (ok, text) = sign_in(provider, &other, &format!("{name} --replace"));
        assert!(ok && stored(provider, name) == other, "{text}");
        assert!(kept.exists());
    }

    // One of the sign-ins in this file would be lost.
    let several =
        json!({"a":{"key":"k","refresh_token":"a","team_id":"own","email":"me@home.example"},
        "b":{"key":"l","refresh_token":"b","team_id":"team","email":"me@home.example"}})
        .to_string();
    let auth =
        |provider: &str, name: &str| f.0.join(format!("profiles/{provider}-{name}/auth.json"));
    std::fs::write(auth("grok", "g"), &several).unwrap();
    let (ok, text) = sign_in("grok", &grok("own", "d"), "g");
    assert!(!ok && stored("grok", "g") == several, "{text}");

    assert!(text.contains("several sign-ins"), "{text}");

    // What a signed-out CLI leaves behind is not a login to store.
    let good = stored("codex", "c");
    for signed_out in [
        "{}",
        r#"{"tokens":null}"#,
        r#"{"tokens":{"access_token":"","refresh_token":"","account_id":"own","id_token":"x"}}"#,
    ] {
        for name in ["c", "c --replace"] {
            let (ok, text) = sign_in("codex", signed_out, name);
            assert!(!ok && text.contains("signed out"), "{text}");
        }
        std::fs::write(f.0.join("native/auth.json"), signed_out).unwrap();
        for args in [vec!["load", "codex", "c"], vec!["load", "codex"]] {
            let r = f.command().args(args).output().unwrap();
            let text = String::from_utf8_lossy(&r.stderr).into_owned();
            assert!(!r.status.success() && text.contains("signed out"), "{text}");
        }
        assert_eq!(stored("codex", "c"), good);
    }

    // Nothing to lose, and one without an access token is still of its workspace.
    for signed_out in ["{}", r#"{"tokens":null}"#] {
        std::fs::write(auth("codex", "c"), signed_out).unwrap();
        let (ok, text) = sign_in("codex", &codex("own", "e"), "c");
        assert!(ok && stored("codex", "c") == codex("own", "e"), "{text}");
    }
    let mut half: serde_json::Value = serde_json::from_str(&codex("own", "f")).unwrap();
    half["tokens"]["access_token"] = json!("");
    let half = half.to_string();
    std::fs::write(auth("codex", "c"), &half).unwrap();
    let (ok, text) = sign_in("codex", &codex("team", "g"), "c");
    assert!(!ok && stored("codex", "c") == half, "{text}");
    let (ok, text) = sign_in("codex", &codex("own", "g"), "c");
    assert!(ok, "{text}");

    let left = std::fs::read_dir(f.0.join("profiles")).unwrap().flatten();
    let left: Vec<_> = left.map(|entry| entry.file_name()).collect();
    assert!(
        left.iter()
            .all(|name| !name.to_string_lossy().contains("stage")),
        "{left:?}"
    );
}

/// Nobody gets an API key back by signing in.
#[test]
fn signing_in_does_not_replace_an_api_key() {
    let f = Fixture::new();
    let key = |provider: &str, key: serde_json::Value| {
        json!({"provider":provider,"name":format!("{provider}-key"),"addedAt":"2026-01-01",
            "profileType":"isolated","credential":key.to_string()})
    };
    let accounts = [
        key("codex", json!({"OPENAI_API_KEY":"sk"})),
        key("grok", json!({"key":"xai"})),
    ];
    let bundle = f.0.join("bundle.json");
    std::fs::write(
        &bundle,
        json!({"version":1,"accounts":accounts}).to_string(),
    )
    .unwrap();
    let import = ["import", bundle.to_str().unwrap()];
    assert!(f.command().args(import).output().unwrap().status.success());
    f.cli("touch \"$CODEX_HOME/../../started\"");
    for (provider, secret) in [("codex", "sk"), ("grok", "xai")] {
        let name = format!("{provider}-key");
        let r = f
            .command()
            .args(["login", provider, &name])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&r.stderr);
        assert!(
            !r.status.success() && text.contains("has an API key"),
            "{text}"
        );
        let stored = f.0.join(format!("profiles/{provider}-{name}/auth.json"));
        assert!(std::fs::read_to_string(stored).unwrap().contains(secret));
    }
    assert!(
        !f.0.join("started").exists(),
        "said before the browser opens"
    );
    let refresh = f.command().args(["refresh", "grok-key"]).output().unwrap();
    assert!(refresh.status.success(), "{refresh:?}");

    f.cli("printf '%s' '{\"tokens\":{\"access_token\":\"new\"}}' > \"$CODEX_HOME/auth.json\"");
    let args = ["login", "codex", "codex-key", "--replace"];
    let r = f.command().args(args).output().unwrap();
    assert!(r.status.success(), "{r:?}");
    let stored = std::fs::read_to_string(f.0.join("profiles/codex-codex-key/auth.json")).unwrap();
    assert!(!stored.contains("sk"), "{stored}");
}
