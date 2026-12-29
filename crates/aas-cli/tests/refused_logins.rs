//! Follows the commands `aas usage` gives for logins that no longer work. Every CLI, login and server
//! is a local fixture.
#![cfg(all(unix, debug_assertions))]

#[path = "../../../tests/test_program.rs"]
mod test_program;

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const FAR: i64 = 4_000_000_000;

fn now_ms() -> i64 {
    let since = std::time::UNIX_EPOCH.elapsed().unwrap();
    since.as_millis() as i64
}

fn jwt(expires: i64) -> String {
    use base64::Engine;
    let claims = json!({ "exp": expires, "new": expires == FAR }).to_string();
    let body = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
    format!("e30.{body}.sig")
}
fn codex(expires: i64, refresh: &str) -> String {
    json!({"tokens":{"access_token":jwt(expires),"refresh_token":refresh}}).to_string()
}
fn claude(token: &str, expires: i64) -> String {
    json!({"claudeAiOauth":{"accessToken":token,"refreshToken":format!("r-{token}"),
        "expiresAt":expires * 1000}})
    .to_string()
}

/// Takes only the logins made here: refuses every other one, and every renewal. The answer to
/// `replaced` comes after the account has got another login.
fn serve(mut stream: TcpStream, dir: &Path, url: &str) {
    let mut request = Vec::new();
    let mut part = [0; 4096];
    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
        match stream.read(&mut part) {
            Ok(read) if read > 0 => request.extend_from_slice(&part[..read]),
            _ => return,
        }
    }
    let end = request
        .windows(4)
        .position(|end| end == b"\r\n\r\n")
        .unwrap()
        + 4;
    let head = String::from_utf8_lossy(&request[..end]).to_lowercase();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:")?.trim().parse().ok())
        .unwrap_or(0usize);
    // Closing with a part unread would reset the connection.
    while request.len() < end + length {
        match stream.read(&mut part) {
            Ok(read) if read > 0 => request.extend_from_slice(&part[..read]),
            _ => return,
        }
    }
    let sent = String::from_utf8_lossy(&request[end..]).into_owned();
    let request = head;
    let known = ["bearer new".to_string(), format!("bearer {}", jwt(FAR))]
        .iter()
        .any(|token| request.contains(&token.to_lowercase()));
    let colleague = request.contains("bearer colleague\r");
    let organization = ["one", "two"]
        .into_iter()
        .find(|name| request.contains(&format!("bearer {name}\r")));
    let (status, body) = if colleague {
        (
            "200 OK",
            json!({"account":{"email_address":"you@home.example"},"organization":{"uuid":"one"}}),
        )
    } else if let Some(organization) = organization {
        // One person in two organizations.
        (
            "200 OK",
            json!({"account":{"email_address":"me@home.example"},
                "organization":{"uuid":organization}}),
        )
    } else if request.starts_with("post /token") {
        std::fs::write(dir.join("renewals"), "").unwrap();
        if sent.contains("r-alive") {
            (
                "200 OK",
                json!({"access_token":"new","refresh_token":"r-new","expires_in":3600}),
            )
        } else {
            ("400 Bad Request", json!({"error":"invalid_grant"}))
        }
    } else if known {
        (
            "200 OK",
            json!({"five_hour":{"utilization":5},
                "rate_limit":{"primary_window":{"used_percent":5,"window_minutes":300}}}),
        )
    } else if request.contains("bearer resetting") {
        // The first reading is of a window about to end, every later one of the next window.
        // The account's profile is asked for as well, before the usage.
        let usage = request.starts_with("get /api/oauth/usage");
        let first = usage && std::fs::File::create_new(dir.join("read")).is_ok();
        let (used, left) = if first { (90, 4_000) } else { (5, 18_000_000) };
        let reset = now_ms() + left;
        if first {
            std::fs::write(dir.join("reset"), reset.to_string()).unwrap();
        }
        (
            "200 OK",
            json!({"five_hour":{"utilization":used,"resets_at":reset}}),
        )
    } else if request.contains("bearer replaced") && request.starts_with("get /api/oauth/usage") {
        // Only then: a sign-in asks for the profile of the login it replaces.
        let next: &[&str] = if request.contains("replaced-by-none") {
            &["remove", "my work", "--yes"]
        } else {
            &["login", "claude", "my work"]
        };
        let output = aas(dir, url, next);
        assert!(output.status.success(), "{output:?}");
        ("429 Too Many Requests", json!({"error":"limited"}))
    } else {
        ("401 Unauthorized", json!({"error":"refused"}))
    };
    let body = body.to_string();
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         anthropic-ratelimit-unified-5h-utilization: 0.05\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn aas(dir: &Path, url: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_aas"))
        .args(args)
        .env_clear()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", dir.join("bin").display()),
        )
        .env("HOME", dir.join("home"))
        .env("TMPDIR", dir)
        .env("AAS_CONFIG_DIR", dir.join("aas"))
        .env("AAS_NO_KEYCHAIN", "1")
        .env("AAS_TEST_CLAUDE_TOKEN_URL", format!("{url}/token"))
        .env("AAS_TEST_USAGE_BASE", url)
        .env("AAS_CLAUDE_CODE_OAUTH_TOKEN", "new")
        // Nothing else may reach the network.
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

