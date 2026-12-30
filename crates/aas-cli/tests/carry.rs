//! A conversation that a usage limit ended goes on with the next account. Every CLI, login and
//! answer about usage is made up.
#![cfg(all(unix, debug_assertions))]

#[path = "../../../tests/test_program.rs"]
mod test_program;

use serde_json::json;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Writes its conversation where Claude Code does. The login `work` is out of quota, `tight` as
/// well; others answer. `--resume` finds only what this home has.
const CLAUDE: &str = r#"
home="${CLAUDE_CONFIG_DIR:-$HOME/.claude}"
login=$(sed -n 's/.*"accessToken":"\([^"]*\)".*/\1/p' "$home/.credentials.json")
echo "ran $login with: $*"
folder="$home/projects/$(pwd | sed 's/[^a-zA-Z0-9]/-/g')"
mkdir -p "$folder"
echo "$BEFORE" > "$folder/before.jsonl"
id=11111111-1111-4111-8111-111111111111
case "$*" in *--resume*) [ -f "$folder/$id.jsonl" ] && echo "found it" || echo "no such conversation";; esac
now=$(date -u +%Y-%m-%dT%H:%M:%S.999Z)
if [ -z "$SILENT" ]; then
  mkdir -p "$home/sessions"
  echo '{"sessionId":"'$id'","startedAt":'$(date +%s)000'}' > "$home/sessions/$$.json"
  # Long enough to be seen on a busy computer.
  sleep 3
fi
[ -z "$BESIDE" ] || echo "$BESIDE" | sed "s/NOW/$now/" > "$folder/beside.jsonl"
case "$login" in
work|tight) echo '{"type":"assistant","isApiErrorMessage":true,"error":"rate_limit","apiErrorStatus":429,"quotaLimits":{"status":"rejected"},"timestamp":"'$now'","message":{"content":[{"type":"text","text":"You have hit your session limit"}]}}' >> "$folder/$id.jsonl"; exit ${ENDS:-3};;
*) echo '{"type":"assistant","timestamp":"'$now'","message":{"content":[{"type":"text","text":"done"}]}}' >> "$folder/$id.jsonl";;
esac
"#;

/// One file for each Keychain item.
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

/// Another conversation of the folder, closed just before.
const BEFORE: &str = r#"{"type":"assistant","timestamp":"2026-01-01T00:00:00.000Z"}"#;

const CODEX: &str = r#"
login=$(sed -n 's/.*"refresh_token":"\([^"]*\)".*/\1/p' "$CODEX_HOME/auth.json")
echo "ran $login with: $*"
day="$CODEX_HOME/sessions/2026/12/29"
mkdir -p "$day"
now=$(date -u +%Y-%m-%dT%H:%M:%S.999Z)
[ "$login" = work.codex ] || exit 0
{ echo '{"type":"session_meta","payload":{"id":"abc","cwd":"'$(pwd)'","source":"cli","timestamp":"'${BEGAN:-$now}'","creator_account_id":"'${CREATOR:-a-work.codex}'"}}'
  echo '{"type":"event_msg","timestamp":"'$now'","payload":{"type":"task_complete","error":{"message":"Used up","codex_error_info":"usage_limit_exceeded"}}}'
} > "$day/new"
# Moved there, as it is not to be seen open while it is written.
mv "$day/new" "$day/rollout-1.jsonl"
# The file stays open as long as the conversation does.
[ -n "$IDLE" ] || { exec 3>> "$day/rollout-1.jsonl"; sleep 4; }
{ echo '{"type":"session_meta","payload":{"id":"sub","cwd":"'$(pwd)'","source":{"subagent":"review"},"timestamp":"'$now'","creator_account_id":"a-work.codex"}}'
  echo '{"type":"event_msg","timestamp":"'$now'","payload":{"type":"task_complete","error":{"message":"Used up","codex_error_info":"usage_limit_exceeded"}}}'
} > "$day/new"
mv "$day/new" "$day/rollout-2.jsonl"
"#;

struct Fixture {
    dir: PathBuf,
    server: String,
}

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("aas-carry-{}", uuid::Uuid::new_v4()));
        for part in ["bin", "home/project", "home/client"] {
            std::fs::create_dir_all(dir.join(part)).unwrap();
        }
        let f = Self {
            dir: dir.canonicalize().unwrap(),
            server: usage_server(dir.join("spent")),
        };
        f.program("security", SECURITY);
        f.program("claude", CLAUDE);
        f.program("codex", CODEX);
        let jwt = "e30.eyJleHAiOjQwMDAwMDAwMDB9.sig";
        let account = |provider: &str, name: &str| {
            let credential = if provider == "claude" {
                json!({"claudeAiOauth":{"accessToken":name,"refreshToken":format!("r-{name}"),
                    "expiresAt":4_000_000_000_000i64}})
            } else {
                json!({"tokens":{"access_token":jwt,"id_token":jwt,"refresh_token":name,
                    "account_id":format!("a-{name}")}})
            };
            json!({"provider":provider,"name":name,"addedAt":"2026-01-01",
                "profileType":"isolated","credential":credential.to_string()})
        };
        let bundle = json!({"version":1,"accounts":[
            account("claude", "work"),
            account("claude", "tight"),
            account("claude", "home"),
            account("codex", "work.codex"),
            account("codex", "home.codex"),
        ]});
        std::fs::write(f.dir.join("bundle.json"), bundle.to_string()).unwrap();
        f.run(
            "project",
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

    fn command(&self, folder: &str, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aas"));
        command
            .args(args)
            .current_dir(self.dir.join("home").join(folder))
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.dir.join("bin").display()),
            )
            .env("HOME", self.dir.join("home"))
            .env("SHELL", "/bin/zsh")
            .env("BEFORE", BEFORE)
            // The wrappers do not count for a program in the temporary directory.
            .env("TMPDIR", "/nowhere")
            .env("NO_COLOR", "1")
            .env("AAS_CONFIG_DIR", self.dir.join("aas"))
            .env("AAS_NO_KEYCHAIN", "1")
            .env("AAS_TEST_USAGE_BASE", &self.server)
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("NO_PROXY", "127.0.0.1")
            .stdin(Stdio::null());
        command
    }

    fn run(&self, folder: &str, args: &[&str]) -> (Option<i32>, String) {
        let output = self.command(folder, args).output().unwrap();
        let said = [output.stdout, output.stderr].concat();
        (
            output.status.code(),
            String::from_utf8_lossy(&said).into_owned(),
        )
    }

    /// In a terminal, with one answer for each question.
    fn answered(&self, mut command: Command, answers: &[&str]) -> (Option<i32>, String) {
        let (mut ours, mut theirs) = (0, 0);
        let none = std::ptr::null_mut();
        // SAFETY: both numbers are written by the call and owned by this function from here on.
        let (ours, theirs) = unsafe {
            assert_eq!(
                libc::openpty(&mut ours, &mut theirs, none, none.cast(), none.cast()),
                0
            );
            (OwnedFd::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs))
        };
        command
            .stdin(theirs.try_clone().unwrap())
            .stdout(theirs.try_clone().unwrap())
            .stderr(theirs);
        let mut child = command.spawn().unwrap();
        // Holds the other end open, which would hide that the program closed.
        drop(command);
        let mut terminal = std::fs::File::from(ours);
        let (mut said, mut asked, mut part) = (String::new(), 0, [0; 4096]);
        // Linux reports an error when the last program has closed the terminal.
        while let Ok(count @ 1..) = terminal.read(&mut part) {
            said.push_str(&String::from_utf8_lossy(&part[..count]));
            if ["/N] ", "/n] ", "/2] ", "/3] "]
                .iter()
                .map(|end| said.matches(end).count())
                .sum::<usize>()
                > asked
            {
                let answer = answers.get(asked).expect(&said);
                terminal.write_all(answer.as_bytes()).unwrap();
                asked += 1;
            }
        }
        let code = child.wait().unwrap().code();
        assert_eq!(asked, answers.len(), "{said}");
        (code, said)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// By these readings `work` has the most left, then `tight`: both are behind what really happens.
fn usage_server(spent: PathBuf) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut request = Vec::new();
            let mut part = [0; 2048];
            while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                match stream.read(&mut part) {
                    Ok(count @ 1..) => request.extend(&part[..count]),
                    _ => break,
                }
            }
            let request = String::from_utf8_lossy(&request).to_lowercase();
            let used = match () {
                () if request.contains("bearer work") && spent.exists() => 100,
                () if request.contains("bearer work") => 2,
                () if request.contains("bearer tight") => 5,
                () => 30,
            };
            let body = if request.contains("bearer e30.") {
                json!({"plan_type":"pro","rate_limit":{"allowed":true,"limit_reached":false,
                    "primary_window":{"used_percent":used,"limit_window_seconds":18000,
                    "reset_after_seconds":9000,"reset_at":4_000_000_000i64}}})
            } else {
                json!({"five_hour":{"utilization":used,"resets_at":"2096-01-01T00:00:00Z"},
                    "seven_day":{"utilization":used,"resets_at":"2096-01-01T00:00:00Z"}})
            }
            .to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    base
}

const ID: &str = "11111111-1111-4111-8111-111111111111";

