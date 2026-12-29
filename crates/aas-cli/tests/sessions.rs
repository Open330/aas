//! Open sessions are listed, and shared out over the accounts if asked. Every CLI, login and reading
//! of usage is made up.
#![cfg(all(unix, debug_assertions))]

#[path = "../../../tests/test_program.rs"]
mod test_program;

use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Open until the test says so, or for as long as a test may take on a busy computer.
const CLAUDE: &str = r#"
[ "$1" = quick ] && exit 0
n=0; while [ ! -e "$HOME/close" ] && [ $n -lt 1200 ]; do sleep 0.1; n=$((n+1)); done
"#;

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

impl Fixture {
    /// `work` has most left, then `home`; `low` is nearly out.
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("aas-sessions-{}", uuid::Uuid::new_v4()));
        for part in ["bin", "home/app", "home/api"] {
            std::fs::create_dir_all(dir.join(part)).unwrap();
        }
        let f = Self {
            dir: dir.canonicalize().unwrap(),
        };
        f.program("security", SECURITY);
        f.program("claude", CLAUDE);
        let account = |name: &str| {
            let login = json!({"claudeAiOauth":{"accessToken":name,"refreshToken":format!("r-{name}"),
                "expiresAt":4_000_000_000_000i64}});
            json!({"provider":"claude","name":name,"addedAt":"2026-01-01",
                "profileType":"isolated","credential":login.to_string()})
        };
        let bundle =
            json!({"version":1,"accounts":[account("work"),account("home"),account("low")]});
        let file = f.dir.join("bundle.json");
        std::fs::write(&file, bundle.to_string()).unwrap();
        f.ok("app", &["import", file.to_str().unwrap()]);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let now = now.as_millis() as i64;
        let used = |used: f64| {
            json!({"fetchedAtMs":now,"usage":{"plan":"pro","headline":"","notes":[],"meters":[
                {"label":"7d","used_pct":used,"reset_ms":now + 6 * 86_400_000}]}})
        };
        let cache = json!({"version":1,"entries":{"claude/work":used(20.0),
            "claude/home":used(50.0),"claude/low":used(97.0)}});
        std::fs::write(f.dir.join("aas/usage-cache.json"), cache.to_string()).unwrap();
        let ranked = f.ok("app", &["candidates", "claude", "--json"]);
        assert_eq!(ranked.matches("\"quota_available\"").count(), 3, "{ranked}");
        f
    }

    fn program(&self, name: &str, body: &str) {
        let path = self.dir.join("bin").join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        crate::test_program::settle(&path);
    }

    /// All run in the default home while its login is theirs, as after `aas load`.
    fn as_system_profiles(&self) {
        let accounts = self.dir.join("aas/accounts.json");
        let stored = std::fs::read_to_string(&accounts).unwrap();
        std::fs::write(&accounts, stored.replace("\"isolated\"", "\"system\"")).unwrap();
    }

    fn command(&self, folder: &str, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aas"));
        let path = format!("{}:/usr/bin:/bin", self.dir.join("bin").display());
        command
            .args(args)
            .current_dir(self.dir.join("home").join(folder))
            .env_clear()
            .env("PATH", path)
            .env("HOME", self.dir.join("home"))
            .env("SHELL", "/bin/zsh")
            .env("TMPDIR", "/nowhere")
            .env("NO_COLOR", "1")
            .env("AAS_CONFIG_DIR", self.dir.join("aas"))
            .env("AAS_NO_KEYCHAIN", "1")
            .env("AAS_TEST_USAGE_BASE", "http://127.0.0.1:9")
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .stdin(Stdio::null());
        command
    }

    fn ok(&self, folder: &str, args: &[&str]) -> String {
        let output = self.command(folder, args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        said(output)
    }

    fn start(&self, folder: &str, args: &[&str]) -> Child {
        let mut command = self.command(folder, args);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        command.spawn().unwrap()
    }

    /// The account of each open session, once `count` are open.
    fn wait_for(&self, count: usize) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(100);
        loop {
            let list = self.ok("app", &["sessions", "--json"]);
            let list: serde_json::Value = serde_json::from_str(&list).unwrap();
            let list = list["sessions"].as_array().unwrap();
            if list.len() == count {
                let account = |s: &serde_json::Value| s["account"].as_str().unwrap().to_string();
                return list.iter().map(account).collect();
            }
            assert!(Instant::now() < deadline, "{list:?}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Let every agent close, and give what each start said.
    fn close(&self, started: Vec<Child>) -> Vec<String> {
        std::fs::write(self.dir.join("home/close"), "").unwrap();
        let all = started.into_iter();
        all.map(|child| said(child.wait_with_output().unwrap()))
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::write(self.dir.join("home/close"), "");
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn said(output: Output) -> String {
    let said = [output.stdout, output.stderr].concat();
    String::from_utf8_lossy(&said).into_owned()
}

#[test]
fn unless_asked_every_start_takes_the_same_account_and_the_sessions_are_listed() {
    let f = Fixture::new();
    let first = f.start("app", &["exec", "claude"]);
    f.wait_for(1);
    let second = f.start("api", &["exec", "claude"]);
    assert_eq!(f.wait_for(2), ["work", "work"]);

    let usage = f.ok("app", &["usage"]);
    assert!(usage.contains("claude/work  2: ~/app, ~/api"), "{usage}");
    let usage = f.ok("app", &["usage", "home"]);
    assert!(!usage.contains("Open sessions"), "{usage}");
    let list = f.ok("app", &["sessions", "claude"]);
    assert!(list.contains("claude/work  ~/api  open "), "{list}");
    let ranked = f.ok("app", &["candidates", "claude", "--json"]);
    let ranked: serde_json::Value = serde_json::from_str(&ranked).unwrap();
    assert_eq!(ranked["accounts"][0]["name"], "work");
    assert_eq!(ranked["accounts"][0]["openSessions"], 2);

    let said = f.close(vec![first, second]);
    assert!(!said[0].contains("open on it"), "{}", said[0]);
    assert!(said[1].contains(", 1 open on it"), "{}", said[1]);
    // 80% for two is less than 50% for one.
    assert!(said[1].contains("aas spread on"), "{}", said[1]);
    assert!(f.wait_for(0).is_empty());
    assert!(!f.ok("app", &["usage"]).contains("Open sessions"));
}

#[test]
fn started_at_the_same_moment_they_are_shared_out_by_quota() {
    let f = Fixture::new();
    assert!(f.ok("app", &["spread"]).starts_with("Off"));
    assert!(f.ok("app", &["spread", "on"]).contains("On: "));
    let start = |_| f.start("app", &["exec", "claude"]);
    let started: Vec<Child> = (0..5).map(start).collect();
    // By 80 and 50 for the ones open and one more; never the one that is nearly out.
    assert_eq!(f.wait_for(5), ["home", "home", "work", "work", "work"]);
    // One that is named runs, however many are open on it.
    let named = f.start("app", &["exec", "work"]);
    assert_eq!(f.wait_for(6).iter().filter(|a| *a == "work").count(), 4);
    let next = f.ok("app", &["usage"]);
    assert!(next.contains("aas exec claude → claude/home"), "{next}");
    let said = f.close(started.into_iter().chain([named]).collect());
    let why = "aas: work has more quota for the time left, but ";
    assert!(said.iter().any(|said| said.contains(why)), "{said:?}");
    assert!(said.iter().all(|said| !said.contains("aas spread on")));
}

/// Says whose a login is, but takes its time.
fn slow_server(answers_after: Duration) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let (mut request, mut part) = (Vec::new(), [0; 2048]);
                while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                    match stream.read(&mut part) {
                        Ok(count @ 1..) => request.extend(&part[..count]),
                        _ => return,
                    }
                }
                std::thread::sleep(answers_after);
                let request = String::from_utf8_lossy(&request).to_lowercase();
                let who = ["work", "home", "low"];
                let who = who
                    .iter()
                    .find(|who| request.contains(&format!("bearer {who}")));
                let who = who.unwrap();
                let body = json!({"account":{"email":format!("{who}@a.example"),"uuid":who},
                    "organization":{"uuid":format!("org-{who}"),"name":who}})
                .to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    base
}

#[test]
fn a_slow_network_does_not_keep_them_from_being_shared_out() {
    shared_out_when_the_network_answers_after(Duration::from_millis(700));
}

/// Longer than aas waits before it picks: it then asks again, and others start meanwhile.
#[test]
fn nor_does_one_that_answers_too_late() {
    shared_out_when_the_network_answers_after(Duration::from_millis(4300));
}

#[test]
fn an_account_that_does_not_start_is_not_said_to_be_passed_for_its_sessions() {
    let f = Fixture::new();
    f.as_system_profiles();
    f.ok("app", &["switch", "low"]);
    f.ok("app", &["switch", "work"]);
    let started = f.start("app", &["exec", "work"]);
    f.wait_for(1);
    f.ok("app", &["switch", "low"]);
    f.ok("app", &["spread", "on"]);
    // `work` and `home` answer too late, so `low` is what the list names.
    let mut usage = f.command("app", &["usage"]);
    usage
        .env("AAS_TEST_USAGE_BASE", slow_server(Duration::from_secs(4)))
        .env("NO_PROXY", "127.0.0.1");
    let usage = said(usage.output().unwrap());
    assert!(usage.contains("aas exec claude → claude/low"), "{usage}");
    assert!(!usage.contains("more quota for the time left"), "{usage}");
    f.close(vec![started]);
}

fn shared_out_when_the_network_answers_after(delay: Duration) {
    let f = Fixture::new();
    f.as_system_profiles();
    f.ok("app", &["switch", "low"]);
    f.ok("app", &["spread", "on"]);
    let server = slow_server(delay);
    let start = |_| {
        let mut command = f.command("app", &["exec", "claude"]);
        command
            .env("AAS_TEST_USAGE_BASE", &server)
            .env("NO_PROXY", "127.0.0.1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.spawn().unwrap()
    };
    let started: Vec<Child> = (0..8).map(start).collect();
    let open = f.wait_for(8);
    let said = f.close(started);
    let on = |name: &str| open.iter().filter(|account| *account == name).count();
    assert_eq!((on("home"), on("work")), (3, 5), "{said:?}");
}

#[test]
fn an_account_keeps_its_open_sessions_when_it_is_renamed() {
    let f = Fixture::new();
    let started = vec![f.start("app", &["exec", "home"])];
    f.wait_for(1);
    f.ok("app", &["rename", "home", "own"]);
    assert_eq!(f.wait_for(1), ["own"]);
    f.close(started);
    assert!(f.wait_for(0).is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn a_folder_with_an_odd_name_is_counted_too() {
    use std::os::unix::ffi::OsStrExt;
    let f = Fixture::new();
    let odd = f
        .dir
        .join("home")
        .join(std::ffi::OsStr::from_bytes(b"a\xff"));
    std::fs::create_dir(&odd).unwrap();
    let mut command = f.command("app", &["exec", "work"]);
    let started = vec![command.current_dir(odd).spawn().unwrap()];
    assert_eq!(f.wait_for(1), ["work"]);
    f.close(started);
}

#[test]
fn it_can_be_asked_for_one_start_and_declined_for_good() {
    let f = Fixture::new();
    let mut started = vec![f.start("app", &["exec", "claude"])];
    f.wait_for(1);
    started.push(f.start("app", &["exec", "claude", "--pick", "spread"]));
    assert_eq!(f.wait_for(2), ["home", "work"]);
    // With it on, the lists say why the order is another one: three on `work`, one on `home`.
    f.ok("app", &["spread", "on"]);
    started.push(f.start("app", &["exec", "work"]));
    f.wait_for(3);
    started.push(f.start("app", &["exec", "work"]));
    f.wait_for(4);
    let said = f.ok("app", &["candidates", "claude"]);
    assert!(said.contains("shared with 3 open"), "{said}");
    let said = f.ok("app", &["usage", "claude"]);
    let why = "work has more quota for the time left, but 3 sessions are open on it";
    assert!(said.contains(why), "{said}");
    f.ok("app", &["spread", "off"]);
    let said = f.ok("app", &["candidates", "claude"]);
    assert!(!said.contains("shared with"), "{said}");
    let said = f.ok("app", &["exec", "claude", "--", "quick"]);
    assert!(
        said.contains("claude/work") && said.contains("3 open on it"),
        "{said}"
    );
    assert!(!said.contains("spread"), "{said}");
    f.close(started);
}

#[test]
fn a_session_whose_aas_was_killed_is_not_listed() {
    let f = Fixture::new();
    let mut child = f.start("app", &["exec", "claude"]);
    f.wait_for(1);
    child.kill().unwrap();
    child.wait().unwrap();
    f.wait_for(0);
    let left = std::fs::read_dir(f.dir.join("aas/sessions")).unwrap();
    assert_eq!(left.count(), 0);
}

#[test]
fn a_switch_names_what_stays_open_on_the_account_before() {
    let f = Fixture::new();
    f.as_system_profiles();
    f.ok("app", &["switch", "work"]);
    let started = vec![f.start("api", &["exec", "work"])];
    f.wait_for(1);
    let said = f.ok("app", &["switch", "home"]);
    assert!(said.contains("1 session is open on work: ~/api"), "{said}");
    let usage = f.ok("app", &["usage"]);
    assert!(
        usage.contains("(1 may have followed `aas switch`"),
        "{usage}"
    );
    f.close(started);
}