struct Fixture {
    dir: PathBuf,
    url: String,
}
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("aas-refused-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::create_dir_all(dir.join("home")).unwrap();
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let at = (dir.clone(), url.clone());
        std::thread::spawn(move || {
            for stream in server.incoming().flatten() {
                let (dir, url) = at.clone();
                std::thread::spawn(move || serve(stream, &dir, &url));
            }
        });
        let f = Self { dir, url };
        // The Keychain has nothing.
        f.program("security", "exit 44");
        // `doctor` renews a login whose refresh token still works.
        f.program(
            "codex",
            &format!(
                "case \"$1 $2\" in\n\
                 doctor*) grep -q r-alive \"$CODEX_HOME/auth.json\" || exit 0 ;;\n\
                 'login status') exit 0 ;;\n\
                 esac\nprintf '%s' '{}' > \"$CODEX_HOME/auth.json\"",
                codex(FAR, "r-new")
            ),
        );
        f.program(
            "claude",
            &format!(
                "[ \"$1\" = setup-token ] && exit 0\n\
                 printf '%s' '{}' > \"$CLAUDE_CONFIG_DIR/.credentials.json\"\n\
                 printf '%s' '{}' > \"$CLAUDE_CONFIG_DIR/.claude.json\"",
                claude("new", FAR),
                json!({"oauthAccount":{"emailAddress":"me@home.example",
                    "organizationUuid":"one"}})
            ),
        );
        f
    }
    fn program(&self, name: &str, body: &str) {
        let path = self.dir.join("bin").join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        crate::test_program::settle(&path);
    }
    fn aas(&self, args: &[&str]) -> Output {
        aas(&self.dir, &self.url, args)
    }
    fn import(&self, provider: &str, credential: &str) {
        let bundle = self.dir.join("bundle.json");
        let account = json!({"provider":provider,"name":"my work","addedAt":"2026-01-01",
            "profileType":"isolated","credential":credential});
        let document = json!({"version":1,"accounts":[account]}).to_string();
        std::fs::write(&bundle, document).unwrap();
        let output = self.aas(&["import", bundle.to_str().unwrap()]);
        assert!(output.status.success(), "{output:?}");
    }
    fn error(&self) -> Option<String> {
        let output = self.aas(&["usage", "--json", "--fresh"]);
        assert!(output.status.success(), "{output:?}");
        let usage: Value = serde_json::from_slice(&output.stdout).unwrap();
        usage["accounts"][0]["error"].as_str().map(String::from)
    }
    /// Run a command as it was given.
    fn follow(&self, command: &str) -> Output {
        let args = command.strip_prefix("aas ").unwrap();
        let (before, rest) = args.split_once("'my work'").expect(command);
        let mut args: Vec<_> = before.split_whitespace().collect();
        args.push("my work");
        args.extend(rest.split_whitespace());
        self.aas(&args)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
fn last_command(message: &str) -> &str {
    let message = message.trim_end();
    let at = message.rfind("aas ").unwrap_or_else(|| panic!("{message}"));
    &message[at..]
}

#[test]
fn the_command_given_last_makes_usage_work_again() {
    let long_lived = json!({"type":"claude-code-oauth-token","token":"old"}).to_string();
    for (case, provider, credential) in [
        ("cannot be renewed", "claude", claude("old", 1)),
        ("long-lived", "claude", long_lived),
        ("cannot be renewed", "codex", codex(1, "r-dead")),
        (
            "refused before it expired",
            "codex",
            codex(FAR - 1, "r-dead"),
        ),
    ] {
        let f = Fixture::new();
        f.import(provider, &credential);
        let error = f.error().expect(case);
        let output = f.follow(last_command(&error));
        assert!(
            output.status.success(),
            "{provider} {case}: {error}\n{output:?}"
        );
        assert_eq!(f.error(), None, "{provider} {case}: {error}");
    }
}

#[test]
fn an_expired_codex_login_is_renewed_first_and_a_failure_says_what_is_left() {
    for (refresh, renewed) in [("r-alive", true), ("r-dead", false)] {
        let f = Fixture::new();
        f.import("codex", &codex(1, refresh));
        let error = f.error().unwrap();
        let first = error.split('`').nth(1).unwrap_or_else(|| panic!("{error}"));
        assert!(first.starts_with("aas refresh "), "{error}");
        let output = f.follow(first);
        assert_eq!(output.status.success(), renewed, "{output:?}");
        if !renewed {
            let text = String::from_utf8(output.stderr).unwrap();
            let line = text.lines().find(|line| line.contains("aas login"));
            let line = line.unwrap_or_else(|| panic!("{text}"));
            assert!(f.follow(last_command(line)).status.success(), "{line}");
        }
        assert_eq!(f.error(), None);
    }
}

#[test]
fn a_reading_of_the_login_before_is_not_kept_for_the_new_one() {
    let f = Fixture::new();
    f.import("claude", &claude("replaced", FAR));
    assert_eq!(f.error(), None);
    let output = f.aas(&["usage", "--json"]);
    let usage: Value = serde_json::from_slice(&output.stdout).unwrap();
    let account = &usage["accounts"][0];
    assert!(
        account["error"].is_null() && account["meters"][0].is_object(),
        "{usage}"
    );
}

#[test]
fn a_login_removed_while_its_usage_is_read_leaves_nothing() {
    let f = Fixture::new();
    f.import("claude", &claude("replaced-by-none", FAR));
    let error = f.error().unwrap();
    assert!(
        error.contains("changed while its usage was being read"),
        "{error}"
    );
    let cache = std::fs::read_to_string(f.dir.join("aas/usage-cache.json")).unwrap_or_default();
    assert!(!cache.contains("my work"), "{cache}");
}

fn agy(access: &str, refresh: &str) -> String {
    json!({"token":{"access_token":access,"refresh_token":refresh},"auth_method":"consumer"})
        .to_string()
}

/// agy reads its login from the profile and renews it there, so a changed file alone does not say
/// that the login was replaced. Returns the percentages shown and how often agy was asked.
fn agy_usage(during_the_reading: &str) -> (Vec<f64>, usize) {
    let f = Fixture::new();
    f.import("agy", &agy("first", "r-first"));
    f.program(
        "agy",
        &format!(
            "login=$HOME/.gemini/antigravity-cli/antigravity-oauth-token\n\
             echo >> '{runs}'\n\
             left=0.95\n\
             if grep -q r-first \"$login\"; then\n\
             left=0.1\n\
             {during_the_reading}\n\
             fi\n\
             printf '{{\"command\":{{\"data\":{{\"groups\":[{{\"buckets\":[{{\"window\":\"5h\",\
             \"remaining_fraction\":%s}}]}}]}}}}}}' $left",
            runs = f.dir.join("runs").display()
        ),
    );
    let used = |args: &[&str]| {
        let output = f.aas(args);
        let usage: Value = serde_json::from_slice(&output.stdout).unwrap();
        usage["accounts"][0]["meters"][0]["usedPct"]
            .as_f64()
            .unwrap_or_else(|| panic!("{usage}"))
            .round()
    };
    let shown = vec![
        used(&["usage", "--json", "--fresh"]),
        used(&["usage", "--json"]),
    ];
    let runs = std::fs::read_to_string(f.dir.join("runs")).unwrap();
    (shown, runs.lines().count())
}

#[test]
fn an_agy_reading_of_the_login_before_is_not_kept_for_the_new_one() {
    let sign_in = format!(
        "HOME=\"$AAS_REAL_HOME\" AAS_AGY_TOKEN_JSON='{}' '{}' login agy 'my work' >&2 || exit 1",
        agy("second", "r-second"),
        env!("CARGO_BIN_EXE_aas")
    );
    assert_eq!(agy_usage(&sign_in), (vec![5.0, 5.0], 2));
}

#[test]
fn an_agy_reading_that_renews_its_own_login_is_kept() {
    let renew = format!("printf '%s' '{}' > \"$login\"", agy("renewed", "r-first"));
    assert_eq!(agy_usage(&renew), (vec![90.0, 90.0], 1));
}

#[test]
fn a_reading_is_replaced_once_its_window_has_been_reset() {
    let f = Fixture::new();
    f.import("claude", &claude("resetting", FAR));
    let read = || {
        let output = f.aas(&["usage", "--json"]);
        let usage: Value = serde_json::from_slice(&output.stdout).unwrap();
        let account = &usage["accounts"][0];
        let used = account["meters"][0]["usedPct"].as_f64();
        (used, account["cached"].as_bool().unwrap())
    };
    assert_eq!(read(), (Some(90.0), false));
    let reset: i64 = std::fs::read_to_string(f.dir.join("reset"))
        .unwrap()
        .parse()
        .unwrap();
    let left = reset - now_ms();
    std::thread::sleep(std::time::Duration::from_millis(left.max(0) as u64 + 50));
    assert_eq!(read(), (Some(5.0), false));
    // The new window's reading is kept as usual.
    assert_eq!(read(), (Some(5.0), true));
}

#[test]
fn a_session_that_cannot_start_says_how_to_sign_in() {
    for (provider, credential) in [("claude", claude("old", 1)), ("codex", codex(1, "r-dead"))] {
        let f = Fixture::new();
        f.import(provider, &credential);
        let output = f.aas(&["exec", "my work"]);
        assert!(!output.status.success());
        let text = String::from_utf8(output.stderr).unwrap();
        assert!(!text.contains("to diagnose"), "{text}");
        assert!(f.follow(last_command(&text)).status.success(), "{text}");
    }
}

/// agy rewrites the native login whenever it renews its token; `list` and `usage` must still say
/// which account it is, and only as long as it is that account's login.
#[test]
fn a_native_agy_login_that_was_renewed_is_still_marked() {
    let f = Fixture::new();
    f.import("agy", &agy("first", "r-first"));
    f.program("agy", "exit 1");
    let native = f.dir.join("home/.gemini/antigravity-cli");
    std::fs::create_dir_all(&native).unwrap();
    let marked = |login: String| {
        std::fs::write(native.join("antigravity-oauth-token"), login).unwrap();
        let shown = |args: &[&str]| String::from_utf8(f.aas(args).stdout).unwrap();
        (
            shown(&["list", "agy"]).contains("current in system"),
            shown(&["usage", "agy"]).contains('◆'),
        )
    };
    assert_eq!(marked(agy("first", "r-first")), (true, true));
    assert_eq!(marked(agy("renewed", "r-first")), (true, true));
    assert_eq!(marked(agy("other", "r-other")), (false, false));
}

/// Without a name both would be `personal.claude`, and loading would replace the new account.
#[test]
fn a_first_claude_login_does_not_suggest_its_own_name_for_the_one_in_use() {
    let f = Fixture::new();
    let native = f.dir.join("home/.claude");
    std::fs::create_dir_all(&native).unwrap();
    std::fs::write(native.join(".credentials.json"), claude("mine", FAR)).unwrap();
    for (args, load) in [
        (&["login", "claude"][..], "aas load claude <new-name>"),
        (
            &["login", "claude", "work"],
            "aas load claude personal.claude",
        ),
    ] {
        let _ = std::fs::remove_dir_all(f.dir.join("aas"));
        let output = f.aas(args);
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success() && text.contains(load), "{text}");
    }
}