#[test]
fn without_a_terminal_the_command_is_printed_and_works() {
    let f = Fixture::new();
    let (code, said) = f.run("project", &["exec", "work", "--model", "opus", "fix it"]);
    assert_eq!(code, Some(3), "{said}");
    assert!(
        said.contains("claude/work: You have hit your session limit"),
        "{said}"
    );
    let command = format!("aas exec tight -- --resume {ID} --model opus");
    assert!(said.contains("there, in ~/project:  aas exec"), "{said}");
    assert!(said.contains(&command), "{said}");
    assert_eq!(said.matches("ran ").count(), 1, "{said}");
    let words: Vec<&str> = command.split(' ').skip(1).collect();
    let (_, said) = f.run("project", &words);
    assert!(said.contains("found it"), "{said}");
    // A script is told how to go on by itself.
    let (code, said) = f.run("project", &["exec", "work", "--", "-p", "fix it"]);
    assert!(said.contains("aas exec work --fallback"), "{said}");
    // On a terminal a person has seen how it ended.
    let mut run = f.command("project", &["exec", "work"]);
    run.env("ENDS", "0");
    assert_eq!(f.answered(run, &["\n"]).0, Some(0));
    // The code of the agent is passed on, but not a 0, as the script has no answer.
    assert!(code == Some(3) && !said.contains("ends with 1"), "{said}");
    for (args, code) in [(&["-p", "help"][..], 1), (&["-pc"], 1), (&[], 1)] {
        let mut run = f.command("project", &["exec", "work", "--"]);
        let run = run.args(args).env("ENDS", "0").output().unwrap();
        let said = String::from_utf8_lossy(&run.stderr);
        assert_eq!(run.status.code(), Some(code), "{said}");
        assert_eq!(said.contains("ends with 1"), code == 1, "{said}");
    }
    let (_, said) = f.run(
        "project",
        &["exec", "work", "--bypass", "--", "-p", "fix it"],
    );
    assert!(said.contains(" --bypass -- <arguments>"), "{said}");
    f.run("client", &["here", "home", "--exec-only"]);
    let (_, said) = f.run(
        "client",
        &["exec", "work", "--anyway", "--", "-p", "fix it"],
    );
    assert!(
        said.contains("For an answer only") && !said.contains("--fallback"),
        "{said}"
    );
    f.run("client", &["here", "--clear"]);
    // One that did not end at a limit says nothing.
    let (code, said) = f.run("project", &["exec", "home"]);
    assert_eq!(code, Some(0), "{said}");
    assert!(!said.contains("To go on"), "{said}");

    let (_, said) = f.run("project", &["exec", "work.codex", "--yolo"]);
    assert!(
        said.contains("aas exec home.codex -- resume abc --yolo"),
        "{said}"
    );
}

#[test]
fn a_command_after_the_account_starts_nothing() {
    let f = Fixture::new();
    for (words, right) in [
        (&["home", "switch"][..], "`aas switch home`"),
        (&["home", "switch", "claude"], "`aas switch home`"),
        (&["home", "usage"], "`aas usage home`"),
        (&["home", "exec"], "`aas exec home`"),
        (&["claude", "list"], "`aas list claude`"),
        (&["claude", "exec", "home"], "`aas exec home`"),
        (&["claude", "switch", "home"], "`aas switch claude home`"),
        (&["home", "rename", "house"], "`aas rename home house`"),
        (&["home", "owner", "acme"], "`aas owner home acme`"),
        (&["home", "setup"], "`aas setup --help`"),
        (&["home", "login"], "`aas login --help`"),
        (&["home", "exec", "fix", "it"], "`aas exec --help`"),
        (&["home", "-b", "usage"], "`aas usage home`"),
        (&["home", "claude", "usage"], "`aas usage home`"),
        (&["home", "swich"], "Did you mean `aas switch home`?"),
        (&["home", "usgae"], "Did you mean `aas usage home`?"),
        (&["home", "work"], "`aas exec home` or `aas exec work`"),
    ] {
        let (code, said) = f.run("project", words);
        assert_eq!(code, Some(1), "{words:?} {said}");
        assert!(said.contains(right) && !said.contains("ran "), "{said}");
    }
    // What the agent has a command for, a prompt, and what follows `--` go on as before.
    for (words, passed) in [
        (&["home", "update"][..], "with: update"),
        (&["home.codex", "exec", "hi"], "with: exec hi"),
        (&["home", "fix the list"], "with: fix the list"),
        (&["home", "lint"], "with: lint"),
        (&["home", "hello"], "with: hello"),
        (&["home", "swich", "it", "off"], "with: swich it off"),
        (&["home", "--", "list"], "with: list"),
        (&["exec", "home", "--", "switch"], "with: switch"),
    ] {
        let (_, said) = f.run("project", words);
        assert!(said.contains(passed), "{words:?} {said}");
    }
    let (code, said) = f.run("project", &["hoem"]);
    assert_eq!(code, Some(2), "{said}");
    assert!(said.contains("Did you mean `aas exec home`"), "{said}");
    let (_, said) = f.run("project", &["swich", "home"]);
    assert!(said.contains("'switch'"), "{said}");
}

#[test]
fn a_mistyped_provider_keeps_the_name_that_was_given() {
    let f = Fixture::new();
    let (code, said) = f.run("project", &["login", "clade", "office"]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("`aas login claude office`"), "{said}");
    let (_, said) = f.run("project", &["login", "nosuch", "office"]);
    assert!(!said.contains("Did you mean"), "{said}");
}

#[test]
fn a_yes_goes_on_and_an_account_that_ran_out_is_not_offered_again() {
    let f = Fixture::new();
    let start = f.command("project", &["exec", "work", "-b"]);
    let (code, said) = f.answered(start, &["y\n", "y\n"]);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains("on tight instead of work?"), "{said}");
    assert!(said.contains("on home instead of tight?"), "{said}");
    let with = format!("with: --dangerously-skip-permissions --resume {ID}");
    for login in ["tight", "home"] {
        assert!(said.contains(&format!("ran {login} {with}")), "{said}");
    }
    assert_eq!(said.matches("found it").count(), 2, "{said}");
    // Enter alone does not send the conversation to another account.
    let start = f.command("project", &["exec", "work"]);
    let (code, said) = f.answered(start, &["\n"]);
    assert_eq!(code, Some(3), "{said}");
    assert_eq!(said.matches("ran ").count(), 1, "{said}");
    assert!(
        said.contains("Later, in ~/project:  aas exec tight -- --resume"),
        "{said}"
    );
}

#[test]
fn the_question_says_whose_login_is_next() {
    let f = Fixture::new();
    f.run("project", &["email", "work", "me@company.example"]);
    f.run("project", &["email", "tight", "you@company.example"]);
    f.run("project", &["email", "home", "me@home.example"]);
    f.run("project", &["owner", "--together"]);
    let start = || f.command("project", &["exec", "work"]);
    let (_, said) = f.answered(start(), &["\n"]);
    let both = "tight is signed in as you@company.example, work as me@company.example.";
    assert!(said.contains(both), "{said}");
    assert!(!said.contains("aas owner"), "{said}");
    f.run("project", &["hide", "tight"]);
    let hint = "aas owner work <whose>";
    let (_, said) = f.answered(start(), &["\n"]);
    let both = "home is signed in as me@home.example, work as me@company.example.";
    // The person said that domains do not matter: it is not put to them again.
    assert!(said.contains(both) && !said.contains(hint), "{said}");
    let (_, said) = f.run("project", &["exec", "work", "--", "-p", "hello"]);
    assert!(
        said.contains(both) && said.contains("add:  -p <prompt>"),
        "{said}"
    );
    // Where it was said whose they are, or which ones a folder has, there is nothing left to hint at.
    f.run("project", &["owner", "work", "company"]);
    let (_, said) = f.answered(start(), &["\n"]);
    assert!(
        !said.contains(hint) && !said.contains("signed in as"),
        "{said}"
    );
    f.run("project", &["owner", "work", "--clear"]);
    f.run("client", &["here", "work", "home", "--exec-only"]);
    let (_, said) = f.answered(f.command("client", &["exec", "work"]), &["n\n"]);
    assert!(
        !said.contains(hint) && !said.contains("signed in as"),
        "{said}"
    );
}