#[test]
fn loading_does_not_replace_the_same_persons_login_of_another_organization() {
    let f = Fixture::new();
    let native = f.dir.join("home/.claude");
    std::fs::create_dir_all(&native).unwrap();
    let load = |token: &str, args: &[&str]| {
        std::fs::write(native.join(".credentials.json"), claude(token, FAR)).unwrap();
        let output = f.aas(&[&["load", "claude"], args].concat());
        let text = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.success(), text)
    };
    let stored = |name: &str| {
        let home = f.dir.join(format!("aas/profiles/claude-{name}"));
        std::fs::read_to_string(home.join(".credentials.json")).unwrap()
    };
    assert!(load("one", &["work"]).0);
    let (ok, text) = load("two", &["work"]);
    assert!(!ok && text.contains("aas load claude <new-name>"), "{text}");
    let (ok, text) = load("two", &[]);
    assert!(ok, "{text}");
    assert_eq!(stored("work"), claude("one", FAR));
    assert_eq!(stored("me.claude"), claude("two", FAR));

    // Nobody can say anymore whose an expired login was, so only its name lets it be replaced.
    let work = f.dir.join("aas/profiles/claude-work/.credentials.json");
    std::fs::write(&work, claude("old", 1)).unwrap();
    let (ok, text) = load("one", &[]);
    assert!(!ok && text.contains("aas load claude work"), "{text}");
    assert_eq!(stored("work"), claude("old", 1));
    // The account that has this very login is the one, wherever it is in the list.
    let (ok, text) = load("two", &[]);
    assert!(ok, "{text}");
    assert_eq!(stored("work"), claude("old", 1));
    let (ok, text) = load("one", &["work"]);
    assert!(ok, "{text}");
    assert_eq!(stored("work"), claude("one", FAR));

    // A long-lived token cannot be had back by signing in, so not even its name lets it go.
    let r = f.aas(&["login", "claude", "server", "--long-lived"]);
    assert!(r.status.success(), "{r:?}");
    let r = f.aas(&["email", "server", "me@home.example"]);
    assert!(r.status.success(), "{r:?}");
    let token = stored("server");
    let (ok, text) = load("one", &["server"]);
    assert!(!ok && text.contains("aas load claude <new-name>"), "{text}");
    let r = f.aas(&["remove", "claude", "work", "--yes"]);
    assert!(r.status.success(), "{r:?}");
    let (_, text) = load("one", &[]);
    assert!(!text.contains("aas load claude server"), "{text}");
    assert_eq!(stored("server"), token);
}

/// Any login fits an account that was signed out, so whose it was has to be told another way.
#[test]
fn loading_without_a_name_does_not_pick_a_signed_out_account_of_another_organization() {
    let f = Fixture::new();
    let native = f.dir.join("home/.claude");
    std::fs::create_dir_all(&native).unwrap();
    let load = |token: &str, args: &[&str]| {
        std::fs::write(native.join(".credentials.json"), claude(token, FAR)).unwrap();
        let output = f.aas(&[&["load", "claude"], args].concat());
        let text = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.success(), text)
    };
    let path = |name: &str| {
        f.dir
            .join(format!("aas/profiles/claude-{name}/.credentials.json"))
    };
    let stored = |name: &str| std::fs::read_to_string(path(name)).unwrap();
    let left = r#"{"mcpOAuth":{"x":{"accessToken":"m"}}}"#;
    let sign_out = |name: &str| std::fs::write(path(name), left).unwrap();

    // Of the organization that was noted: it gets its login back.
    assert!(load("one", &["work"]).0);
    sign_out("work");
    let (ok, text) = load("one", &[]);
    assert!(ok && stored("work").contains("r-one"), "{text}");

    // Of another one: a new account.
    sign_out("work");
    let (ok, text) = load("two", &[]);
    assert!(ok, "{text}");
    assert_eq!(stored("work"), left);
    assert_eq!(stored("me.claude"), claude("two", FAR));

    // The new name can be the one of the signed-out account.
    sign_out("me.claude");
    let (ok, text) = load("one", &["work"]);
    assert!(ok, "{text}");
    sign_out("work");
    let r = f.aas(&["remove", "claude", "work", "--yes"]);
    assert!(r.status.success(), "{r:?}");
    let (ok, text) = load("one", &[]);
    assert!(!ok && text.contains("aas load claude me.claude"), "{text}");
    assert_eq!(stored("me.claude"), left);

    // The account that has this very login comes first, wherever it is in the list.
    let (ok, text) = load("two", &["later"]);
    assert!(ok, "{text}");
    let (ok, text) = load("two", &[]);
    assert!(ok, "{text}");
    assert_eq!(stored("me.claude"), left);

    // Its name says it is meant.
    let (ok, text) = load("one", &["me.claude"]);
    assert!(ok && stored("me.claude").contains("r-one"), "{text}");

    // Not even its name is enough if nothing tells whose the login is.
    assert!(load("one", &["personal.claude"]).0);
    sign_out("personal.claude");
    let (ok, text) = load("nobody", &[]);
    assert!(
        !ok && !text.contains("aas load claude personal.claude"),
        "{text}"
    );
    assert_eq!(stored("personal.claude"), left);
}

#[test]
fn loading_without_a_name_does_not_pick_a_signed_out_account_of_another_workspace() {
    let codex = |workspace: &str| {
        use base64::Engine;
        let claims = json!({"exp":FAR,"email":"me@home.example"}).to_string();
        let body = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
        let token = format!("e30.{body}.sig");
        json!({"tokens":{"access_token":token,"id_token":token,"account_id":workspace,
            "refresh_token":format!("r-{workspace}")}})
        .to_string()
    };
    let left = r#"{"tokens":{"account_id":"one"}}"#;
    // Signed out, Codex deletes its file, and then nothing tells the workspace.
    for (after, workspace, taken) in [
        (Some(left), "one", Some(true)),
        (Some(left), "two", Some(false)),
        (None, "one", None),
    ] {
        let f = Fixture::new();
        let native = f.dir.join("home/.codex");
        std::fs::create_dir_all(&native).unwrap();
        let load = |workspace: &str, args: &[&str]| {
            std::fs::write(native.join("auth.json"), codex(workspace)).unwrap();
            f.aas(&[&["load", "codex"], args].concat())
        };
        let r = load("one", &["work"]);
        assert!(r.status.success(), "{r:?}");
        let work = f.dir.join("aas/profiles/codex-work/auth.json");
        match after {
            Some(left) => std::fs::write(&work, left).unwrap(),
            None => std::fs::remove_file(&work).unwrap(),
        }
        let r = load(workspace, &[]);
        assert_eq!(r.status.success(), taken.is_some(), "{r:?}");
        let now = std::fs::read_to_string(&work).ok();
        if taken == Some(true) {
            assert_eq!(now, Some(codex("one")), "{r:?}");
        } else {
            assert_eq!(now.as_deref(), after, "{r:?}");
        }
        if taken.is_none() {
            let text = String::from_utf8_lossy(&r.stderr);
            assert!(text.contains("aas load codex work"), "{text}");
        }
    }
}

/// The one in use can be the only copy that works: Claude renews its login without telling aas.
#[test]
fn signing_in_again_to_a_loaded_account_keeps_the_login_claude_uses() {
    let f = Fixture::new();
    let native = f.dir.join("home/.claude/.credentials.json");
    std::fs::create_dir_all(native.parent().unwrap()).unwrap();
    std::fs::write(&native, claude("one", FAR)).unwrap();
    let loaded = f.aas(&["load", "claude", "work"]);
    assert!(loaded.status.success(), "{loaded:?}");
    std::fs::write(&native, claude("two", FAR)).unwrap();
    let output = f.aas(&["login", "claude", "work"]);
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("aas switch claude work"), "{text}");
    let read = |path: PathBuf| std::fs::read_to_string(path).unwrap();
    let stored = f.dir.join("aas/profiles/claude-work/.credentials.json");
    assert_eq!(read(stored), claude("new", FAR));
    assert_eq!(read(native), claude("two", FAR));
}

/// Claude keeps the logins of MCP servers beside its own, and a new sign-in has none of them.
#[test]
fn signing_in_again_to_a_loaded_account_keeps_its_mcp_logins() {
    let with_mcp = |login: String, server: &str| {
        let mut login: Value = serde_json::from_str(&login).unwrap();
        login["mcpOAuth"] = json!({ "server": server });
        login
    };
    for another_in_use in [false, true] {
        let f = Fixture::new();
        let native = f.dir.join("home/.claude/.credentials.json");
        std::fs::create_dir_all(native.parent().unwrap()).unwrap();
        let old = with_mcp(claude("one", FAR), "kept").to_string();
        std::fs::write(&native, &old).unwrap();
        let loaded = f.aas(&["load", "claude", "work"]);
        assert!(loaded.status.success(), "{loaded:?}");
        if another_in_use {
            let two = with_mcp(claude("two", FAR), "another").to_string();
            std::fs::write(&native, two).unwrap();
        }
        let output = f.aas(&["login", "claude", "work"]);
        assert!(output.status.success(), "{output:?}");
        let stored = f.dir.join("aas/profiles/claude-work/.credentials.json");
        let read = |path: &Path| -> Value {
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
        };
        let new = with_mcp(claude("new", FAR), "kept");
        assert_eq!(read(&stored), new);
        // Here the Keychain refuses to be written, and then the CLI keeps what it had.
        if another_in_use {
            assert_eq!(read(&native)["mcpOAuth"]["server"], "another");
        } else if cfg!(not(target_os = "macos")) {
            assert_eq!(read(&native), new);
        }
    }
}

/// As with Claude's own `/login`, the logins of MCP servers stay where they are, whoever signs in.
/// No account gets those of another one.
#[test]
#[cfg(not(target_os = "macos"))]
fn a_switch_changes_the_login_and_not_the_mcp_logins() {
    let with_mcp = |login: String, servers: &[(&str, &str)]| {
        let mut login: Value = serde_json::from_str(&login).unwrap();
        for (server, token) in servers {
            login["mcpOAuth"][server] = json!({ "accessToken": token });
        }
        login
    };
    let f = Fixture::new();
    let native = f.dir.join("home/.claude/.credentials.json");
    std::fs::create_dir_all(native.parent().unwrap()).unwrap();
    let stored = |name: &str| {
        f.dir
            .join(format!("aas/profiles/claude-{name}/.credentials.json"))
    };
    let read = |path: &Path| -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    };
    let work = with_mcp(claude("one", FAR), &[("tracker", "old")]);
    let home = with_mcp(claude("two", FAR), &[("tracker", "home"), ("wiki", "home")]);
    for (name, login) in [("work", &work), ("home", &home)] {
        std::fs::write(&native, login.to_string()).unwrap();
        let loaded = f.aas(&["load", "claude", name]);
        assert!(loaded.status.success(), "{loaded:?}");
    }
    let switch = |name: &str| {
        let output = f.aas(&["switch", "claude", name]);
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stderr).unwrap() + &String::from_utf8(output.stdout).unwrap()
    };

    let live = [("tracker", "live"), ("mail", "live")];
    let all = [("tracker", "live"), ("mail", "live"), ("wiki", "home")];
    // The same login, one that the stored copy is newer than, and none at all.
    for (login, saved) in [
        (claude("one", FAR), false),
        (claude("one", FAR - 1), false),
        ("{}".into(), false),
        (claude("one", FAR + 1), true),
    ] {
        std::fs::write(&native, with_mcp(login, &live).to_string()).unwrap();
        let text = switch("home");
        assert_eq!(text.contains("Saved the login"), saved, "{text}");
        assert_eq!(read(&native), with_mcp(claude("two", FAR), &all));
        assert_eq!(read(&stored("home")), home);
        let expires = if saved { FAR + 1 } else { FAR };
        let work = with_mcp(claude("one", expires), &[("tracker", "old")]);
        assert_eq!(read(&stored("work")), work);
        let text = switch("work");
        assert!(!text.contains("Saved the login"), "{text}");
        assert_eq!(read(&native), with_mcp(claude("one", expires), &all));
        // Loading it again, as aas advises for a login that was renewed, does not add the others'.
        let loaded = f.aas(&["load", "claude", "work"]);
        assert!(loaded.status.success(), "{loaded:?}");
        assert_eq!(read(&stored("work")), work);
    }
}

/// A loaded account runs in Claude's own home, where the MCP logins can be those of others.
#[test]
fn exec_does_not_store_the_mcp_logins_in_use() {
    let f = Fixture::new();
    f.program(
        "claude",
        "echo started in \"${CLAUDE_CONFIG_DIR-its own home}\"",
    );
    let native = f.dir.join("home/.claude/.credentials.json");
    std::fs::create_dir_all(native.parent().unwrap()).unwrap();
    std::fs::write(&native, claude("one", FAR)).unwrap();
    let loaded = f.aas(&["load", "claude", "work"]);
    assert!(loaded.status.success(), "{loaded:?}");
    let mut live: Value = serde_json::from_str(&claude("one", FAR)).unwrap();
    live["mcpOAuth"] = json!({"server":{"accessToken":"live"}});
    std::fs::write(&native, live.to_string()).unwrap();
    let output = f.aas(&["exec", "work"]);
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("started in its own home"), "{output:?}");
    let read = |path: PathBuf| std::fs::read_to_string(path).unwrap();
    let stored = f.dir.join("aas/profiles/claude-work/.credentials.json");
    assert_eq!(read(stored), claude("one", FAR));
    assert_eq!(read(native), live.to_string());
}