#[test]
fn setup_asks_once_and_changes_nothing_without_a_yes() {
    let f = Fixture::new();
    f.run("project", &["email", "work", "me@company.example"]);
    f.run("project", &["email", "tight", "you@Company.example"]);
    f.run("project", &["email", "home", "me@home.example"]);
    f.run("project", &["switch", "work"]);
    let startup = f.dir.join("home/.zshrc");
    let apart = "keeps accounts of different email domains apart";
    // Nobody to ask: the commands are named, also after a login of an account of another domain.
    let (code, said) = f.run("project", &["setup"]);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains("aas shim install --setup"), "{said}");
    assert!(said.contains("company.example  claude/"), "{said}");
    std::fs::remove_file(f.dir.join("aas/asked.json")).unwrap();
    let load = &["load", "claude", "work"];
    let (code, said) = f.run("project", load);
    assert_eq!(code, Some(0), "{said}");
    assert!(!said.contains(apart), "{said}");
    assert!(!said.contains("aas does not mix them"), "{said}");
    // Enter alone changes nothing, and the next login does not ask or tell again.
    let (code, said) = f.answered(f.command("project", load), &["\n", "\n"]);
    assert_eq!(code, Some(0), "{said}");
    let question = "Which of them may aas pick?";
    assert!(
        said.contains("Loaded claude/work") && said.contains(question),
        "{said}"
    );
    assert!(!startup.exists());
    let (_, said) = f.answered(f.command("project", load), &[]);
    assert!(!said.contains(apart) && !said.contains(question), "{said}");
    // One of a further domain is a new reason, also from a file; once it is decided nothing asks.
    let account = |name: &str, email: &str| {
        json!({"provider":"claude","name":name,"addedAt":"2026-01-01","profileType":"isolated",
            "email":email,"credential":json!({"claudeAiOauth":{"accessToken":name,
            "refreshToken":format!("r-{name}"),"expiresAt":4_000_000_000_000i64}}).to_string()})
    };
    let import = |name: &str, email: &str, answers: &[&str]| {
        let path = f.dir.join(format!("{name}.json"));
        let bundle = json!({"version":1,"accounts":[account(name, email)]});
        std::fs::write(&path, bundle.to_string()).unwrap();
        let import = f.command("project", &["import", path.to_str().unwrap()]);
        f.answered(import, answers).1
    };
    let said = import("more", "you@company.example", &[]);
    assert!(
        said.contains("Imported 1") && !said.contains(question),
        "{said}"
    );
    // Without a terminal it is only said, with what they share all the same.
    let path = f.dir.join("client.json");
    let mut other = account("solo", "me@client.example");
    other["provider"] = json!("grok");
    let bundle = json!({"version":1,"accounts":[account("client", "me@client.example"),
        account("client2", "you@client.example"), other]});
    std::fs::write(&path, bundle.to_string()).unwrap();
    let (code, said) = f.run("project", &["import", path.to_str().unwrap()]);
    for part in [
        "of client.example, which no other account is: claude/client, claude/client2, grok/solo.",
        "aas sharing client --isolated",
        "aas sharing client2 --isolated",
    ] {
        assert!(code == Some(0) && said.contains(part), "{said}");
    }
    // There is no other Grok account to share with.
    assert!(!said.contains("aas sharing solo"), "{said}");
    // Left open again, the same accounts are no new reason, nor is one that is the only of its domain.
    let said = import("client", "me@client.example", &["\n"]);
    assert!(said.contains(question), "{said}");
    for (name, email) in [("client", "me@client.example"), ("home", "me@home.example")] {
        let said = import(name, email, &[]);
        assert!(!said.contains(question), "{said}");
    }
    // Some of a file that was not stored as a whole are a reason too.
    let path = f.dir.join("part.json");
    let bundle = json!({"version":1,"accounts":[account("fourth", "me@fourth.example"),
        account("home", "other@home.example")]});
    std::fs::write(&path, bundle.to_string()).unwrap();
    let part = f.command("project", &["import", path.to_str().unwrap()]);
    let (code, said) = f.answered(part, &["1\n"]);
    assert!(code == Some(1) && said.contains(question), "{said}");
    let together = f.dir.join("aas/together.json");
    assert_eq!(std::fs::read_to_string(&together).unwrap().trim(), "true");
    let said = import("third", "me@third.example", &[]);
    assert!(!said.contains(question), "{said}");
    std::fs::remove_file(&together).unwrap();
    // Asked for, it asks again.
    let (code, said) = f.answered(f.command("project", &["setup"]), &["y\n", "\n"]);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains(question), "{said}");
    assert!(!f.dir.join("aas/together.json").exists(), "{said}");
    assert!(std::fs::read_to_string(&startup).unwrap().contains("PATH"));
    // A yes or no from habit is no answer.
    let (_, said) = f.answered(f.command("project", &["setup"]), &["y\n", "n\n", "\n"]);
    assert_eq!(said.matches("type a number").count(), 2, "{said}");
    assert!(!f.dir.join("aas/together.json").exists(), "{said}");
    let (_, said) = f.answered(f.command("project", &["setup"]), &["2\n"]);
    assert!(said.contains("Kept apart"), "{said}");
    assert!(f.dir.join("aas/together.json").exists(), "{said}");
    assert!(!said.contains("has no default account yet"), "{said}");
    assert!(
        said.contains("start plain `claude` and `codex` through aas"),
        "{said}"
    );
    // The line stays when a wrapper goes, and does nothing without it.
    f.run("project", &["shim", "uninstall", "claude"]);
    let (_, said) = f.run("project", &["setup"]);
    assert!(said.contains("Plain `claude` starts without aas"), "{said}");
    f.run("project", &["owner", "--together"]);
    let (_, said) = f.run("project", &["setup"]);
    assert!(said.contains("aas owner --by-email"), "{said}");
    // An account that is stored later is not one of them until somebody says so.
    f.run("project", &["owner", "home", "me"]);
    let (_, said) = f.answered(f.command("project", load), &[]);
    assert!(said.contains("claude/work is without an owner"), "{said}");
}

/// What an update changes for somebody who never said whose an account is, and how to take it back.
#[test]
fn accounts_of_different_email_domains_are_apart_unless_told_otherwise() {
    let f = Fixture::new();
    let runs = |args: &[&str], who: &str| {
        let (_, said) = f.run("project", args);
        assert!(
            said.contains(&format!("ran {who} ")),
            "{args:?} {who}: {said}"
        );
        said
    };
    let emails = |of: [&str; 3]| {
        for (name, email) in ["work", "tight", "home"].into_iter().zip(of) {
            let args = match email {
                "" => ["email", name, "--clear"],
                email => ["email", name, email],
            };
            f.run("project", &args);
        }
    };
    let pick = &["exec", "claude"][..];
    f.run("project", &["switch", "home"]);
    // Nothing changes without emails, with those of one company, and with public mail services.
    for of in [
        ["", "", ""],
        ["a@company.example", "b@company.example", ""],
        [
            "a@company.example",
            "b@company.example",
            "c@company.example",
        ],
        ["a@gmail.com", "b@naver.com", "c@outlook.com"],
    ] {
        emails(of);
        assert!(!runs(pick, "work").contains(", of "), "{of:?}");
    }
    // The company's account has more left, and is not picked for the private one any more.
    for private in ["c@home.example", "c@gmail.com"] {
        emails(["a@company.example", "b@company.example", private]);
        runs(pick, "home");
        let (_, said) = f.run("project", &["candidates", "claude"]);
        assert_eq!(said.matches("other_owner").count(), 2, "{said}");
        // By its name, and among all if asked, it runs as before.
        runs(&["exec", "work"], "work");
        runs(&["exec", "claude", "--anyway"], "work");
        // Taken back for good, and set again.
        f.run("project", &["owner", "--together"]);
        runs(pick, "work");
        let (_, said) = f.run("project", &["owner"]);
        assert!(said.contains("aas owner --by-email"), "{said}");
        f.run("project", &["owner", "--by-email"]);
        runs(pick, "home");
    }
    // A key or a token whose email is not known does not stand in for the company's.
    emails(["", "b@company.example", "c@home.example"]);
    runs(pick, "home");
    // One owner for both does the same as an email of the same company.
    emails(["a@company.example", "b@company.example", "c@home.example"]);
    f.run("project", &["owner", "home", "company.example"]);
    runs(pick, "work");
    let (_, said) = f.run("project", &["owner", "home", "--clear"]);
    assert!(said.contains("of home.example again"), "{said}");
    // It is told once, to a person who has not said what is right.
    let (_, said) = f.answered(f.command("project", &["list"]), &[]);
    assert!(!said.contains("Say once whether"), "{said}");
    std::fs::remove_file(f.dir.join("aas/together.json")).unwrap();
    let told = "aas keeps accounts of different email domains apart";
    assert!(!f.run("project", &["list"]).1.contains(told));
    let list = || f.answered(f.command("project", &["list"]), &[]).1;
    let first = list();
    for part in [told, "aas setup"] {
        assert!(first.contains(part), "{first}");
    }
    // Which ones, where it points to.
    let groups = f.run("project", &["owner"]).1;
    assert!(groups.contains("company.example  claude/"), "{groups}");
    assert!(!list().contains(told));
    // It was no question: the next account that is stored asks.
    let (_, said) = f.answered(
        f.command("project", &["load", "claude", "extra"]),
        &["\n", "2\n"],
    );
    assert!(said.contains("Which of them may aas pick?"), "{said}");
    let kept = f.dir.join("aas/together.json");
    assert_eq!(std::fs::read_to_string(kept).unwrap().trim(), "false");
}

/// A script that ran with no default account goes on doing so.
#[test]
fn without_a_default_account_emails_leave_nobody_out() {
    let f = Fixture::new();
    f.run("project", &["email", "work", "a@company.example"]);
    f.run("project", &["email", "home", "c@home.example"]);
    let _ = std::fs::remove_file(f.dir.join("aas/.active.json"));
    let (_, said) = f.run("project", &["exec", "claude"]);
    assert!(said.contains("ran work"), "{said}");
    // A conversation is there already, and may be of the other company.
    for go_on in [
        &["exec", "claude", "--", "--continue"][..],
        &["exec", "claude", "--resume"],
        &["exec", "claude", "--fallback", "home", "--", "-pc", "more"],
        &["exec", "claude", "--", "-r1111"],
        &["exec", "claude", "codex", "--", "resume", "--last"],
        &["exec", "claude", "codex", "-s", "resume", "--last"],
        &[
            "exec", "claude", "codex", "exec", "--json", "resume", "--last",
        ],
        &["exec", "claude", "codex", "--", "e", "resume", "--last"],
    ] {
        let (code, said) = f.run("project", go_on);
        assert_eq!(code, Some(1), "{said}");
        assert!(
            !said.contains("ran ") && said.contains("aas exec <account>"),
            "{said}"
        );
    }
    let (_, said) = f.run("project", &["exec", "codex", "--", "resume", "--last"]);
    assert!(said.contains("ran "), "one domain: {said}");
}