/// The token of an MCP server stays in Claude's own file: no account, log or message gets it.
#[test]
fn an_mcp_token_in_use_is_neither_printed_nor_stored() {
    const SECRET: &str = "mcp-secret-in-use";
    fn holders(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                holders(&entry.path(), found);
            } else if kind.is_file() {
                let bytes = std::fs::read(entry.path()).unwrap();
                if String::from_utf8_lossy(&bytes).contains(SECRET) {
                    found.push(entry.path());
                }
            }
        }
    }
    let f = Fixture::new();
    let native = f.dir.join("home/.claude/.credentials.json");
    std::fs::create_dir_all(native.parent().unwrap()).unwrap();
    for (name, token) in [("work", "one"), ("home", "two")] {
        std::fs::write(&native, claude(token, FAR)).unwrap();
        let loaded = f.aas(&["load", "claude", name]);
        assert!(loaded.status.success(), "{loaded:?}");
    }
    let put = |login: &str| {
        let mut login: Value = serde_json::from_str(login).unwrap();
        login["mcpOAuth"] = json!({"server":{"accessToken":SECRET,"refreshToken":SECRET}});
        std::fs::write(&native, login.to_string()).unwrap();
    };
    let check = |args: &[&str], succeeds: bool| {
        let output = f.aas(args);
        assert_eq!(output.status.success(), succeeds, "{args:?} {output:?}");
        for text in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(text);
            assert!(!text.contains(SECRET), "{args:?} printed it");
        }
        let mut found = Vec::new();
        holders(&f.dir, &mut found);
        assert_eq!(found, std::slice::from_ref(&native), "after {args:?}");
    };
    put(&claude("one", FAR + 1));
    // The Keychain of this fixture refuses to be written on macOS. Going back then changes nothing.
    check(
        &["switch", "claude", "home"],
        cfg!(not(target_os = "macos")),
    );
    check(&["switch", "claude", "work"], true);
    put(&claude("one", FAR));
    check(&["load", "claude", "work"], true);
    check(&["list", "--debug"], true);
    check(&["usage", "--fresh", "--json"], true);
    check(&["export", "--all"], true);
    check(&["refresh", "work"], true);
    check(&["login", "claude", "home", "--replace"], true);
    // Refused, as nobody owns it, and with a file that cannot be read.
    put(&claude("stranger", 1));
    check(&["switch", "claude", "home"], false);
    std::fs::write(&native, format!("{{\"mcpOAuth\":\"{SECRET}\"")).unwrap();
    check(&["switch", "claude", "home"], false);
}

#[test]
fn what_another_account_left_behind_is_not_taken_over() {
    let f = Fixture::new();
    let native = f.dir.join("home/.claude/.credentials.json");
    std::fs::create_dir_all(native.parent().unwrap()).unwrap();
    std::fs::write(&native, claude("one", FAR)).unwrap();
    for name in ["work", "other"] {
        let loaded = f.aas(&["load", "claude", name]);
        assert!(loaded.status.success(), "{loaded:?}");
    }
    let left = json!({"mcpOAuth":{"server":"another"}}).to_string();
    let stored = f.dir.join("aas/profiles/claude-work/.credentials.json");
    for active in ["other", "work"] {
        let marker = json!({ "claude": active }).to_string();
        std::fs::write(f.dir.join("aas/.active.json"), marker).unwrap();
        std::fs::write(&native, &left).unwrap();
        let output = f.aas(&["login", "claude", "work"]);
        assert!(output.status.success(), "{output:?}");
        let stored = std::fs::read_to_string(&stored).unwrap();
        assert!(!stored.contains("another"), "{stored}");
        let native = std::fs::read_to_string(&native).unwrap();
        assert!(native.contains("another"), "{native}");
    }
}

/// The variable outlives the login in the user's shell, where `aas load` would store what it holds.
#[test]
fn a_login_does_not_suggest_loading_while_a_variable_hides_the_one_in_use() {
    let f = Fixture::new();
    let native = f.dir.join("home/.claude");
    std::fs::create_dir_all(&native).unwrap();
    std::fs::write(native.join(".credentials.json"), claude("mine", FAR)).unwrap();
    f.program("with-token", "CLAUDE_CODE_OAUTH_TOKEN=other exec \"$@\"");
    let output = Command::new(f.dir.join("bin/with-token"))
        .args([env!("CARGO_BIN_EXE_aas"), "login", "claude", "work"])
        .env_clear()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", f.dir.join("bin").display()),
        )
        .env("HOME", f.dir.join("home"))
        .env("AAS_CONFIG_DIR", f.dir.join("aas"))
        .env("AAS_NO_KEYCHAIN", "1")
        .env("AAS_TEST_USAGE_BASE", &f.url)
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("CLAUDE_CODE_OAUTH_TOKEN is set"), "{text}");
    assert!(!text.contains("aas load"), "{text}");
}

/// Claude's login does not name its organization, and has usually expired when one signs in again.
#[test]
fn signing_in_again_does_not_replace_the_login_of_another_organization() {
    let f = Fixture::new();
    let sign_in = |token: &str, args: &[&str]| {
        let login = claude(token, FAR);
        f.program(
            "claude",
            &format!(
                "[ \"$1\" = setup-token ] && exit 0\n\
                 printf '%s' '{login}' > \"$CLAUDE_CONFIG_DIR/.credentials.json\""
            ),
        );
        let output = f.aas(&[&["login", "claude"], args].concat());
        let text = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.success(), text)
    };
    let work = f.dir.join("aas/profiles/claude-work/.credentials.json");
    let stored = || std::fs::read_to_string(&work).unwrap();
    let run = |args: &[&str]| {
        let output = f.aas(args);
        assert!(output.status.success(), "{output:?}");
    };
    assert!(sign_in("one", &["work"]).0);
    let (ok, text) = sign_in("two", &["work"]);
    assert!(
        !ok && text.contains("aas login claude <new-name>"),
        "{text}"
    );
    assert_eq!(stored(), claude("one", FAR));

    let expired = claude("one-old", 1);
    std::fs::write(&work, &expired).unwrap();
    let (ok, text) = sign_in("two", &["work"]);
    assert!(!ok && stored() == expired, "{text}");
    let (ok, text) = sign_in("one", &["work"]);
    assert!(ok && stored() == claude("one", FAR), "{text}");

    // An imported login may be of any organization, and so is the one of a new owner.
    let bundle = f.dir.join("bundle.json");
    let account = json!({"provider":"claude","name":"work","addedAt":"2026-01-01",
        "email":"me@home.example","credential":expired});
    let document = json!({"version":1,"accounts":[account]}).to_string();
    std::fs::write(&bundle, document).unwrap();
    run(&["import", bundle.to_str().unwrap()]);
    let (ok, text) = sign_in("two", &["work"]);
    assert!(ok && stored() == claude("two", FAR), "{text}");
    std::fs::write(&work, &expired).unwrap();
    run(&["email", "work", "someone@else.example"]);
    run(&["email", "work", "me@home.example"]);
    let (ok, text) = sign_in("one", &["work"]);
    assert!(ok && stored() == claude("one", FAR), "{text}");

    // A long-lived token is only replaced by another one.
    let long = ["login", "claude", "server", "--long-lived"];
    run(&long);
    let server = f.dir.join("aas/profiles/claude-server/.credentials.json");
    let token = std::fs::read_to_string(&server).unwrap();
    let (ok, text) = sign_in("one", &["server"]);
    assert!(
        !ok && text.contains("aas login claude server --long-lived"),
        "{text}"
    );
    assert_eq!(std::fs::read_to_string(&server).unwrap(), token);
    run(&long);
}