/// At the limit the other company's account is offered only where this one has none, and nothing
/// goes there by itself.
#[test]
fn a_conversation_goes_to_another_email_domain_only_after_a_yes() {
    let f = Fixture::new();
    f.run("project", &["email", "work", "a@company.example"]);
    f.run("project", &["email", "tight", "b@company.example"]);
    f.run("project", &["email", "home", "c@gmail.com"]);
    let start = || f.command("project", &["exec", "work"]);
    let (_, said) = f.answered(start(), &["\n"]);
    assert!(
        said.contains("on tight") && !said.contains("ran home"),
        "{said}"
    );
    f.run("project", &["hide", "tight"]);
    let (_, said) = f.answered(start(), &["\n"]);
    let question =
        "Send this conversation, which is of company.example, to home without an owner? [y/N]";
    assert!(
        said.contains(question) && said.contains("c@gmail.com"),
        "{said}"
    );
    assert!(!said.contains("ran home"), "{said}");
    let (_, said) = f.answered(start(), &["y\n"]);
    assert!(said.contains("ran home"), "{said}");
    // Nobody to ask.
    let (_, said) = f.run("project", &["exec", "work"]);
    assert!(
        said.contains("aas exec home") && !said.contains("ran home"),
        "{said}"
    );
}

#[test]
fn setup_keeps_the_cli_that_was_chosen_for_a_wrapper() {
    let f = Fixture::new();
    f.program("../home/chosen", "echo chosen");
    std::fs::create_dir_all(f.dir.join("own")).unwrap();
    let own = f.dir.join("own/claude");
    std::fs::rename(f.dir.join("home/chosen"), &own).unwrap();
    let args = ["shim", "install", "claude", "--bin", own.to_str().unwrap()];
    let (code, said) = f.run("project", &args);
    assert_eq!(code, Some(0), "{said}");
    let wrapper = || std::fs::read_to_string(f.dir.join("aas/shims/claude")).unwrap();
    assert!(wrapper().contains(own.to_str().unwrap()));
    let (_, said) = f.answered(f.command("project", &["setup"]), &["y\n"]);
    assert!(f.dir.join("home/.zshrc").exists(), "{said}");
    assert!(wrapper().contains(own.to_str().unwrap()), "{said}");
}

#[test]
fn removing_the_wrapper_says_which_folders_plain_claude_no_longer_keeps_to() {
    let f = Fixture::new();
    f.run("client", &["here", "work", "--exec-only"]);
    // Without the line it never kept to it.
    f.run("project", &["shim", "install"]);
    let (_, said) = f.run("project", &["shim", "uninstall"]);
    assert!(!said.contains("no longer keeps"), "{said}");
    f.run("project", &["shim", "install", "--setup"]);
    let (_, said) = f.run("project", &["shim", "uninstall"]);
    let folder = "`claude` no longer keeps to the accounts of ~/client";
    assert!(said.contains(folder), "{said}");
}

#[test]
fn a_nearly_empty_account_is_not_picked_for_its_owner_without_a_word() {
    let f = Fixture::new();
    f.run("project", &["switch", "home"]);
    f.run("project", &["owner", "home", "me"]);
    let reading = |used: f64| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        json!({"fetchedAtMs":now,"usage":{"plan":"pro","headline":"","notes":[],"meters":[
            {"label":"5h","used_pct":used,"reset_ms":now + 7_200_000}]}})
    };
    let cache = json!({"version":1,"entries":{"claude/home":reading(96.0),
        "claude/work":reading(20.0),"claude/tight":reading(99.0)}});
    std::fs::write(f.dir.join("aas/usage-cache.json"), cache.to_string()).unwrap();
    let (_, said) = f.run("project", &["exec", "claude"]);
    assert!(said.contains("ran home"), "{said}");
    let aside = "not picked, but run by name: work (without an owner)\n";
    assert!(said.contains(aside), "{said}");
    // A person is asked first; Enter alone stays with the owner.
    let start = || f.command("project", &["exec", "claude"]);
    let (_, said) = f.answered(start(), &["\n"]);
    assert!(said.contains("has only 4% left of its 5h"), "{said}");
    assert!(
        said.contains("Start on work without an owner instead of home? [y/N]"),
        "{said}"
    );
    assert!(
        said.contains("ran home") && !said.contains("ran work"),
        "{said}"
    );
    let (_, said) = f.answered(start(), &["y\n", "\n"]);
    assert!(
        said.contains("ran work") && !said.contains("ran home"),
        "{said}"
    );
    // By the provider's name nothing of `tight`'s owner is picked: the default one is another's.
    let (_, said) = f.run("project", &["exec", "tight"]);
    assert!(
        said.contains("To run another: aas exec <account>"),
        "{said}"
    );
    // One of the same owner that is nearly out as well does not keep a person from being asked.
    f.run("project", &["owner", "tight", "me"]);
    std::fs::write(f.dir.join("aas/usage-cache.json"), cache.to_string()).unwrap();
    let (_, said) = f.answered(start(), &["\n"]);
    assert!(said.contains("Start on work without an owner"), "{said}");
}

/// Until the person has said whether email domains matter, the first nearly empty account asks, and
/// the answer is kept.
#[test]
fn whether_email_domains_matter_is_asked_once_when_it_costs_something() {
    let f = Fixture::new();
    f.run("project", &["email", "work", "me@company.example"]);
    f.run("project", &["email", "home", "me@home.example"]);
    f.run("project", &["hide", "tight"]);
    f.run("project", &["switch", "home"]);
    let left = |home: f64| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let reading = |used: f64| {
            json!({"fetchedAtMs":now,"usage":{"plan":"pro","headline":"","notes":[],"meters":[
                {"label":"5h","used_pct":used,"reset_ms":now + 7_200_000}]}})
        };
        let cache = json!({"version":1,"entries":{"claude/home":reading(100.0 - home),
            "claude/work":reading(20.0)}});
        std::fs::write(f.dir.join("aas/usage-cache.json"), cache.to_string()).unwrap();
    };
    let said_file = f.dir.join("aas/together.json");
    let start = || f.command("project", &["exec", "claude"]);
    left(4.0);
    // Nobody to ask: nothing is decided, nothing crosses and nothing starts.
    let (code, said) = f.run("project", &["exec", "claude"]);
    assert_eq!(code, Some(1), "{said}");
    assert!(!said.contains("ran ") && !said_file.exists(), "{said}");
    let (_, said) = f.run("project", &["usage", "claude"]);
    assert!(
        said.contains("aas exec claude → claude/home")
            && said.contains("whether to start on this one instead"),
        "{said}"
    );
    assert!(
        said.contains("of company.example") && said.contains("aas owner --by-email"),
        "{said}"
    );
    let question = "whatever its email domain\r\n";
    // Enter alone, or what is no answer, decides nothing: it is asked again.
    for answer in ["\n", "4\n"] {
        left(4.0);
        let (_, said) = f.answered(start(), &[answer]);
        assert!(
            said.contains(question) && said.contains("this is asked again"),
            "{said}"
        );
        assert!(
            said.contains("ran home") && !said.contains("ran work"),
            "{said}"
        );
        // The question says it; the warning for those who cannot be asked does not come on top.
        assert!(!said.contains("are not picked, but run by name"), "{said}");
        assert!(!said_file.exists(), "{said}");
    }
    // A yes from habit is for this once, and a script still stops.
    left(4.0);
    let (_, said) = f.answered(start(), &["y\n", "\n"]);
    assert!(
        said.contains("ran work") && !said.contains("ran home"),
        "{said}"
    );
    assert!(said.contains("This once") && !said_file.exists(), "{said}");
    left(4.0);
    assert_eq!(f.run("project", &["exec", "claude"]).0, Some(1));
    // `always` is kept: said, with what else it is about and the way back, and neither a person nor
    // a script is asked or stopped.
    let codex = |name: &str| {
        json!({"provider":"codex","name":name,"addedAt":"2026-01-01","profileType":"isolated",
            "email":format!("me@{name}.example")})
    };
    let bundle = json!({"version":1,"accounts":[codex("one"), codex("two")]});
    let path = f.dir.join("codex.json");
    std::fs::write(&path, bundle.to_string()).unwrap();
    f.run("project", &["import", path.to_str().unwrap()]);
    left(4.0);
    let (_, said) = f.answered(start(), &["a\n", "\n"]);
    assert!(said.contains("domain (also for codex)"), "{said}");
    assert!(
        said.contains("ran work") && !said.contains("ran home"),
        "{said}"
    );
    assert!(said.contains("Back: aas owner --by-email"), "{said}");
    assert_eq!(std::fs::read_to_string(&said_file).unwrap().trim(), "true");
    left(4.0);
    let (_, said) = f.answered(start(), &["\n"]);
    assert!(
        said.contains("ran work") && !said.contains("[y/a/n]"),
        "{said}"
    );
    // So is a no: not asked again while there is something left, and a crossing needs a yes after that.
    std::fs::remove_file(&said_file).unwrap();
    left(4.0);
    let (_, said) = f.answered(start(), &["n\n"]);
    assert!(
        said.contains("ran home") && !said.contains("ran work"),
        "{said}"
    );
    assert!(said.contains("Back: aas owner --together"), "{said}");
    assert_eq!(std::fs::read_to_string(&said_file).unwrap().trim(), "false");
    left(4.0);
    let (code, said) = f.run("project", &["exec", "claude"]);
    assert!(code == Some(0) && said.contains("ran home"), "{said}");
    left(4.0);
    let (_, said) = f.answered(start(), &[]);
    assert!(said.contains("ran home") && !said.contains("[y/"), "{said}");
    let (_, said) = f.run("project", &["usage", "claude"]);
    assert!(!said.contains("asks first"), "{said}");
    left(0.0);
    let (_, said) = f.answered(start(), &["\n"]);
    assert!(
        said.contains("Start on work of company.example instead of home? [y/N]"),
        "{said}"
    );
    // Together: the one with more quota from now on, without a question.
    f.run("project", &["owner", "--together"]);
    left(4.0);
    let (_, said) = f.run("project", &["exec", "claude"]);
    assert!(said.contains("ran work"), "{said}");
}