/// Claude writes down in its home who signed in. In a profile that also tells of a `/login` made
/// there; after a sign-in it tells what Anthropic could not be asked.
#[test]
fn what_claude_wrote_down_tells_the_organization_of_a_sign_in() {
    let f = Fixture::new();
    let written = |organization: &str| {
        json!({"oauthAccount":{"emailAddress":"me@home.example","organizationUuid":organization}})
            .to_string()
    };
    // `token` is one the server knows (`one`, `two`) or not.
    let sign_in = |token: &str, config: &str, args: &[&str]| {
        let login = claude(token, FAR);
        f.program(
            "claude",
            &format!(
                "printf '%s' '{login}' > \"$CLAUDE_CONFIG_DIR/.credentials.json\"\n\
                 printf '%s' '{config}' > \"$CLAUDE_CONFIG_DIR/.claude.json\""
            ),
        );
        let output = f.aas(&[&["login", "claude", "work"], args].concat());
        let text = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.success(), text)
    };
    let home = f.dir.join("aas/profiles/claude-work");
    let work = home.join(".credentials.json");
    let stored = || std::fs::read_to_string(&work).unwrap();
    let old = claude("old", 1);
    let expire = || std::fs::write(&work, &old).unwrap();

    // The profile request fails: Claude's own record decides, and without one nothing is replaced.
    assert!(sign_in("one", "{}", &[]).0);
    expire();
    let (ok, text) = sign_in("unasked", &written("two"), &[]);
    assert!(
        !ok && text.contains("another organization") && stored() == old,
        "{text}"
    );
    let (ok, text) = sign_in("unasked", "{}", &[]);
    assert!(
        !ok && text.contains("could not tell") && stored() == old,
        "{text}"
    );
    let (ok, text) = sign_in("unasked", &written("one"), &[]);
    assert!(ok, "{text}");
    expire();
    assert!(!sign_in("two", "{}", &[]).0, "the note was lost");

    // `/login` inside `aas exec` changed the organization.
    std::fs::write(home.join(".claude.json"), written("two")).unwrap();
    let (ok, text) = sign_in("one", "{}", &[]);
    assert!(!ok && stored() == old, "{text}");
    let (ok, text) = sign_in("two", "{}", &[]);
    assert!(ok, "{text}");

    // Replaced on purpose. The profile still says `two`, which is no news.
    expire();
    std::fs::write(home.join("kept"), "").unwrap();
    let (ok, text) = sign_in("one", "{}", &["--replace"]);
    assert!(ok && home.join("kept").exists(), "{text}");
    expire();
    assert!(!sign_in("two", "{}", &[]).0);
    let (ok, text) = sign_in("one", "{}", &[]);
    assert!(ok, "{text}");

    // A bundle without the login says nothing of the one that is there.
    expire();
    let bundle = f.dir.join("bundle.json");
    let account = json!({"provider":"claude","name":"work","addedAt":"2026-01-01",
        "email":"me@home.example","meta":{"organization":"two"}});
    std::fs::write(
        &bundle,
        json!({"version":1,"accounts":[account]}).to_string(),
    )
    .unwrap();
    assert!(f
        .aas(&["import", bundle.to_str().unwrap()])
        .status
        .success());
    let (ok, text) = sign_in("one", "{}", &[]);
    assert!(ok, "{text}");

    // Signed out in Claude's home: not even on purpose does that replace a login.
    let left = r#"{"mcpOAuth":{"x":{"accessToken":"m"}}}"#;
    f.program(
        "claude",
        &format!("printf '%s' '{left}' > \"$CLAUDE_CONFIG_DIR/.credentials.json\""),
    );
    let before = stored();
    let r = f.aas(&["login", "claude", "work", "--replace"]);
    assert!(!r.status.success() && stored() == before, "{r:?}");

    // Signed out: there is no login to lose. The account's logins of MCP servers stay.
    std::fs::write(&work, left).unwrap();
    let (ok, text) = sign_in("two", "{}", &[]);
    let mut kept: Value = serde_json::from_str(left).unwrap();
    let login: Value = serde_json::from_str(&claude("two", FAR)).unwrap();
    kept["claudeAiOauth"] = login["claudeAiOauth"].clone();
    assert!(ok, "{text}");
    assert_eq!(serde_json::from_str::<Value>(&stored()).unwrap(), kept);
}

/// Claude's own login is offered in place of a sign-in only if `aas load` would take it.
#[test]
fn a_refused_renewal_does_not_offer_the_login_of_another_organization() {
    let f = Fixture::new();
    let native = f.dir.join("home/.claude/.credentials.json");
    std::fs::create_dir_all(native.parent().unwrap()).unwrap();
    std::fs::write(&native, claude("one", FAR)).unwrap();
    assert!(f.aas(&["load", "claude", "work"]).status.success());
    let stored = f.dir.join("aas/profiles/claude-work/.credentials.json");
    std::fs::write(stored, claude("old", 1)).unwrap();
    for (organization, offered) in [("two", false), ("one", true)] {
        std::fs::write(&native, claude(organization, FAR)).unwrap();
        let output = f.aas(&["refresh", "work", "--no-login"]);
        let text = String::from_utf8_lossy(&output.stderr);
        assert_eq!(text.contains("aas load claude work"), offered, "{text}");
    }
}

/// The login somebody starts with has to stay usable once another account is the default.
#[test]
fn a_loaded_account_runs_beside_the_one_in_use() {
    let f = Fixture::new();
    // Says which login it runs with, and where.
    f.program(
        "claude",
        "home=\"${CLAUDE_CONFIG_DIR:-$HOME/.claude}\"; echo \"in $home\"; cat \"$home/.credentials.json\"",
    );
    let native = f.dir.join("home/.claude/.credentials.json");
    std::fs::create_dir_all(native.parent().unwrap()).unwrap();
    let load = |token: &str, expires: i64, name: &str| {
        std::fs::write(&native, claude(token, expires)).unwrap();
        let r = f.aas(&["load", "claude", name]);
        assert!(r.status.success(), "{r:?}");
    };
    let run = |args: &[&str]| {
        let r = f.aas(args);
        let text = [r.stdout, r.stderr].concat();
        (r.status.success(), String::from_utf8(text).unwrap())
    };
    load("one", FAR, "first");
    let (_, text) = run(&["status", "claude"]);
    assert!(text.contains("first (current in system)"), "{text}");
    let (ok, text) = run(&["exec", "first"]);
    assert!(
        ok && text.contains("home/.claude\n") && text.contains("r-one"),
        "{text}"
    );

    load("two", FAR, "second");
    let (_, text) = run(&["status", "claude"]);
    assert!(text.contains("second (current in system)"), "{text}");
    let before = std::fs::read(&native).unwrap();
    let (ok, text) = run(&["exec", "first"]);
    assert!(
        ok && text.contains("profiles/claude-first\n") && text.contains("r-one"),
        "{text}"
    );
    let (ok, text) = run(&["exec", "second"]);
    assert!(
        ok && text.contains("home/.claude\n") && text.contains("r-two"),
        "{text}"
    );
    let (ok, text) = run(&["export", "first"]);
    assert!(ok && text.contains("profiles/claude-first"), "{text}");
    let (ok, text) = run(&["export", "second"]);
    assert!(ok && !text.contains("profiles/"), "{text}");
    assert_eq!(std::fs::read(&native).unwrap(), before);
}