/// Where a folder names only an account of another provider, going on keeps to its owner, too, whatever
/// was said about all accounts.
#[test]
fn a_folder_of_one_owner_is_not_left_by_itself_with_nothing_left() {
    let f = Fixture::new();
    for (name, email) in [
        ("work", "me@company.example"),
        ("home", "me@home.example"),
        ("home.codex", "me@home.example"),
    ] {
        f.run("project", &["email", name, email]);
    }
    f.run("project", &["hide", "tight"]);
    f.run("project", &["switch", "home"]);
    f.run("project", &["owner", "--together"]);
    f.run("client", &["here", "home.codex", "--exec-only"]);
    let left = |home: f64| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let reading = |left: f64| {
            json!({"fetchedAtMs":now,"usage":{"plan":"pro","headline":"","notes":[],"meters":[
                {"label":"5h","used_pct":100.0 - left,"reset_ms":now + 7_200_000}]}})
        };
        let cache = json!({"version":1,"entries":{"claude/home":reading(home),
            "claude/work":reading(80.0)}});
        std::fs::write(f.dir.join("aas/usage-cache.json"), cache.to_string()).unwrap();
    };
    let script = ["exec", "claude", "-p", "hello"];
    left(0.0);
    let (code, said) = f.run("client", &script);
    assert_eq!(code, Some(1), "{said}");
    assert!(
        !said.contains("ran ") && said.contains("aas exec work -p hello"),
        "{said}"
    );
    left(0.0);
    let (_, said) = f.run("client", &["usage", "claude"]);
    assert!(
        said.contains("one of company.example has more left") && !said.contains("--together"),
        "{said}"
    );
    // A person is asked, and Enter alone moves nothing.
    left(0.0);
    let (_, said) = f.answered(f.command("client", &["exec", "claude"]), &["\n"]);
    assert!(
        said.contains("Start on work of company.example instead of home? [y/N]"),
        "{said}"
    );
    assert!(!said.contains("ran work"), "{said}");
    // Elsewhere it picks among all.
    left(0.0);
    let (_, said) = f.run("project", &script);
    assert!(said.contains("ran work"), "{said}");
}