/// The login in use can be the account's own, renewed by the CLI. Then the stored one is out of
/// date, and using it could end both.
#[test]
fn a_loaded_account_does_not_run_on_a_login_that_may_be_out_of_date() {
    let f = Fixture::new();
    let native = f.dir.join("home/.claude/.credentials.json");
    std::fs::create_dir_all(native.parent().unwrap()).unwrap();
    std::fs::write(&native, claude("one", FAR)).unwrap();
    let r = f.aas(&["load", "claude", "first"]);
    assert!(r.status.success(), "{r:?}");
    let stored = f.dir.join("aas/profiles/claude-first/.credentials.json");
    let kept = std::fs::read(&stored).unwrap();
    // Nobody can say whose it is; the same login with a newer token; and signed out.
    let renewed = json!({"claudeAiOauth":{"accessToken":"later","refreshToken":"r-one",
        "expiresAt":(FAR + 1) * 1000}})
    .to_string();
    for login in [Some(claude("unknown", FAR)), Some(renewed), None] {
        match &login {
            Some(login) => std::fs::write(&native, login).unwrap(),
            None => std::fs::remove_file(&native).unwrap(),
        }
        for command in ["exec", "export"] {
            let r = f.aas(&[command, "first"]);
            let text = String::from_utf8_lossy(&r.stderr);
            // An export goes on, to clear what an earlier one left in the shell.
            assert_eq!(r.status.success(), command == "export", "{text}");
            assert!(text.contains("aas switch first"), "{text}");
            assert!(!String::from_utf8_lossy(&r.stdout).contains("profiles/"));
        }
        assert!(!stored.with_file_name("settings.json").exists());
        assert_eq!(std::fs::read(&stored).unwrap(), kept);
    }
}

/// Two people of one organization: only the recorded email tells them apart once the stored login
/// has expired and the one in use was renewed.
#[test]
fn an_expired_loaded_account_runs_beside_a_colleagues() {
    let f = Fixture::new();
    f.program("claude", "echo \"in ${CLAUDE_CONFIG_DIR:-$HOME/.claude}\"");
    let native = f.dir.join("home/.claude/.credentials.json");
    std::fs::create_dir_all(native.parent().unwrap()).unwrap();
    std::fs::write(&native, claude("one", FAR)).unwrap();
    assert!(f.aas(&["load", "claude", "first"]).status.success());
    let stored = f.dir.join("aas/profiles/claude-first/.credentials.json");
    // Expired, but with a refresh token the server would still take.
    std::fs::write(&stored, claude("alive", 1)).unwrap();
    std::fs::write(&native, claude("colleague", FAR)).unwrap();
    let before = std::fs::read(&native).unwrap();
    let r = f.aas(&["exec", "first"]);
    let out = String::from_utf8_lossy(&r.stdout);
    assert!(
        r.status.success() && out.contains("profiles/claude-first\n"),
        "{r:?}"
    );
    assert!(std::fs::read_to_string(&stored)
        .unwrap()
        .contains("\"new\""));
    assert_eq!(std::fs::read(&native).unwrap(), before);
}

/// Renewing it could end the newer login of the same account, so it is refused before that.
#[test]
fn a_run_that_is_refused_renews_nothing() {
    let f = Fixture::new();
    let native = f.dir.join("home/.claude/.credentials.json");
    std::fs::create_dir_all(native.parent().unwrap()).unwrap();
    std::fs::write(&native, claude("one", FAR)).unwrap();
    assert!(f.aas(&["load", "claude", "first"]).status.success());
    let stored = f.dir.join("aas/profiles/claude-first/.credentials.json");
    std::fs::write(&stored, claude("old", 1)).unwrap();
    // Nobody can say whose it is; the same person's; and the same with an email set by hand.
    for (login, email) in [
        ("later", None),
        ("one", None),
        ("one", Some("next@home.example")),
    ] {
        std::fs::write(&native, claude(login, FAR)).unwrap();
        if let Some(email) = email {
            assert!(f.aas(&["email", "first", email]).status.success());
        }
        let r = f.aas(&["exec", "first"]);
        let text = String::from_utf8_lossy(&r.stderr);
        assert!(
            !r.status.success() && text.contains("aas switch first"),
            "{login} {email:?}: {text}"
        );
        assert!(
            !f.dir.join("renewals").exists(),
            "{login} {email:?}: {text}"
        );
    }
}

/// Of two sign-ins in one Grok file, the one still there may have been renewed since.
#[test]
fn a_loaded_grok_account_with_two_logins_is_not_run_on_an_older_copy() {
    let entry = |who: &str, key: &str| {
        json!({"key":key,"refresh_token":format!("r-{key}"),"email":format!("{who}@home.example"),
            "expires_at":"2090-01-01T00:00:00Z","team_id":who})
    };
    let f = Fixture::new();
    f.program("grok", "echo ran");
    let native = f.dir.join("home/.grok/auth.json");
    std::fs::create_dir_all(native.parent().unwrap()).unwrap();
    let both = json!({"a":entry("a", "a1"),"b":entry("b", "b1")});
    std::fs::write(&native, both.to_string()).unwrap();
    let r = f.aas(&["load", "grok", "work"]);
    assert!(r.status.success(), "{r:?}");
    std::fs::write(&native, json!({"a":entry("a", "a2")}).to_string()).unwrap();
    let r = f.aas(&["exec", "work"]);
    let text = String::from_utf8_lossy(&r.stderr);
    assert!(!r.status.success() && r.stdout.is_empty(), "{r:?}");
    assert!(text.contains("aas switch work"), "{text}");
    // The key goes out all the same, but not without a word.
    let r = f.aas(&["export", "work"]);
    let text = String::from_utf8_lossy(&r.stderr);
    assert!(text.contains("aas switch work"), "{r:?}");
}

/// Codex logins name their workspace, so this needs no network. One person can have two.
#[test]
fn a_loaded_codex_account_runs_beside_another_workspace() {
    let codex = |workspace: &str| {
        use base64::Engine;
        let claims = json!({"exp":FAR,"email":"me@home.example"}).to_string();
        let body = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
        let token = format!("e30.{body}.sig");
        json!({"tokens":{"access_token":token,"id_token":token,"account_id":workspace,
            "refresh_token":format!("r-{workspace}")}})
        .to_string()
    };
    let f = Fixture::new();
    f.program(
        "codex",
        "echo \"in ${CODEX_HOME:-$HOME/.codex}\"; cat \"${CODEX_HOME:-$HOME/.codex}/auth.json\"",
    );
    let native = f.dir.join("home/.codex/auth.json");
    std::fs::create_dir_all(native.parent().unwrap()).unwrap();
    std::fs::write(native.with_file_name("config.toml"), "model = \"x\"\n").unwrap();
    for (workspace, name) in [("a", "first"), ("b", "second")] {
        std::fs::write(&native, codex(workspace)).unwrap();
        let r = f.aas(&["load", "codex", name]);
        assert!(r.status.success(), "{r:?}");
    }
    let r = f.aas(&["exec", "first"]);
    let text = String::from_utf8_lossy(&r.stdout);
    assert!(
        text.contains("profiles/codex-first\n") && text.contains("r-a"),
        "{r:?}"
    );
    // It has the settings of the default home.
    assert!(f.dir.join("aas/profiles/codex-first/config.toml").exists());
    let r = f.aas(&["exec", "second"]);
    let text = String::from_utf8_lossy(&r.stdout);
    assert!(
        text.contains("home/.codex\n") && text.contains("r-b"),
        "{r:?}"
    );
}