/// A script does not start on a nearly empty account while nobody said whether email domains matter.
#[test]
fn a_script_waits_for_the_word_about_email_domains() {
    let f = Fixture::new();
    f.run("project", &["email", "work", "me@company.example"]);
    f.run("project", &["email", "home", "me@home.example"]);
    f.run("project", &["hide", "tight"]);
    f.run("project", &["switch", "home"]);
    let left = |home: f64, work: f64| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let reading = |left: f64| {
            json!({"fetchedAtMs":now,"usage":{"plan":"pro","headline":"","notes":[],"meters":[
                {"label":"5h","used_pct":100.0 - left,"reset_ms":now + 7_200_000}]}})
        };
        let cache = json!({"version":1,"entries":{"claude/home":reading(home),
            "claude/work":reading(work)}});
        std::fs::write(f.dir.join("aas/usage-cache.json"), cache.to_string()).unwrap();
    };
    let script = ["exec", "claude", "-p", "hello"];
    let said_file = f.dir.join("aas/together.json");
    let runs = |args: &[&str], who: &str| {
        // Its conversations do not matter here, so the agent need not stay open.
        let output = f.command("project", args).env("SILENT", "1").output();
        let output = output.unwrap();
        let code = output.status.code();
        let said = [output.stdout, output.stderr].concat();
        let said = String::from_utf8_lossy(&said).into_owned();
        assert!(
            said.contains(&format!("ran {who} ")) && !said.contains("Nothing was started"),
            "{args:?}: {said}"
        );
        (code, said)
    };

    left(4.0, 80.0);
    let output = f.command("project", &script).output().unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert!(output.stdout.is_empty(), "{output:?}");
    for part in [
        "claude/home, of home.example, has only 4% left of its 5h",
        "Nothing was started",
        ", of company.example:\n",
        "aas exec work -p hello\n",
        "aas owner --together (",
        "aas owner --by-email (",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }
    assert!(!said.contains("are not picked, but run by name"), "{said}");
    // One that prints an answer and ends asks nobody in a terminal either.
    let (code, said) = f.answered(f.command("project", &script), &[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(!said.contains("ran "), "{said}");
    // Nor does a script that runs in a terminal; the person who types the same is asked. That a
    // shell gave the command its own process group tells the two apart.
    let in_terminal = |by_shell: bool, args: &[&str], answers: &[&str]| {
        let mut command = f.command("project", &[]);
        if by_shell {
            let mut shell = Command::new("/bin/bash");
            // With job control, as where commands are typed. The bash of macOS ignores `-m` here.
            shell.args(["-c", "set -m\n\"$0\" \"$@\"\nexit $?"]);
            shell.arg(command.get_program());
            shell.env_clear();
            for (key, value) in command.get_envs() {
                shell.env(key, value.unwrap());
            }
            shell.current_dir(command.get_current_dir().unwrap());
            command = shell;
        }
        command.args(args).env("SILENT", "1");
        command.env(
            "AAS_TEST_ANSWER_MS",
            if answers.concat().is_empty() {
                "300"
            } else {
                "60000"
            },
        );
        // SAFETY: both calls may be made between fork and exec.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }
        f.answered(command, answers)
    };
    let typed = |args: &[&str], answer: &str| in_terminal(true, args, &[answer]).1;
    // One that has the terminal to itself was started by a program.
    left(4.0, 80.0);
    let (code, said) = in_terminal(false, &script, &[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(
        !said.contains("[y/a/n]") && !said.contains("ran "),
        "{said}"
    );
    for (home, answer, who, kept) in [
        (4.0, "y\n", "work", None),
        (0.0, "y\n", "work", None),
        (4.0, "\n", "home", None),
        (4.0, "a\n", "work", Some("true")),
        (4.0, "n\n", "home", Some("false")),
    ] {
        left(home, 80.0);
        let said = typed(&script, answer);
        assert!(said.contains(&format!("ran {who} ")), "{answer}: {said}");
        assert!(!said.contains("are not picked, but run by name"), "{said}");
        let file = std::fs::read_to_string(&said_file).ok();
        assert_eq!(file.as_deref().map(str::trim), kept, "{said}");
        if kept.is_some() {
            left(4.0, 80.0);
            let (_, said) = in_terminal(true, &script, &[]);
            assert!(!said.contains("[y/a/n]"), "{said}");
            assert!(said.contains(&format!("ran {who} ")), "{answer}: {said}");
            std::fs::remove_file(&said_file).unwrap();
        }
    }
    // Without an answer nothing is waited for or started, and nothing is kept.
    left(4.0, 80.0);
    let (code, said) = in_terminal(true, &script, &[""]);
    assert_eq!(code, Some(1), "{said}");
    assert!(
        said.contains("No answer.") && said.contains("aas exec work -p hello"),
        "{said}"
    );
    assert!(!said.contains("ran ") && !said_file.exists(), "{said}");
    // A named account is not asked about.
    left(4.0, 80.0);
    let (_, said) = in_terminal(true, &["exec", "home", "-p", "hello"], &[]);
    assert!(said.contains("ran home "), "{said}");
    left(4.0, 80.0);
    // The table tells it beforehand.
    let (_, said) = f.run("project", &["usage", "claude"]);
    assert!(
        said.contains("Nearly out, so without a terminal nothing starts"),
        "{said}"
    );

    // The command that is named works, and a named account always starts.
    runs(&["exec", "work", "-p", "hello"], "work");
    left(4.0, 80.0);
    let named = runs(&["exec", "home", "-p", "hello"], "home");
    left(4.0, 80.0);
    runs(&["home", "-p", "hello"], "home");
    // So does whatever says how to pick, or uses no quota.
    left(4.0, 80.0);
    runs(&["exec", "claude", "--anyway", "-p", "hello"], "work");
    left(4.0, 80.0);
    runs(&["exec", "claude", "--", "--version"], "home");
    left(4.0, 80.0);
    runs(
        &["exec", "claude", "--fallback", "work", "--", "-p", "hello"],
        "aas-proxy-dummy",
    );
    // With more than a tenth left, or nothing better elsewhere, it starts.
    left(11.0, 80.0);
    runs(&script, "home");
    left(4.0, 9.0);
    runs(&script, "home");
    f.run("project", &["hide", "work"]);
    left(4.0, 80.0);
    runs(&script, "home");
    f.run("project", &["unhide", "work"]);

    // Whoever answered is not stopped, and a named account starts as it did.
    for (answer, who) in [("false", "home"), ("true", "work")] {
        std::fs::write(&said_file, answer).unwrap();
        left(4.0, 80.0);
        runs(&script, who);
        left(4.0, 80.0);
        let again = runs(&["exec", "home", "-p", "hello"], "home");
        // Only what helps then is another: with `--together` the provider's name.
        let same = |(code, said): &(Option<i32>, String)| {
            (*code, said.split(" To ").next().map(str::to_string))
        };
        assert_eq!(same(&again), same(&named), "{answer}");
    }
    std::fs::remove_file(&said_file).unwrap();
    // Nor is one who said whose they are.
    f.run("project", &["owner", "home", "me"]);
    left(4.0, 80.0);
    runs(&script, "home");
}

/// What was set aside or said already is known at the limit.
#[test]
fn a_limit_names_what_is_set_aside_and_repeats_no_answered_question() {
    let f = Fixture::new();
    for (name, email) in [
        ("work", "me@company.example"),
        ("tight", "me@company.example"),
        ("home", "me@home.example"),
    ] {
        f.run("project", &["email", name, email]);
    }
    let (_, said) = f.run("project", &["switch", "codex", "home"]);
    assert!(
        said.contains("Did you mean `aas switch home.codex`?"),
        "{said}"
    );
    f.run("project", &["owner", "--together"]);
    f.run("project", &["hide", "tight"]);
    let (_, said) = f.run("project", &["exec", "work"]);
    assert!(said.contains("Next: claude/home"), "{said}");
    assert!(said.contains("home is signed in as"), "{said}");
    assert!(!said.contains("aas owner work"), "{said}");
    f.run("client", &["here", "home", "--exec-only"]);
    let (_, said) = f.run("project", &["exec", "work"]);
    assert!(
        said.contains("run by name: tight (hidden), home (kept for another folder)")
            || said.contains("run by name: home (kept for another folder), tight (hidden)"),
        "{said}"
    );
    // In a folder of its own accounts they would be refused.
    f.run("client", &["here", "work", "--exec-only"]);
    let (_, said) = f.run("client", &["exec", "work"]);
    assert!(
        said.contains("No other claude account") && !said.contains("run by name"),
        "{said}"
    );
}

/// What is said about a nearly empty account is what a start does, whatever else is set.
#[test]
fn the_question_about_email_domains_is_announced_only_where_it_comes() {
    let f = Fixture::new();
    f.run("project", &["email", "work", "me@company.example"]);
    f.run("project", &["email", "tight", "you@third.example"]);
    f.run("project", &["email", "home", "me@home.example"]);
    f.run("project", &["switch", "home"]);
    let left = |home: f64, work: f64| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let reading = |left: f64| {
            json!({"fetchedAtMs":now,"usage":{"plan":"pro","headline":"","notes":[],"meters":[
                {"label":"5h","used_pct":100.0 - left,"reset_ms":now + 7_200_000}]}})
        };
        let cache = json!({"version":1,"entries":{"claude/home":reading(home),
            "claude/work":reading(work),"claude/tight":reading(1.0)}});
        std::fs::write(f.dir.join("aas/usage-cache.json"), cache.to_string()).unwrap();
    };
    let start = |more: &[&str]| f.command("project", &[&["exec", "claude"], more].concat());
    let aside = "are not picked, but run by name";
    let asks = "whether to start on this one instead";

    // With sessions spread, the line about them does not take the place of the pick.
    f.run("project", &["spread", "on"]);
    left(4.0, 80.0);
    let (_, said) = f.run("project", &["usage", "claude"]);
    assert_eq!(said.matches("aas exec claude ").count(), 1, "{said}");
    assert!(said.contains(asks), "{said}");
    f.run("project", &["spread", "off"]);

    // The other ones are nearly out as well: there is nothing to ask about.
    left(4.0, 9.0);
    let (_, said) = f.answered(start(&[]), &[]);
    assert!(said.contains("ran home"), "{said}");
    let (_, said) = f.run("project", &["usage", "claude"]);
    assert!(!said.contains(asks), "{said}");

    // Nor if the other one has conversations of its own: neither the start nor `aas usage` offers it.
    f.run("project", &["sharing", "work", "--isolated"]);
    left(4.0, 80.0);
    let (_, said) = f.answered(start(&[]), &[]);
    assert!(said.contains("ran home") && said.contains(aside), "{said}");
    left(4.0, 80.0);
    let (_, said) = f.run("project", &["usage", "claude"]);
    assert!(!said.contains(asks), "{said}");
    f.run("project", &["sharing", "work", "--shared"]);

    // The conversation goes along, which is said first.
    left(4.0, 80.0);
    let (_, said) = f.answered(start(&["--", "--continue"]), &["\n"]);
    assert!(
        said.contains("With y or a the conversation you go on with goes to work too"),
        "{said}"
    );
    left(4.0, 80.0);
    let (_, said) = f.answered(start(&[]), &["\n"]);
    assert!(!said.contains("goes to work too"), "{said}");

    // Nothing left: both are shown, and a no is kept.
    left(0.0, 80.0);
    let (_, said) = f.run("project", &["usage", "claude"]);
    assert!(
        said.contains("without a terminal nothing starts. In a terminal aas asks first")
            && said.contains("of company.example")
            && said.contains("of home.example"),
        "{said}"
    );
    let (code, said) = f.run("project", &["exec", "claude"]);
    assert!(code != Some(0) && !said.contains("ran "), "{said}");
    // Kept apart it would not start either.
    assert!(
        said.contains("aas owner --together") && !said.contains("--by-email"),
        "{said}"
    );
    // An account that was named is asked about whatever is set, so no setting is named for it.
    let kept = f.dir.join("aas/together.json");
    let (_, said) = f.answered(f.command("project", &["exec", "home"]), &["y\n", "\n"]);
    assert!(said.contains("ran work") && !kept.exists(), "{said}");
    left(0.0, 80.0);
    let (_, said) = f.answered(start(&[]), &["a\n", "\n"]);
    assert!(said.contains("ran work") && kept.exists(), "{said}");
    std::fs::remove_file(&kept).unwrap();
    left(0.0, 80.0);
    let (_, said) = f.answered(start(&[]), &["n\n"]);
    assert!(
        said.contains("has nothing left of its 5h") && said.contains("ran home"),
        "{said}"
    );
    assert!(kept.exists(), "{said}");
    std::fs::remove_file(&kept).unwrap();

    // One that has an owner by the person's word stays apart.
    f.run("project", &["owner", "tight", "client"]);
    left(4.0, 80.0);
    let (_, said) = f.answered(start(&[]), &["\n"]);
    assert!(said.contains("pick any you gave no owner by"), "{said}");
    let (_, said) = f.answered(f.command("project", &["setup"]), &["n\n", "\n"]);
    assert!(said.contains("those I gave an owner stay apart"), "{said}");

    // An account with conversations of its own is not asked about: the warning comes instead.
    f.run("project", &["sharing", "home", "--isolated"]);
    left(4.0, 80.0);
    let (_, said) = f.answered(start(&[]), &[]);
    assert!(said.contains(aside) && said.contains("ran home"), "{said}");
    let (_, said) = f.run("project", &["usage", "claude"]);
    assert!(
        !said.contains(asks) && said.contains("One that has more runs by its name"),
        "{said}"
    );
}

/// The domain of the default account is no promise while there is none.
#[test]
fn setup_says_that_without_a_default_account_all_are_picked_from() {
    let f = Fixture::new();
    f.run("project", &["email", "work", "me@company.example"]);
    f.run("project", &["email", "home", "me@home.example"]);
    let (_, said) = f.answered(f.command("project", &["setup"]), &["\n", "2\n"]);
    assert!(
        said.contains("claude has no default account yet: aas picks among all"),
        "{said}"
    );
    // The login that the CLI has decides as well, without any switch.
    std::fs::remove_file(f.dir.join("aas/together.json")).unwrap();
    let native = f.dir.join("home/.claude");
    std::fs::create_dir_all(&native).unwrap();
    let login = json!({"claudeAiOauth":{"accessToken":"home","refreshToken":"r-home",
        "expiresAt":4_000_000_000_000i64}});
    std::fs::write(native.join(".credentials.json"), login.to_string()).unwrap();
    let (_, said) = f.run("project", &["exec", "claude"]);
    assert!(said.contains("ran home"), "{said}");
    let (_, said) = f.answered(f.command("project", &["setup"]), &["\n", "2\n"]);
    assert!(!said.contains("has no default account yet"), "{said}");
    // So does an owner that was given: those of others are not picked then.
    std::fs::remove_file(f.dir.join("aas/together.json")).unwrap();
    std::fs::remove_file(native.join(".credentials.json")).unwrap();
    f.run("project", &["owner", "tight", "client"]);
    let (_, said) = f.answered(f.command("project", &["setup"]), &["\n", "2\n"]);
    assert!(!said.contains("has no default account yet"), "{said}");
}

#[test]
fn a_folder_goes_on_only_with_its_accounts() {
    let f = Fixture::new();
    f.run("client", &["here", "work", "home", "--exec-only"]);
    let start = f.command("client", &["exec", "work"]);
    let (_, said) = f.answered(start, &["\n"]);
    assert!(
        said.contains("Go on with this conversation on home? [Y/n]"),
        "{said}"
    );
    assert!(said.contains("ran home"), "{said}");
    // The wrapper of plain `claude` marks its start; the account chosen here still runs.
    let mut start = f.command("client", &["exec", "work"]);
    start.env("AAS_SHIM", "1");
    let (_, said) = f.answered(start, &["\n"]);
    let last = said.rfind("ran home").expect(&said);
    assert!(last > said.find("[Y/n]").unwrap(), "{said}");

    f.run("client", &["here", "work", "--exec-only"]);
    let (_, said) = f.run("client", &["exec", "work"]);
    assert!(said.contains("No other claude account for"), "{said}");
    assert!(!said.contains("--resume"), "{said}");
}

#[test]
fn nothing_is_offered_for_a_conversation_that_is_kept_or_not_certain() {
    let f = Fixture::new();
    f.run("project", &["sharing", "work", "--isolated"]);
    let (_, said) = f.run("project", &["exec", "work"]);
    assert!(said.contains("Its conversations are its own"), "{said}");
    assert!(!said.contains("--resume"), "{said}");

    // Another conversation of the folder ends at a limit as well.
    let beside = r#"{"type":"assistant","isApiErrorMessage":true,"error":"rate_limit","quotaLimits":{"status":"rejected"},"timestamp":"NOW"}"#;
    let f = Fixture::new();
    let run = |account: &str, silent: &str| {
        let mut command = f.command("project", &["exec", account]);
        command.env("BESIDE", beside).env("SILENT", silent);
        let output = command.output().unwrap();
        String::from_utf8([output.stdout, output.stderr].concat()).unwrap()
    };
    let said = run("work", "");
    assert!(said.contains(&format!("--resume {ID}")), "{said}");
    let said = run("work", "1");
    assert!(
        said.contains("cannot tell whether it was this one"),
        "{said}"
    );
    assert!(!said.contains(ID), "{said}");
    // Only the other one ended there.
    let said = run("home", "");
    assert!(
        !said.contains("usage limit") && !said.contains("--resume"),
        "{said}"
    );

    // Codex has the file of its conversation open. An idle one beside another session has not.
    let codex = |creator: &str, began: &str, idle: &str, args: &[&str]| {
        let mut command = f.command("project", &["exec", "work.codex"]);
        command.args(args).env("CREATOR", creator);
        command.env("BEGAN", began).env("IDLE", idle);
        let output = command.output().unwrap();
        String::from_utf8([output.stdout, output.stderr].concat()).unwrap()
    };
    let (own, old) = ("a-work.codex", "2026-01-01T00:00:00.000Z");
    let goes_on = "aas exec home.codex -- resume abc";
    let said = codex(own, "", "", &[]);
    assert!(said.contains(goes_on), "{said}");
    // Two logins of one workspace have the same account id.
    let said = codex(own, "", "1", &[]);
    assert!(
        said.contains("cannot tell whether it was this one") && !said.contains(goes_on),
        "{said}"
    );
    let said = codex("a-home.codex", "", "1", &[]);
    assert!(
        !said.contains("home.codex --") && !said.contains("cannot tell"),
        "{said}"
    );
    let said = codex("a-home.codex", old, "1", &[]);
    assert!(
        said.contains("cannot tell whether it was this one"),
        "{said}"
    );
    for (idle, args) in [("", &["resume", "--last"][..]), ("1", &["resume", "abc"])] {
        let said = codex("a-home.codex", old, idle, args);
        assert!(said.contains(goes_on), "{said}");
    }
}

#[test]
fn plain_claude_goes_on_too_once_it_is_set_up() {
    let f = Fixture::new();
    let hint = "aas setup";
    let (_, said) = f.run("project", &["switch", "work"]);
    assert!(said.contains(hint), "{said}");
    let startup = f.dir.join("home/.zshrc");
    std::fs::write(&startup, "alias a=b").unwrap();
    for _ in 0..2 {
        let (code, said) = f.run("project", &["shim", "install", "--setup"]);
        assert_eq!(code, Some(0), "{said}");
    }
    let shims = f.dir.join("aas/shims");
    let text = std::fs::read_to_string(&startup).unwrap();
    let line = format!("export PATH=\"{}:$PATH\"", shims.display());
    assert!(text.starts_with("alias a=b\n"), "{text}");
    assert_eq!(text.lines().filter(|l| *l == line).count(), 1, "{text}");
    let (_, said) = f.run("project", &["switch", "work"]);
    assert!(!said.contains(hint), "{said}");

    let claude = shims.join("claude");
    crate::test_program::settle(&claude);
    let aas = f.command("project", &[]);
    let mut plain = Command::new(&claude);
    plain
        .current_dir(aas.get_current_dir().unwrap())
        .env_clear();
    for (name, value) in aas.get_envs() {
        plain.env(name, value.unwrap());
    }
    let path = format!("{}:{}/bin:/usr/bin:/bin", shims.display(), f.dir.display());
    plain.env("PATH", path);
    let (code, said) = f.answered(plain, &["n\n"]);
    assert_eq!(code, Some(3), "{said}");
    assert!(said.contains("ran work"), "{said}");
    assert!(said.contains("on tight instead of work?"), "{said}");

    let (code, said) = f.run("project", &["remove", "claude", "nosuch", "--yes"]);
    assert_eq!(code, Some(1), "{said}");
}

#[test]
fn an_account_with_nothing_left_is_not_started_without_asking() {
    let f = Fixture::new();
    std::fs::write(f.dir.join("spent"), "").unwrap();
    f.run("project", &["usage"]);
    let start = || f.command("project", &["exec", "work", "--model", "opus"]);
    f.run("project", &["hide", "tight"]);
    let (_, said) = f.answered(start(), &["y\n"]);
    assert!(
        said.contains("claude/work has nothing left of its 5h"),
        "{said}"
    );
    assert!(
        said.contains("Start on home instead of work? [y/N]"),
        "{said}"
    );
    assert!(said.contains("ran home with: --model opus"), "{said}");
    assert!(!said.contains("ran work"), "{said}");
    assert!(!said.contains("without being asked"), "{said}");
    // The default account would be asked about every time.
    f.run("project", &["switch", "work"]);
    let (_, said) = f.answered(start(), &["y\n"]);
    let end = "without being asked, in every terminal:  aas switch home";
    assert!(said.contains(end), "{said}");
    // The person may know better, and is asked again when it does end there.
    let (_, said) = f.answered(start(), &["\n", "y\n"]);
    assert!(said.contains("ran work with: --model opus"), "{said}");
    assert!(said.contains("ran home with: --resume"), "{said}");
    // Neither is a run that only prints an answer held up, in a terminal or not.
    for args in [
        &["exec", "work", "--", "-p", "hello"][..],
        &["exec", "work", "-p", "hello"],
    ] {
        let (_, said) = f.answered(f.command("project", args), &[]);
        assert!(said.contains("ran work with: -p hello"), "{said}");
        assert!(said.contains("aas exec home -- --resume"), "{said}");
    }
    // Nobody to ask: it starts as it was told to.
    let (_, said) = f.run("project", &["exec", "work"]);
    assert!(said.contains("ran work"), "{said}");
    assert!(!said.contains("Start on"), "{said}");
}

#[test]
fn only_a_conversation_is_moved_to_another_account() {
    let f = Fixture::new();
    std::fs::write(f.dir.join("spent"), "").unwrap();
    f.run("project", &["usage"]);
    for args in [
        &["exec", "work", "--", "mcp", "logout"][..],
        &["exec", "work", "--version"],
        &["exec", "work", "codex", "logout"],
    ] {
        let (_, said) = f.answered(f.command("project", args), &[]);
        assert!(!said.contains("Start on"), "{said}");
        assert!(!said.contains("ran home"), "{said}");
    }
}

#[test]
fn enter_alone_does_not_undo_anyway() {
    let f = Fixture::new();
    f.run("client", &["here", "home", "tight", "--exec-only"]);
    let start = f.command("client", &["exec", "work", "--anyway"]);
    let (_, said) = f.answered(start, &["\n"]);
    assert!(
        said.contains("It is then sent with that login. [y/N]"),
        "{said}"
    );
    assert_eq!(said.matches("ran ").count(), 1, "{said}");
}

#[test]
fn the_next_account_keeps_to_the_rules_however_the_provider_is_written() {
    let f = Fixture::new();
    for name in ["work", "tight"] {
        f.run("project", &["hide", name]);
    }
    for provider in ["claude", "Claude"] {
        let (_, said) = f.run("project", &["usage", provider]);
        assert!(
            said.contains("aas exec claude → claude/home"),
            "{provider}: {said}"
        );
    }
}

#[test]
fn without_an_owner_nothing_changes() {
    let f = Fixture::new();
    f.run("project", &["switch", "home"]);
    let file = f.dir.join("aas/accounts.json");
    let before = std::fs::read_to_string(&file).unwrap();
    let all = || {
        let said = [
            &["exec", "claude"][..],
            &["candidates", "claude"],
            &["list"],
            &["status"],
        ]
        .map(|args| f.run("project", args).1);
        // How old a reading is differs from one moment to the next.
        said.map(|said| said.split(", cached").next().unwrap().to_string())
    };
    // Read once, so that every later answer is the kept one.
    f.run("project", &["usage"]);
    let first = all();
    assert!(first[0].contains("ran work"), "{first:?}");
    assert!(!first.concat().contains("owner"), "{first:?}");
    f.run("project", &["owner", "tight", "acme"]);
    assert_ne!(first, all());
    f.run("project", &["owner", "tight", "--clear"]);
    assert_eq!(first, all());
    let json = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
    let after = std::fs::read_to_string(&file).unwrap();
    assert_eq!(json(&before)["accounts"], json(&after)["accounts"]);
}

#[test]
fn an_account_is_picked_only_for_its_owner() {
    let f = Fixture::new();
    f.run("project", &["switch", "home"]);
    f.run("project", &["owner", "work", "Company"]);
    f.run("project", &["owner", "work.codex", "company"]);
    let ran = |args: &[&str]| f.run("project", args).1;
    // `work` has the most left, and is not mine.
    let said = ran(&["exec", "claude"]);
    assert!(said.contains("ran tight"), "{said}");
    let said = ran(&["candidates", "claude"]);
    let line = said.lines().find(|line| line.contains("claude/work"));
    assert!(line.unwrap().contains("other_owner"), "{said}");
    assert!(ran(&["exec", "work"]).contains("ran work"));
    let said = ran(&["exec", "claude", "--anyway"]);
    assert!(
        said.contains("ran work") && said.contains("every owner"),
        "{said}"
    );
    // The other way round.
    ran(&["switch", "work"]);
    let said = ran(&["exec", "claude"]);
    assert!(
        said.contains("ran work") && said.contains("1 candidate"),
        "{said}"
    );
    let said = ran(&["owner"]);
    assert!(
        said.contains("Company  claude/work, codex/work.codex"),
        "{said}"
    );
    // It stays through a rename, and when the account is stored again without it.
    ran(&["rename", "work", "office"]);
    ran(&["rename", "office", "work"]);
    ran(&["import", f.dir.join("bundle.json").to_str().unwrap()]);
    assert_eq!(ran(&["owner", "work"]).trim(), "Company");
    // An owner stands for its accounts in a folder, whatever is the default.
    ran(&["switch", "home"]);
    let (_, said) = f.run("client", &["here", "company", "--exec-only"]);
    assert!(said.contains("work.codex"), "{said}");
    let (_, said) = f.run("client", &["exec", "claude"]);
    assert!(said.contains("ran work"), "{said}");
}

#[test]
fn a_conversation_crosses_to_another_owner_only_after_a_yes() {
    let f = Fixture::new();
    f.run("project", &["owner", "work", "company"]);
    f.run("project", &["owner", "home", "company"]);
    // `tight` has more left, but is of another owner.
    let (_, said) = f.run("project", &["exec", "work"]);
    assert!(said.contains("aas exec home -- --resume"), "{said}");
    assert!(!said.contains("tight"), "{said}");

    f.run("project", &["owner", "home", "acme"]);
    let (_, said) = f.run("project", &["exec", "work"]);
    let whose = "No other claude account of company is known to have quota left. tight is without an owner.";
    assert!(said.contains(whose), "{said}");
    for (answer, moved) in [("\n", false), ("y\n", true)] {
        // Also where Enter means yes among the folder's accounts.
        f.run("client", &["here", "work", "home", "--exec-only"]);
        let start = f.command("client", &["exec", "work"]);
        let (_, said) = f.answered(start, &[answer]);
        let question = "Send this conversation, which is of company, to home of acme? [y/N]";
        assert!(said.contains(question), "{said}");
        assert_eq!(said.contains("ran home"), moved, "{said}");
    }
}

#[test]
fn an_owner_that_is_set_while_the_agent_runs_counts() {
    let f = Fixture::new();
    f.run("client", &["here", "work", "home", "--exec-only"]);
    let start = f.command("client", &["exec", "work"]);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            f.run("project", &["owner", "work", "company"]);
        });
        let (_, said) = f.answered(start, &["\n"]);
        let question = "which is of company, to home without an owner? [y/N]";
        assert!(said.contains(question), "{said}");
        assert!(!said.contains("ran home"), "{said}");
    });
}

#[test]
fn a_conversation_that_cannot_be_told_is_not_sent_to_another_owner() {
    let f = Fixture::new();
    f.run("project", &["switch", "home"]);
    f.run("project", &["owner", "work", "company"]);
    let ended = || {
        let mut command = f.command("project", &["exec", "work"]);
        let output = command.env("SILENT", "1").output().unwrap();
        String::from_utf8_lossy(&output.stderr).into_owned()
    };
    let said = ended();
    assert!(said.contains("cannot tell whether"), "{said}");
    assert!(said.contains("is without an owner."), "{said}");
    assert!(!said.contains("aas exec claude"), "{said}");
    f.run("project", &["owner", "tight", "company"]);
    let said = ended();
    assert!(said.contains("aas exec tight -- --resume"), "{said}");
    f.run("project", &["owner", "work", "--clear"]);
    f.run("project", &["owner", "tight", "--clear"]);
    assert!(ended().contains("aas exec claude -- --resume"));
}

#[test]
fn an_account_that_is_gone_when_the_agent_ends_stops_nothing_without_owners() {
    let f = Fixture::new();
    let file = f.dir.join("aas/accounts.json");
    let all = std::fs::read_to_string(&file).unwrap();
    let ended = || {
        let mut said = String::new();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(1500));
                let text = std::fs::read_to_string(&file).unwrap();
                let mut store: serde_json::Value = serde_json::from_str(&text).unwrap();
                let accounts = store["accounts"].as_array_mut().unwrap();
                accounts.retain(|account| account["name"] != "work");
                std::fs::write(&file, store.to_string()).unwrap();
            });
            said = f.run("project", &["exec", "work"]).1;
        });
        said
    };
    let said = ended();
    assert!(said.contains("--resume"), "{said}");
    std::fs::write(&file, all).unwrap();
    f.run("project", &["owner", "work", "company"]);
    let said = ended();
    assert!(
        said.contains("no longer stored") && !said.contains("--resume"),
        "{said}"
    );
}