#[test]
fn a_bundle_can_be_written_to_the_current_folder_and_candidates_show_their_quota() {
    let f = Fixture::new();
    f.import("claude", &claude("new", FAR));
    let status = Command::new(env!("CARGO_BIN_EXE_aas"))
        .args(["export", "--all", "-o", "backup.json"])
        .current_dir(f.dir.join("home"))
        .env_clear()
        .env("HOME", f.dir.join("home"))
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", f.dir.join("bin").display()),
        )
        .env("AAS_CONFIG_DIR", f.dir.join("aas"))
        .env("AAS_NO_KEYCHAIN", "1")
        .status()
        .unwrap();
    assert!(status.success());
    let written = std::fs::metadata(f.dir.join("home/backup.json")).unwrap();
    assert_eq!(written.permissions().mode() & 0o777, 0o600);

    let r = f.aas(&["candidates"]);
    let text = String::from_utf8(r.stdout).unwrap();
    assert!(
        text.starts_with("claude/my work\tcandidate\tquota_available\t5h 95% left"),
        "{text}"
    );
}

/// `aas exec claude work` ran whichever account was picked, with `work` as the prompt.
#[test]
fn a_name_after_a_provider_never_runs_another_account() {
    let f = Fixture::new();
    for (agent, home) in [("claude", "CLAUDE_CONFIG_DIR"), ("codex", "CODEX_HOME")] {
        f.program(
            agent,
            &format!("echo \"ran {agent} in ${{{home}##*/}} with [$*]\""),
        );
    }
    let account = |provider: &str, name: &str, credential: String| {
        json!({"provider":provider,"name":name,"addedAt":"2026-01-01",
            "profileType":"isolated","credential":credential})
    };
    let accounts = [
        account("claude", "home", claude("new", FAR)),
        account("claude", "work", claude("new", FAR)),
        account("claude", "my desk", claude("new", FAR)),
        account("codex", "home.codex", codex(FAR, "r-new")),
        account("codex", "review", codex(FAR, "r-new")),
    ];
    let bundle = f.dir.join("bundle.json");
    std::fs::write(
        &bundle,
        json!({"version":1,"accounts":accounts}).to_string(),
    )
    .unwrap();
    let output = f.aas(&["import", bundle.to_str().unwrap()]);
    assert!(output.status.success(), "{output:?}");
    let run = |line: &str| {
        let r = f.aas(&line.split(' ').collect::<Vec<_>>());
        let text = [r.stdout, r.stderr].concat();
        (r.status.success(), String::from_utf8(text).unwrap())
    };

    for (line, right) in [
        ("exec claude work", "Run it with `aas exec work`."),
        ("claude work", "Run it with `aas exec work`."),
        ("e claude work -p hi", "Run it with `aas exec work`."),
        (
            "exec claude --pick active work",
            "Run it with `aas exec work`.",
        ),
        ("exec claude -b work", "Run it with `aas exec work`."),
        (
            "exec claude --fallback home work",
            "Run it with `aas exec work`.",
        ),
        ("exec claude wrok", "Did you mean `aas exec work`?"),
        ("exec claude claude/work", "Run it with `aas exec work`."),
        ("exec claude claude/wrok", "Did you mean `aas exec work`?"),
        ("exec claude/work", "Did you mean `aas exec work`?"),
        ("exec wrok", "Did you mean `aas exec work`?"),
        ("exec wrok codex", "Did you mean `aas exec work codex`?"),
        ("exec claude personal", "aas exec <account>"),
        ("exec claude personal", "aas exec claude -- personal"),
        // Another provider's account runs this agent through the proxy.
        ("exec claude home.codex", "`aas exec home.codex claude`"),
        ("exec claude codex work", "`aas exec work codex`"),
        ("exec claude codex wrok", "aas exec claude codex -- wrok"),
        ("switch claude wrok", "Did you mean `aas switch work`?"),
        ("switch claude/work", "Did you mean `aas switch work`?"),
        ("switch wrok", "Did you mean `aas switch work`?"),
        ("switch work claude", "Did you mean `aas switch work`?"),
        ("switch wrok claude", "Did you mean `aas switch work`?"),
        ("switch codex home", "home is a claude account."),
        ("switch codex home", "`aas switch home.codex`"),
        ("switch claude home.codex", "`aas switch home.codex`"),
        ("refresh claude wrok", "Did you mean `aas refresh work`?"),
        ("export claude wrok", "Did you mean `aas export work`?"),
        ("hide wrok", "Did you mean `aas hide work`?"),
        ("remove wrok", "Did you mean `aas remove work`?"),
        ("rename wrok job", "`aas rename work <new name>`"),
        ("proxy wrok codex", "`aas proxy work codex`"),
        (
            "switch claude personal",
            "Account not found: claude/personal. See",
        ),
    ] {
        let (ok, text) = run(line);
        assert!(!ok && !text.contains("ran "), "{line}: {text}");
        assert!(text.contains(right), "{line}: {text}");
        assert!(!text.contains("aas load"), "{line}: {text}");
    }

    for (line, ran) in [
        ("exec work", "ran claude in claude-work with []"),
        ("exec work hoem", "ran claude in claude-work with [hoem]"),
        (
            "exec work claude home",
            "ran claude in claude-work with [home]",
        ),
        ("exec claude", "ran claude in claude-"),
        ("exec claude -- work", "with [work]"),
        ("exec codex --pick active -- work", "with [work]"),
        ("exec claude -p work", "with [-p work]"),
        ("exec claude --model work", "with [--model work]"),
        ("exec claude mcp list", "with [mcp list]"),
        ("claude mcp get work", "with [mcp get work]"),
        ("exec claude daemon status", "with [daemon status]"),
        ("exec claude /usage", "with [/usage]"),
        ("exec claude ./work", "with [./work]"),
        ("exec codex resume", "with [resume]"),
        // The agent's own command goes before an account of that name, as it always did.
        ("exec codex review", "with [review]"),
    ] {
        if line.contains("--pick active") {
            // On macOS a Claude switch needs a Keychain that takes the login.
            let (ok, text) = run("switch codex home.codex");
            assert!(ok, "{text}");
        }
        let (ok, text) = run(line);
        assert!(ok && text.contains(ran), "{line}: {text}");
    }
    for name in ["my desk", "claude/my desk", "claude/my dsek", "my dsek"] {
        let output = f.aas(&["exec", "claude", name]);
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && output.stdout.is_empty(),
            "{output:?}"
        );
        assert!(text.contains("`aas exec 'my desk'`"), "{name}: {text}");
    }
    let output = f.aas(&["exec", "claude", "fix the work"]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("with [fix the work]"), "{output:?}");
}