#[test]
fn with_nothing_left_of_an_owner_another_one_is_named_before_the_start() {
    let f = Fixture::new();
    std::fs::write(f.dir.join("spent"), "").unwrap();
    f.run("project", &["switch", "work"]);
    f.run("project", &["owner", "work", "company"]);
    f.run("project", &["hide", "tight"]);
    let start = |args: &[&str]| f.command("project", args);
    let question = "Start on home without an owner instead of work? [y/N]";
    let (_, said) = f.answered(start(&["exec", "claude"]), &["y\n"]);
    assert!(said.contains(question), "{said}");
    assert!(
        said.contains("ran home") && !said.contains("ran work"),
        "{said}"
    );
    let (_, said) = f.answered(start(&["exec", "claude"]), &["\n", "\n"]);
    assert!(
        said.contains("ran work") && !said.contains("ran home"),
        "{said}"
    );
    // Nobody to ask: nothing starts, and the one that has quota is named.
    let (code, said) = f.run("project", &["exec", "claude", "-p", "hello"]);
    assert_eq!(code, Some(1), "{said}");
    assert!(!said.contains("ran "), "{said}");
    assert!(
        said.contains("aas exec home -p hello\n") && said.contains(", without an owner:\n"),
        "{said}"
    );
    assert!(!said.contains("--together"), "{said}");
    let (_, said) = f.run("project", &["exec", "work", "-p", "hello"]);
    assert!(said.contains("ran work"), "{said}");
    assert!(
        said.contains("To run another: aas exec <account>"),
        "{said}"
    );
    // With aas's own options too: without `-i` the other login would see the shared conversations.
    let (_, said) = f.run("project", &["exec", "claude", "codex", "-i", "exec", "a b"]);
    assert!(
        said.contains("aas exec home codex -i exec 'a b'\n"),
        "{said}"
    );
    let (_, said) = f.run("project", &["exec", "claude", "-b", "--", "-p", "hi"]);
    assert!(said.contains("aas exec home -b -- -p hi\n"), "{said}");
    assert!(
        said.contains("aas exec claude --anyway -b -- -p hi"),
        "{said}"
    );
    let long = "word ".repeat(40);
    // Whole for a script, which has nobody to fill it in.
    let (_, said) = f.run("project", &["exec", "claude", "-p", &long]);
    assert!(
        said.contains(&format!("aas exec home -p '{long}'\n")),
        "{said}"
    );
    // On one line, whatever is in it.
    let (_, said) = f.run("project", &["exec", "claude", "-p", "it's\n\\n"]);
    assert!(
        said.contains("aas exec home -p $'it\\'s\\n\\\\n'\n"),
        "{said}"
    );
    let (_, said) = f.answered(start(&["exec", "claude", "-p", &long]), &[]);
    let said = said.replace('\r', "");
    assert!(
        said.contains("aas exec home <the same arguments>\n"),
        "{said}"
    );
    // A wrong option is reported instead.
    let (_, said) = f.run(
        "project",
        &["exec", "claude", "codex", "-s", "-i", "exec", "hi"],
    );
    assert!(
        !said.contains("Nothing was started") && !said.contains("ran "),
        "{said}"
    );
    // What uses no quota starts, and so does a run that names its next account.
    for args in [
        &["exec", "claude", "--", "--version"][..],
        &["exec", "claude", "mcp", "list"],
        &["exec", "claude", "--fallback", "home", "--", "-p", "hello"],
    ] {
        let (_, said) = f.run("project", args);
        assert!(said.contains("ran "), "{args:?} {said}");
        let (_, said) = f.answered(f.command("project", args), &[]);
        assert!(said.contains("ran "), "{args:?} {said}");
    }
    // The table names it as well.
    let (_, said) = f.run("project", &["usage"]);
    assert!(
        said.contains("runs by its name:  aas exec home  →  claude/home"),
        "{said}"
    );
    // The same where several of the owner have nothing left.
    f.run("project", &["owner", "tight", "company"]);
    let (_, said) = f.answered(start(&["exec", "claude"]), &["y\n"]);
    assert!(said.contains(question), "{said}");
    // Not for all of them.
    let (_, said) = f.run("project", &["exec", "claude", "--anyway"]);
    assert!(
        said.contains("ran home") && !said.contains("Nothing was started"),
        "{said}"
    );
}
