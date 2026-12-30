//! When an account runs out, its conversation can go on with another one. Once the agent has
//! closed, aas looks at whether the conversation ended at a usage limit and offers to open it with
//! the next account, or without a terminal prints the command that does.

use crate::here::whose;
use crate::ui::Decision;
use aas_core::naming::shell_arg;
use aas_core::{model::now_iso, store::AccountStore, AccountRecord};
use serde_json::Value;
use std::io::{BufRead, IsTerminal, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

/// Accounts that ran out since this aas was started. A cached reading may still give them quota.
static SPENT: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Whether an agent already ran, so that the account of this start was chosen by the person.
pub fn is_next() -> bool {
    SPENT.lock().is_ok_and(|spent| !spent.is_empty())
}

/// How much of the end of a conversation is read.
const TAIL: u64 = 4 * 1024 * 1024;

/// One run of an agent, from before it starts.
pub struct Watch {
    provider: String,
    home: PathBuf,
    folder: PathBuf,
    since: SystemTime,
    since_iso: String,
    /// What the agent was started with.
    forward: Vec<String>,
    /// The ids, or for Codex the file names, of the conversations that the agent itself has open.
    own: Vec<String>,
}

/// A conversation that was written to while the agent ran.
struct Conversation {
    id: String,
    /// Whether it can be tied to this run, and is not only of the same folder.
    ours: bool,
}

/// A conversation that ended at a usage limit.
struct Stopped {
    /// Unknown if others of this folder were written to at the same time.
    id: Option<String>,
    /// What the agent said.
    why: String,
}

impl Watch {
    /// `None` for an agent whose conversations aas cannot read.
    pub fn start(provider: &str, home: PathBuf, forward: &[String]) -> Option<Self> {
        if !matches!(provider, "claude" | "codex") {
            return None;
        }
        Some(Self {
            provider: provider.to_string(),
            home,
            folder: std::env::current_dir().ok()?,
            since: SystemTime::now(),
            since_iso: now_iso(),
            forward: forward.to_vec(),
            own: Vec::new(),
        })
    }

    /// Follow which conversation the agent is in, as long as it runs: `/clear` and `/resume` change
    /// it. Claude Code writes down which one it is and removes that when it closes; Codex keeps the
    /// file of the conversation open. Never returns.
    pub async fn follow(&mut self, pid: Option<u32>) {
        let Some(pid) = pid else {
            return std::future::pending().await;
        };
        if self.provider == "codex" {
            return self.follow_open(pid).await;
        }
        let file = self.home.join("sessions").join(format!("{pid}.json"));
        loop {
            if let Some(id) = self.session_of(&file) {
                self.own = vec![id];
            }
            // Often at first, for a session that ends at once.
            let young = self
                .since
                .elapsed()
                .is_ok_and(|age| age < Duration::from_secs(5));
            tokio::time::sleep(Duration::from_millis(if young { 200 } else { 2000 })).await;
        }
    }

    async fn follow_open(&mut self, pid: u32) {
        loop {
            let open = tokio::task::spawn_blocking(move || open_rollouts(pid)).await;
            if let Some(open) = open.ok().filter(|open| !open.is_empty()) {
                self.own = open;
            }
            let age = self.since.elapsed().unwrap_or_default();
            tokio::time::sleep(Duration::from_millis(match age.as_secs() {
                0..5 => 500,
                5..60 if self.own.is_empty() => 1000,
                _ if self.own.is_empty() => 2000,
                _ => 5000,
            }))
            .await;
        }
    }

    fn session_of(&self, file: &Path) -> Option<String> {
        let entry: Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
        // Not one that an earlier process of the same number left behind.
        let since = self.since.duration_since(SystemTime::UNIX_EPOCH).ok()?;
        let started = entry["startedAt"].as_u64()?;
        (u128::from(started) + 1000 >= since.as_millis())
            .then(|| entry["sessionId"].as_str().map(str::to_string))?
    }

    /// The conversation of this run, if a usage limit ended it. Another one in the same folder at
    /// the same time is not taken for it.
    fn stopped(&self) -> Option<Stopped> {
        let changed = match self.provider.as_str() {
            "claude" => self.claude_conversations(),
            _ => self.codex_conversations(),
        };
        // The file may have been written in the second before this run; what it says is exact.
        let during: Vec<_> = changed
            .into_iter()
            .filter_map(|(conversation, file)| {
                let end = tail(&file)?;
                let why = || limit_at_the_end(&self.provider, &end, &self.since_iso);
                said_since(&end, &self.since_iso).then(|| (conversation, why()))
            })
            .collect();
        let one = during.len() == 1;
        let (conversation, why) = during
            .into_iter()
            .find_map(|(conversation, why)| why.map(|why| (conversation, why)))?;
        Some(Stopped {
            id: (one && conversation.ours).then_some(conversation.id),
            why,
        })
    }

    /// Whether a run that only gives an answer, as in a script, ended at a limit instead.
    pub fn has_no_answer(&self, forward: &[String]) -> bool {
        only_answers(&self.provider, forward)
            && self.stopped().is_some_and(|stopped| stopped.id.is_some())
    }

    fn changed_since(&self, file: &Path) -> bool {
        let changed = file.metadata().and_then(|meta| meta.modified());
        // Some file systems keep whole seconds.
        changed.is_ok_and(|at| at + Duration::from_secs(1) >= self.since)
    }

    fn claude_conversations(&self) -> Vec<(Conversation, PathBuf)> {
        let projects = self.home.join("projects");
        if let Some(own) = self.own.first() {
            let folders = std::fs::read_dir(projects).into_iter().flatten().flatten();
            let files = folders.map(|folder| folder.path().join(format!("{own}.jsonl")));
            // One that was opened in two folders is in both; the one written to now is this run's.
            return files
                .filter(|file| file.is_file())
                .map(|file| {
                    let id = own.clone();
                    (Conversation { id, ours: true }, file)
                })
                .collect();
        }
        // It did not say which one it is in, so these are only of the same folder.
        let folder = self.folder.to_string_lossy();
        let name: String = folder
            .encode_utf16()
            .map(|unit| match u8::try_from(unit) {
                Ok(byte) if byte.is_ascii_alphanumeric() => byte as char,
                _ => '-',
            })
            .collect();
        let files = std::fs::read_dir(projects.join(name));
        files
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|file| file.extension().is_some_and(|ext| ext == "jsonl"))
            .filter(|file| self.changed_since(file))
            .filter_map(|file| {
                let id = file.file_stem()?.to_str()?.to_string();
                Some((Conversation { id, ours: false }, file))
            })
            .collect()
    }

    fn codex_conversations(&self) -> Vec<(Conversation, PathBuf)> {
        let account = self.codex_account();
        // sessions/<year>/<month>/<day>/rollout-*.jsonl; a resumed one stays where it was.
        let mut folders = vec![(self.home.join("sessions"), 0)];
        let mut found = Vec::new();
        while let Some((folder, depth)) = folders.pop() {
            for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
                let path = entry.path();
                if depth < 3 {
                    if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                        folders.push((path, depth + 1));
                    }
                } else if path.extension().is_some_and(|ext| ext == "jsonl")
                    && self.changed_since(&path)
                {
                    if let Some(found_one) = self.codex_conversation(&path, account.as_deref()) {
                        found.push((found_one, path));
                    }
                }
            }
        }
        found
    }

    /// The ChatGPT account of this run.
    fn codex_account(&self) -> Option<String> {
        let auth = std::fs::read(self.home.join("auth.json")).ok()?;
        let auth: Value = serde_json::from_slice(&auth).ok()?;
        auth["tokens"]["account_id"].as_str().map(str::to_string)
    }

    /// A conversation that a person can go on with, not of a subagent. Which account began it rules
    /// others out, but proves nothing: several logins can be of one ChatGPT workspace.
    fn codex_conversation(&self, file: &Path, account: Option<&str>) -> Option<Conversation> {
        let name = file.file_name()?.to_str()?;
        let open = self.own.iter().any(|own| own == name);
        if !open && !self.own.is_empty() {
            return None;
        }
        let mut first = String::new();
        let file = std::fs::File::open(file).ok()?.take(TAIL);
        std::io::BufReader::new(file).read_line(&mut first).ok()?;
        let line: Value = serde_json::from_str(&first).ok()?;
        let meta = &line["payload"];
        if line["type"] != "session_meta" || !meta["source"].is_string() {
            return None;
        }
        let id = meta["id"].as_str()?.to_string();
        // One that this run was started to open, or that it had open.
        let ours = open || self.forward.contains(&id);
        if !ours {
            let here = Path::new(meta["cwd"].as_str()?) == self.folder;
            let began = meta["timestamp"].as_str().unwrap_or_default();
            let creator = meta["creator_account_id"].as_str();
            let of_another = began >= self.since_iso.as_str()
                && matches!((creator, account), (Some(creator), Some(account)) if creator != account);
            if !here || of_another {
                return None;
            }
        }
        Some(Conversation { id, ours })
    }
}

/// The conversation files that a Codex process has open: this one, or if it is a launcher, what it
/// started. Not those of an agent that a Codex with a conversation has started in turn.
fn open_rollouts(pid: u32) -> Vec<String> {
    let parents = parents();
    let mut level = vec![pid];
    for _ in 0..3 {
        let mut open: Vec<String> = open_files(&level)
            .iter()
            .filter_map(|file| Path::new(file).file_name()?.to_str())
            .filter(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
            .map(str::to_string)
            .collect();
        if !open.is_empty() {
            open.sort();
            open.dedup();
            return open;
        }
        let children = parents.iter().filter(|(_, parent)| level.contains(parent));
        level = children.map(|(child, _)| *child).collect();
        if level.is_empty() {
            break;
        }
    }
    Vec::new()
}

/// Every process with its parent.
#[cfg(target_os = "linux")]
fn parents() -> Vec<(u32, u32)> {
    let entries = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    entries
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
            // `<pid> (<name>) <state> <parent> …`; the name may hold anything.
            let parent = stat.rsplit_once(')')?.1.split_whitespace().nth(1)?;
            Some((pid, parent.parse().ok()?))
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn open_files(pids: &[u32]) -> Vec<String> {
    let folders = pids.iter().map(|pid| format!("/proc/{pid}/fd"));
    folders
        .filter_map(|folder| std::fs::read_dir(folder).ok())
        .flat_map(|files| files.flatten())
        .filter_map(|file| std::fs::read_link(file.path()).ok())
        .map(|file| file.to_string_lossy().into_owned())
        .collect()
}

#[cfg(target_os = "macos")]
fn parents() -> Vec<(u32, u32)> {
    let said = said_by("/bin/ps", &["-Axo", "pid=,ppid="]);
    let pairs = said.lines().filter_map(|line| {
        let mut words = line.split_whitespace().map(|word| word.parse().ok());
        Some((words.next()??, words.next()??))
    });
    pairs.collect()
}

#[cfg(target_os = "macos")]
fn open_files(pids: &[u32]) -> Vec<String> {
    let pids: Vec<String> = pids.iter().map(u32::to_string).collect();
    let said = said_by("/usr/sbin/lsof", &["-nPw", "-Fn", "-p", &pids.join(",")]);
    let names = said.lines().filter_map(|line| line.strip_prefix('n'));
    names.map(str::to_string).collect()
}

#[cfg(target_os = "macos")]
fn said_by(program: &str, args: &[&str]) -> String {
    let output = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output();
    output.map_or_else(
        |_| String::new(),
        |output| String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

/// Not known elsewhere, so there only a conversation that was named is taken for this run's.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn parents() -> Vec<(u32, u32)> {
    Vec::new()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn open_files(_: &[u32]) -> Vec<String> {
    Vec::new()
}

fn tail(file: &Path) -> Option<String> {
    let mut file = std::fs::File::open(file).ok()?;
    let length = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(TAIL)))
        .ok()?;
    let mut bytes = Vec::new();
    file.take(TAIL).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Whether anything was added to the conversation since then.
fn said_since(end: &str, since: &str) -> bool {
    end.lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .any(|line| line["timestamp"].as_str().is_some_and(|at| at >= since))
}

/// What the agent said, if the last answer of the conversation is that the account is used up.
/// Told by the fields the agents write, not by the words.
fn limit_at_the_end(provider: &str, end: &str, since: &str) -> Option<String> {
    let lines = end.lines().rev();
    let last = lines
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|line| match provider {
            "claude" => line["type"] == "assistant" && line["isSidechain"] != true,
            _ => line["type"] == "event_msg" && line["payload"]["type"] == "task_complete",
        })?;
    // A conversation that was only opened again keeps its old end.
    if last["timestamp"].as_str()? < since {
        return None;
    }
    let said = if provider == "claude" {
        // A request that was only turned away for the moment has neither.
        let limit = last["isApiErrorMessage"] == true
            && last["error"] == "rate_limit"
            && (last["apiError"] == "usage_limit_reached"
                || last["quotaLimits"]["status"] == "rejected");
        limit.then(|| last["message"]["content"][0]["text"].as_str())?
    } else {
        let error = &last["payload"]["error"];
        (error["codex_error_info"] == "usage_limit_exceeded").then(|| error["message"].as_str())?
    };
    let said: String = said
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(160)
        .collect();
    Some(match said.trim() {
        "" => "it has reached its usage limit".to_string(),
        said => said.to_string(),
    })
}

/// Options with one value, with any number of values, and with none, that a conversation is opened
/// again with; and those that made sense only for the first start.
struct Options {
    valued: &'static [&'static str],
    several: &'static [&'static str],
    plain: &'static [&'static str],
    dropped: &'static [&'static str],
}

const CLAUDE: Options = Options {
    valued: &[
        "--model",
        "--fallback-model",
        "--permission-mode",
        "--effort",
        "--settings",
        "--setting-sources",
        "--agent",
        "--agents",
        "--system-prompt",
        "--system-prompt-file",
        "--append-system-prompt",
        "--append-system-prompt-file",
        "--permission-prompt-tool",
        "--plugin-dir",
    ],
    several: &[
        "--allowedTools",
        "--allowed-tools",
        "--disallowedTools",
        "--disallowed-tools",
        "--tools",
        "--add-dir",
        "--mcp-config",
        "--betas",
    ],
    plain: &[
        "--dangerously-skip-permissions",
        "--allow-dangerously-skip-permissions",
        "--strict-mcp-config",
        "--disable-slash-commands",
        "--verbose",
        "--ide",
        "--chrome",
        "--no-chrome",
    ],
    dropped: &[
        "-c",
        "--continue",
        "-r",
        "--resume",
        "--session-id",
        "--fork-session",
        "-n",
        "--name",
        "-p",
        "--print",
    ],
};

const CODEX: Options = Options {
    valued: &[
        "-m",
        "--model",
        "-p",
        "--profile",
        "-s",
        "--sandbox",
        "-a",
        "--ask-for-approval",
        "-c",
        "--config",
        "-C",
        "--cd",
        "--add-dir",
        "--enable",
        "--disable",
        "--local-provider",
    ],
    several: &[],
    plain: &[
        "--yolo",
        "--dangerously-bypass-approvals-and-sandbox",
        "--dangerously-bypass-hook-trust",
        "--full-auto",
        "--search",
        "--oss",
        "--no-daemon",
        "--no-alt-screen",
    ],
    dropped: &["--last", "--all"],
};

/// The arguments that open a conversation again as it was started, and the options that are left
/// out because aas does not know them.
fn again(provider: &str, id: &str, forward: &[String]) -> (Vec<String>, Vec<String>) {
    let (open, known) = match provider {
        "claude" => ("--resume", &CLAUDE),
        _ => ("resume", &CODEX),
    };
    let mut args = vec![open.to_string(), id.to_string()];
    let mut left_out = Vec::new();
    let mut words = forward
        .iter()
        .take_while(|word| *word != "--")
        .cloned()
        .peekable();
    while let Some(word) = words.next() {
        let option = word.split('=').next().unwrap_or(&word).to_string();
        let option = option.as_str();
        let has_value = option != word;
        if known.plain.contains(&word.as_str())
            || (has_value && (known.valued.contains(&option) || known.several.contains(&option)))
        {
            args.push(word);
        } else if known.valued.contains(&option) {
            args.push(word);
            args.extend(words.next());
        } else if known.several.contains(&option) {
            args.push(word);
            while let Some(value) = words.next_if(|value| !value.starts_with('-')) {
                args.push(value);
            }
        } else if word.starts_with('-') && !known.dropped.contains(&option) {
            left_out.push(option.to_string());
        }
    }
    (args, left_out)
}

/// Whether a person sits in front of what this starts: not for a run that prints an answer and ends,
/// nor for another command of the agent, such as `mcp` or `logout`.
fn opens_a_conversation(agent: &str, args: &[String]) -> bool {
    if prints(agent, args) {
        return false;
    }
    match command(agent, args) {
        Command::None => true,
        Command::Named(word) => matches!(word, "resume" | "fork"),
        Command::Tells => false,
    }
}

/// `claude -p`, also with `-c` in one word.
fn prints(agent: &str, args: &[String]) -> bool {
    let mut own = args.iter().take_while(|word| *word != "--");
    agent == "claude"
        && own.any(|word| {
            let short = word.strip_prefix('-').unwrap_or_default();
            word == "--print" || (short.contains('p') && short.chars().all(|c| "pcr".contains(c)))
        })
}

/// Whether what this starts gives an answer to a script and ends. What follows `-p` is a prompt,
/// even if it is called like a command.
pub(crate) fn only_answers(agent: &str, args: &[String]) -> bool {
    if prints(agent, args) {
        return !matches!(command(agent, args), Command::Tells);
    }
    uses_quota(agent, args)
        && (!opens_a_conversation(agent, args) || !std::io::stdout().is_terminal())
}

/// Whether the agent would use quota at once or in a conversation, unlike `mcp list` or `--version`.
fn uses_quota(agent: &str, args: &[String]) -> bool {
    match command(agent, args) {
        Command::None => true,
        Command::Named(word) => matches!(word, "resume" | "fork" | "exec" | "e" | "review"),
        Command::Tells => false,
    }
}

/// The agent's own command among its arguments.
enum Command<'a> {
    /// It starts as it does by itself, with a prompt or without.
    None,
    Named(&'a str),
    /// It only says something about itself.
    Tells,
}

fn command<'a>(agent: &str, args: &'a [String]) -> Command<'a> {
    let known = if agent == "claude" { &CLAUDE } else { &CODEX };
    let mut words = args.iter().take_while(|word| *word != "--").peekable();
    let mut first = true;
    let mut found = Command::None;
    while let Some(word) = words.next() {
        let word = word.as_str();
        match word {
            "-h" | "--help" | "-V" | "--version" => return Command::Tells,
            "-v" if agent == "claude" => return Command::Tells,
            _ => {}
        }
        // What belongs to an option is not a command, whatever it is called.
        if known.valued.contains(&word) {
            words.next();
        } else if known.several.contains(&word) {
            while words.next_if(|value| !value.starts_with('-')).is_some() {}
        } else if !word.starts_with('-')
            && std::mem::take(&mut first)
            && crate::names::agent_commands(agent).contains(&word)
        {
            found = Command::Named(word);
        }
    }
    found
}

/// The agent that `aas exec <provider> <rest>` runs, and its arguments: the first word may name
/// another one than the account's own.
fn agent_of(provider: &str, rest: &[String]) -> (String, Vec<String>) {
    let (agent, args) = split_agent(provider, rest);
    // A wrong option of aas is reported by the start.
    let args = read(provider, &agent, args).unwrap_or_else(|_| args.to_vec());
    (agent, args)
}

/// The agent's arguments as the start itself reads them: aas's own options are none of them.
fn read(provider: &str, agent: &str, args: &[String]) -> anyhow::Result<Vec<String>> {
    Ok(super::parse_exec_args(args, agent != provider, None)?.forward_args)
}

fn split_agent<'a>(provider: &str, rest: &'a [String]) -> (String, &'a [String]) {
    let other = rest
        .first()
        .and_then(|word| aas_core::naming::normalize_provider(word));
    let args = &rest[usize::from(other.is_some())..];
    (other.unwrap_or_else(|| provider.to_string()), args)
}

/// Whether the agent is asked to open a conversation that is there already.
pub(crate) fn resumes(provider: &str, rest: &[String]) -> bool {
    let (agent, args) = agent_of(provider, rest);
    if agent == "codex" {
        // Also after `exec` and its options. A prompt of just this word is taken for it too, which
        // at worst asks for an account's name.
        return args.iter().any(|word| word == "resume" || word == "fork");
    }
    args.iter().take_while(|word| *word != "--").any(|word| {
        // `-pc` is `-p -c`, and `-r<id>` names the conversation.
        let short = word.strip_prefix('-').filter(|rest| !rest.starts_with('-'));
        short.is_some_and(|short| {
            short.starts_with('r')
                || (short.contains(['c', 'r']) && short.chars().all(|c| "pcrv".contains(c)))
        }) || ["--continue", "--resume", "--from-pr", "--session"]
            .iter()
            .any(|option| word.split('=').next() == Some(option))
    })
}

/// Whether the account's conversations are the ones that others see as well.
pub(crate) fn shares_conversations(account: &AccountRecord) -> bool {
    let share = account.share.as_ref();
    share.is_none_or(|parts| parts.iter().any(|part| part == "sessions"))
}

/// The account that goes on.
#[derive(Clone)]
struct Next {
    account: AccountRecord,
    summary: String,
    /// It is of another owner, and no account of the same one has quota left.
    crosses: bool,
}

/// The best account with quota that may run in this folder and sees the conversation. One of another
/// owner (`aas owner`) only if the same owner has none. What has `least` percent or less left of a
/// window does not count.
async fn next(
    store: &AccountStore,
    from: &AccountRecord,
    least: f64,
) -> anyhow::Result<Option<Next>> {
    use crate::here::Scope;
    let mut spent = SPENT.lock().map(|spent| spent.clone()).unwrap_or_default();
    spent.push(from.name.clone());
    for scope in [Scope::From(from), Scope::AnyOwner] {
        let ranked = tokio::time::timeout(
            super::PICK_TIMEOUT,
            crate::candidates::rank(
                store,
                Some(&from.provider),
                &spent,
                aas_providers::UsageCacheMode::PreferCache,
                Some(scope),
            ),
        )
        .await??;
        let enough = |c: &&crate::candidates::Candidate| c.eligible && !c.has_only(least);
        for candidate in ranked.iter().filter(enough) {
            let Some(account) = store.get(&candidate.provider, &candidate.name)? else {
                continue;
            };
            if account.endpoint() == from.endpoint()
                && shares_conversations(&account)
                && super::can_run(store, &account).await
            {
                return Ok(Some(Next {
                    crosses: !account.has_owner_of(from),
                    account,
                    summary: crate::exec::pick_summary(candidate, None),
                }));
            }
        }
        if !ranked
            .iter()
            .any(|candidate| candidate.reason == "other_owner")
        {
            break;
        }
    }
    Ok(None)
}

/// Said before the next account is, if it is someone else's.
fn say_crossing(next: &Next, from: &AccountRecord) {
    if next.crosses {
        eprintln!(
            "     No other {} account {} is known to have quota left. {} is {}.",
            from.provider,
            whose(from.owner()),
            next.account.name,
            whose(next.account.owner())
        );
    }
}

/// Whose login the next account is, where the two are signed in with different emails: a conversation of a company may be about to go to a personal account.
fn say_logins(store: &AccountStore, to: &AccountRecord, from: &AccountRecord) {
    let (Some(new), Some(old)) = (&to.email, &from.email) else {
        return;
    };
    let said = to.said_owner().is_some() || from.said_owner().is_some();
    let named = to.owner().is_some() && from.owner().is_some();
    if said || named || new.eq_ignore_ascii_case(old) {
        return;
    }
    eprintln!(
        "     {} is signed in as {new}, {} as {old}.",
        to.name, from.name
    );
    let domain = |email: &str| email.rsplit('@').next().unwrap_or(email).to_lowercase();
    // Not to one who said that domains do not matter.
    if domain(new) != domain(old) && to.has_owner_of(from) && !store.together() {
        eprintln!(
            "     If {} belongs to a company or client, say so once and aas keeps to its accounts:  aas owner {} <whose>",
            from.name,
            shell_arg(&from.name)
        );
    }
}

/// After the agent closed: the account and arguments to start next, if the person says so.
pub async fn offer(
    watch: &Watch,
    store: &AccountStore,
    from: &AccountRecord,
    options: &[&str],
    forward: &[String],
) -> anyhow::Result<Option<(String, Vec<String>)>> {
    let Some(stopped) = watch.stopped() else {
        return Ok(None);
    };
    // Whose it is may have been said while the agent ran, and it may have been removed.
    let from = &match store.get(&from.provider, &from.name)? {
        Some(now) => now,
        None if from.owner().is_none()
            && store
                .list(Some(&from.provider))?
                .iter()
                .all(|a| a.owner().is_none()) =>
        {
            from.clone()
        }
        None => {
            eprintln!(
                "aas: {0}/{1}: {2}\n     {1} is no longer stored under that name, so aas cannot tell whose this \
                 conversation is and offers no other account.",
                from.provider, from.name, stopped.why
            );
            return Ok(None);
        }
    };
    let provider = &from.provider;
    if stopped.id.is_none() {
        // It may be the other one that ran out, so nothing is concluded about this account.
        let open = if provider == "claude" {
            "--resume"
        } else {
            "resume"
        };
        eprintln!(
            "aas: a conversation of this folder ended at a usage limit, but aas cannot tell whether \
             it was this one."
        );
        let accounts = store.list(Some(provider))?;
        let to = if accounts.iter().all(|account| account.owner().is_none()) {
            provider.clone()
        } else {
            // By the provider's name another owner's account could be picked.
            let Some(next) = next(store, from, 0.0).await.unwrap_or_default() else {
                return Ok(None);
            };
            say_crossing(&next, from);
            shell_arg(&next.account.name)
        };
        eprintln!(
            "     To choose one from a list and go on with another account:  aas exec {to} -- {open}"
        );
        return Ok(None);
    }
    // What was measured before is no longer true.
    aas_core::usage_cache::clear(&format!("{provider}/{}", from.name));
    if let Ok(mut spent) = SPENT.lock() {
        spent.push(from.name.clone());
    }
    if store.list(Some(provider))?.len() < 2 {
        return Ok(None);
    }
    eprintln!("aas: {provider}/{}: {}", from.name, stopped.why);
    if !shares_conversations(from) {
        eprintln!(
            "     Its conversations are its own, so no other account can go on with this one."
        );
        return Ok(None);
    }
    let place = crate::here::Place::by_folder(store, provider)?;
    let of = place.folder().map(|folder| format!(" for {folder}"));
    let of = of.unwrap_or_default();
    let Some(next) = next(store, from, 0.0).await.unwrap_or_default() else {
        eprintln!(
            "     No other {provider} account{of} is known to have quota left (see: aas usage)."
        );
        let mut aside = Vec::new();
        for account in store.list(Some(provider))? {
            // In a folder kept to its accounts, another one does not run by its name either.
            if account.name == from.name || place.is_limited() {
                continue;
            }
            if account.hidden {
                aside.push(format!("{} (hidden)", account.name));
            } else if place.leaves_out(&account.name) == Some("kept_for_another_folder") {
                aside.push(format!("{} (kept for another folder)", account.name));
            }
        }
        if !aside.is_empty() {
            eprintln!(
                "     Not offered, but run by name: {}. They may have some.",
                aside.join(", ")
            );
        }
        return Ok(None);
    };
    say_crossing(&next, from);
    let (to, summary) = (&next.account, &next.summary);
    let id = stopped.id.unwrap_or_default();
    let (args, left_out) = again(provider, &id, forward);
    let mut rest: Vec<String> = options.iter().map(|option| option.to_string()).collect();
    rest.push("--".to_string());
    rest.extend(args);
    let words: Vec<String> = rest.iter().map(|word| shell_arg(word)).collect();
    let command = format!("aas exec {} {}", shell_arg(&to.name), words.join(" "));
    // The agents look for a conversation in the folder it was started in, and the command may be
    // typed later, from another one.
    let folder = std::env::current_dir()
        .map(|dir| format!(", in {}", crate::here::shown(&dir)))
        .unwrap_or_default();
    if !left_out.is_empty() {
        eprintln!("     Not carried over: {}", left_out.join(" "));
    }
    let can_ask = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    // In a folder that is kept to its accounts the choice was made; elsewhere the next account may
    // be of another employer or client, and the conversation goes to it.
    let chosen = place.is_limited() && place.names(&from.name);
    if !can_ask || !opens_a_conversation(provider, forward) {
        eprintln!("     Next{of}: {summary}");
        if !chosen {
            say_logins(store, to, from);
        }
        eprintln!("     To go on with this conversation there{folder}:  {command}");
        if prints(provider, forward) {
            eprintln!(
                "     That opens it in the terminal. For an answer only, as before, add:  -p <prompt>"
            );
            // A script cannot be asked; it can name the next account beforehand. Where the folder
            // refuses this one, that would not start.
            if !place.is_limited() || place.names(&from.name) {
                let options: String = options.iter().map(|o| format!(" {o}")).collect();
                eprintln!(
                    "     For a script that goes on by itself:  aas exec {} --fallback {}{options} -- <arguments>",
                    shell_arg(&from.name),
                    shell_arg(&to.name)
                );
            }
        }
        return Ok(None);
    }
    eprintln!("     Next{of}: {summary}");
    if !chosen {
        say_logins(store, to, from);
    }
    let decided = left_out.is_empty() && !next.crosses && enter_is_yes(&place, from);
    let question = if decided {
        format!("     Go on with this conversation on {}?", to.name)
    } else if next.crosses {
        format!(
            "     Send this conversation, which is {}, to {} {}?",
            whose(from.owner()),
            to.name,
            whose(to.owner())
        )
    } else {
        format!(
            "     Go on with this conversation on {} instead of {}? It is then sent with that login.",
            to.name, from.name
        )
    };
    if yes(question, decided).await? {
        return Ok(Some((to.name.clone(), rest)));
    }
    eprintln!("     Later{folder}:  {command}");
    Ok(None)
}

/// Ask in the terminal. The agent had Ctrl-C for itself; here it stops aas.
async fn yes(question: String, default: bool) -> anyhow::Result<bool> {
    let answer = answer_to(move || crate::ui::ask_or(&question, default)).await?;
    Ok(answer == Some(true))
}

async fn answer_to<T: Send + 'static>(
    ask: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let asked = tokio::task::spawn_blocking(move || {
        forget_typed();
        ask()
    });
    tokio::select! {
        answer = asked => Ok(answer??),
        _ = tokio::signal::ctrl_c() => {
            eprintln!();
            std::process::exit(130);
        }
    }
}

/// With `--fallback` the next account is named already.
fn names_a_fallback(rest: &[String]) -> bool {
    let own = rest.iter().take_while(|word| *word != "--");
    { own }.any(|word| word == "--fallback" || word.starts_with("--fallback="))
}

/// Whether a person can be asked to start on another account than this one.
pub fn can_ask_at_start(
    store: &AccountStore,
    from: &AccountRecord,
    rest: &[String],
) -> anyhow::Result<bool> {
    let provider = &from.provider;
    let can_ask = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let (agent, args) = agent_of(provider, rest);
    Ok(can_ask
        && opens_a_conversation(&agent, &args)
        && !names_a_fallback(rest)
        // What it was asked to open would not be there.
        && shares_conversations(from)
        && store.list(Some(provider))?.len() > 1)
}

/// Whether the person typed this command, and no script did: a shell that takes commands from a
/// person gives each of them a process group and the terminal, a script keeps its own for all. A
/// command that has a terminal to itself, as with `tmux new-session -d` or `script`, has no shell.
#[cfg(unix)]
fn is_typed() -> bool {
    // SAFETY: these only read numbers of this process and of its input.
    std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && unsafe {
            let group = libc::getpgrp();
            group == libc::getpid()
                && group != libc::getsid(0)
                && group == libc::tcgetpgrp(libc::STDIN_FILENO)
        }
}

#[cfg(not(unix))]
fn is_typed() -> bool {
    false
}

/// Do not start on an account that has nothing left where another owner's has, and nobody can be
/// asked: the agent would only fail. A person who typed `claude -p` can say once whether email
/// domains matter; the account they take is returned. With hardly anything left it would fail on the way, so that
/// waits for the person's word too, once, if only email domains tell the two apart.
pub async fn refuse_spent(
    store: &AccountStore,
    from: &AccountRecord,
    (window, left): (&str, f64),
    always: &str,
    rest: &[String],
    aside: &mut Option<String>,
) -> anyhow::Result<Option<AccountRecord>> {
    let (agent, args) = split_agent(&from.provider, rest);
    let Ok(args) = read(&from.provider, &agent, args) else {
        return Ok(None);
    };
    if names_a_fallback(rest) || !uses_quota(&agent, &args) {
        return Ok(None);
    }
    let spent = left <= 0.0;
    // Only its conversations keep a person at a terminal from being asked: they see the warning.
    let sees = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let opens = opens_a_conversation(&agent, &args);
    if !spent && sees && opens {
        return Ok(None);
    }
    let Ok(Some(next)) = next(store, from, if spent { 0.0 } else { 10.0 }).await else {
        return Ok(None);
    };
    let undecided = is_undecided(store, from, &next.account);
    if !next.crosses || !(spent || undecided) {
        return Ok(None);
    }
    if undecided && !opens && is_typed() {
        // The question says what the other is.
        *aside = None;
        // What types for a person, such as `tmux send-keys`, looks the same, and may not answer.
        match settle(store, from, next.clone(), (window, left), rest, true).await {
            Err(error)
                if { error.downcast_ref::<std::io::Error>() }
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut) =>
            {
                eprintln!("\n     No answer.");
            }
            answer => return answer,
        }
    } else if spent {
        say_aside(aside);
    }
    // As it was typed, with aas's own options. What is too long to read is left out so that the shell
    // stops at it.
    let one_line = |word: &String| {
        if !word.contains(['\n', '\r']) {
            return shell_arg(word);
        }
        let word = word.replace('\\', r"\\").replace('\'', r"\'");
        format!("$'{}'", word.replace('\n', r"\n").replace('\r', r"\r"))
    };
    let typed: String = rest
        .iter()
        .map(|word| format!(" {}", one_line(word)))
        .collect();
    // For a script it is whole, as nobody there has the arguments at hand.
    let most = if std::io::stderr().is_terminal() {
        100
    } else {
        4000
    };
    let same = if typed.chars().count() > most || (cfg!(windows) && typed.contains("$'")) {
        " <the same arguments>".to_string()
    } else {
        typed
    };
    let settle = if !undecided {
        format!(
            "Pick among them all:\n    aas exec {} --anyway{same}{always}",
            from.provider
        )
    } else if spent {
        // Kept apart, scripts would wait for the reset all the same.
        "To let scripts always start on the one with most quota, whatever its email domain:  aas owner --together".to_string()
    } else {
        format!(
            "To let scripts start by themselves:  aas owner --by-email (on {} until it is used up)\n    \
             or  aas owner --together (on the one with most quota, whatever its email domain)",
            from.name
        )
    };
    anyhow::bail!(
        "{}/{}, {}, has {} left of its {window}. Nothing was started.\n  \
         Run {}, {}:\n    \
         aas exec {}{same}\n  \
         {settle}",
        from.provider,
        from.name,
        whose(from.owner()),
        if spent {
            "nothing".to_string()
        } else {
            format!("only {left:.0}%")
        },
        next.summary,
        whose(next.account.owner()),
        shell_arg(&next.account.name),
    )
}

/// The account that `offer_at_start` would name beside this one at a start in a terminal, found as
/// `offer_at_start` does; `spent` if this one has nothing left at all. The last says whether it asks:
/// not for one that keeps its conversations to itself, which without a terminal does not start either.
pub(crate) async fn asked_about(
    store: &AccountStore,
    from: &AccountRecord,
    spent: bool,
) -> anyhow::Result<Option<(AccountRecord, String, bool)>> {
    if store.said_together().is_some()
        || crate::here::Place::by_folder(store, &from.provider)?.is_limited()
    {
        return Ok(None);
    }
    // The table is there already; it is not worth a long wait for the network.
    let limit = std::time::Duration::from_secs(3);
    let next = next(store, from, if spent { 0.0 } else { 10.0 });
    let next = tokio::time::timeout(limit, next).await;
    let next = next.unwrap_or(Ok(None)).unwrap_or_default();
    Ok(next
        .filter(|next| next.crosses && is_undecided(store, from, &next.account))
        .map(|next| (next.account, next.summary, shares_conversations(from))))
}

/// What was found while picking, unless a question has said it.
pub(crate) fn say_aside(aside: &mut Option<String>) {
    if let Some(warning) = aside.take() {
        eprintln!("{warning}");
    }
}

/// Before the agent starts on an account that has nothing left, or hardly anything where the others
/// are of another owner: the next one, if the person takes it. Nothing is said if there is nobody to ask or no other account.
/// `aside` is what was found while picking; `None` if the person named the account.
pub async fn offer_at_start(
    store: &AccountStore,
    from: &AccountRecord,
    (window, left): (&str, f64),
    rest: &[String],
    aside: Option<&mut Option<String>>,
) -> anyhow::Result<Option<AccountRecord>> {
    // How aas picks changes nothing for an account that was named.
    let picked = aside.is_some();
    let mut nothing = None;
    let aside = aside.unwrap_or(&mut nothing);
    if !can_ask_at_start(store, from, rest)? {
        return Ok(None);
    }
    let provider = &from.provider;
    if left <= 0.0 {
        if let Ok(mut spent) = SPENT.lock() {
            spent.push(from.name.clone());
        }
    }
    let Some(next) = next(store, from, if left > 0.0 { 10.0 } else { 0.0 })
        .await
        .unwrap_or_default()
    else {
        return Ok(None);
    };
    let place = crate::here::Place::by_folder(store, provider)?;
    if left > 0.0 {
        // It was the best of its owner, so only another owner's with more is worth a question.
        if !next.crosses {
            return Ok(None);
        }
        // Kept apart by the person's own word: what is left is used first.
        if by_domain_only(from, &next.account) && store.said_together() == Some(false) {
            return Ok(None);
        }
    }
    if picked && next.crosses && !place.is_limited() && is_undecided(store, from, &next.account) {
        // The question says what the other is.
        *aside = None;
        return settle(store, from, next, (window, left), rest, false).await;
    }
    say_aside(aside);
    if left > 0.0 {
        eprintln!(
            "aas: {provider}/{} has only {left:.0}% left of its {window}",
            from.name
        );
    } else {
        eprintln!(
            "aas: {provider}/{} has nothing left of its {window}",
            from.name
        );
    }
    if left > 0.0 {
        eprintln!(
            "     No other {provider} account {} is known to have more than 10% left. {} is {}.",
            whose(from.owner()),
            next.account.name,
            whose(next.account.owner())
        );
    } else {
        say_crossing(&next, from);
    }
    let to = next.account;
    eprintln!("     Next: {}", next.summary);
    if !(place.is_limited() && place.names(&from.name)) {
        say_logins(store, &to, from);
    }
    let of = if next.crosses {
        format!(" {}", whose(to.owner()))
    } else {
        String::new()
    };
    let question = format!("     Start on {}{of} instead of {}?", to.name, from.name);
    if !yes(question, !next.crosses && enter_is_yes(&place, from)).await? {
        return Ok(None);
    }
    // The default one is asked about at every start; the other becomes it only if the person says so.
    let default = store.get_active(provider)?.as_ref() == Some(&from.name);
    if default && !next.crosses && !place.is_limited() {
        eprintln!(
            "     To start on {} without being asked, in every terminal:  aas switch {}",
            to.name,
            shell_arg(&to.name)
        );
    }
    Ok(Some(to))
}

/// Nobody said whose these two are; only the domains of their emails tell them apart.
fn by_domain_only(from: &AccountRecord, to: &AccountRecord) -> bool {
    from.said_owner().is_none() && to.said_owner().is_none()
}

/// The same, and the person has not said whether that is right.
pub(crate) fn is_undecided(store: &AccountStore, from: &AccountRecord, to: &AccountRecord) -> bool {
    // A folder that was given to one owner has said it for itself, and no answer changes that.
    let in_folder = || {
        let place = crate::here::Place::by_folder(store, &from.provider);
        place.is_ok_and(|place| place.of_folder().is_some())
    };
    by_domain_only(from, to) && store.said_together().is_none() && !in_folder()
}

/// When keeping email domains apart costs something, the person can say once whether it is right for
/// these accounts, instead of being asked at every start. A yes is for this start; Enter is nothing.
async fn settle(
    store: &AccountStore,
    from: &AccountRecord,
    next: Next,
    (window, left): (&str, f64),
    rest: &[String],
    may_be_alone: bool,
) -> anyhow::Result<Option<AccountRecord>> {
    let to = next.account;
    let has = if left > 0.0 {
        format!("only {left:.0}%")
    } else {
        "nothing".to_string()
    };
    eprintln!(
        "aas: {}/{}, {}, has {has} left of its {window}\n     More left: {}, {}",
        from.provider,
        from.name,
        whose(from.owner()),
        next.summary,
        whose(to.owner())
    );
    if resumes(&from.provider, rest) {
        eprintln!(
            "     With y or a the conversation you go on with goes to {} too.",
            to.name
        );
    }
    // What else a yes changes: it is not only about this agent and this folder.
    let accounts = store.list(None)?;
    let mut also: Vec<String> = Vec::new();
    for other in aas_providers::all_providers() {
        let mut of = accounts.clone();
        of.retain(|a| a.provider == other.id() && a.provider != from.provider && !a.hidden);
        if !crate::setup::apart_by_email(&of).is_empty() {
            also.push(other.id().to_string());
        }
    }
    let also = match also.is_empty() {
        true => String::new(),
        false => format!(" (also for {})", also.join(", ")),
    };
    let said = accounts.iter().any(|a| a.said_owner().is_some());
    let any = if said { "any you gave no owner" } else { "any" };
    eprintln!(
        "     Start on {} instead?\n       \
         y  yes, this once\n       \
         a  always: from now on pick {any} by its quota, whatever its email domain{also}\n       \
         n  no: start on {from}, and from now on keep to its domain while that has quota\n       \
         Enter alone starts on {from} this once",
        to.name,
        from = from.name
    );
    crate::setup::told();
    let before = store.said_together();
    let answer = answer_to(move || crate::ui::decide("    ", may_be_alone)).await?;
    let starts = matches!(answer, Some(Decision::Once | Decision::Always));
    let kept = matches!(answer, Some(Decision::Always | Decision::Never));
    if !(kept && crate::setup::is_answered_meanwhile(store, before)) {
        match answer {
            Some(Decision::Always) => crate::here::set_together(store, true)?,
            Some(Decision::Never) => {
                store.set_together(false)?;
                eprintln!("     Kept: aas goes to another email domain only after your yes. Back: aas owner --together");
            }
            Some(Decision::Once) => {
                eprintln!("     This once. To settle it, also for scripts:  aas setup")
            }
            None => eprintln!(
                "     Not decided, so {} starts and this is asked again. To settle it, also for scripts:  aas setup",
                from.name
            ),
        }
    }
    Ok(starts.then_some(to))
}

/// In a folder that is kept to its accounts the choice was made, unless this run is outside its rule
/// by `--anyway`. On Windows an Enter typed for the agent may still be waiting to be read.
fn enter_is_yes(place: &crate::here::Place, from: &AccountRecord) -> bool {
    place.is_limited() && place.names(&from.name) && !cfg!(windows)
}

/// What was typed for the agent is not an answer.
pub(crate) fn forget_typed() {
    #[cfg(unix)]
    // SAFETY: only drops what is unread of the terminal that is this process's input.
    unsafe {
        libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_value_is_not_taken_for_a_command() {
        let opens = |agent: &str, line: &str| {
            let words: Vec<String> = line.split(' ').map(str::to_string).collect();
            opens_a_conversation(agent, &words)
        };
        for line in [
            "--profile review",
            "-C mcp hello",
            "resume --last",
            "-p review",
        ] {
            assert!(opens("codex", line), "{line}");
        }
        for line in [
            "--agent mcp",
            "--allowedTools mcp Bash --verbose",
            "fix mcp",
        ] {
            assert!(opens("claude", line), "{line}");
        }
        for line in ["-m x logout", "logout", "--version", "review"] {
            assert!(!opens("codex", line), "{line}");
        }
        for line in ["--model opus mcp list", "hello -p", "--version"] {
            assert!(!opens("claude", line), "{line}");
        }
    }

    const SINCE: &str = "2026-12-29T10:00:00.000Z";

    fn claude(at: &str, error: Option<&str>) -> String {
        let mut line = json!({"type":"assistant","isSidechain":false,"timestamp":at,
            "message":{"content":[{"type":"text","text":"You've hit your weekly limit\u{1b}[2J"}]}});
        if let Some(error) = error {
            line["isApiErrorMessage"] = json!(true);
            line["error"] = json!(error);
            line["apiErrorStatus"] = json!(429);
            line["quotaLimits"] = json!({"status":"rejected"});
        }
        line.to_string()
    }

    #[test]
    fn a_limit_counts_only_as_the_last_answer_of_this_run() {
        let ended = |lines: &[String]| limit_at_the_end("claude", &lines.join("\n"), SINCE);
        let limit = claude("2026-12-29T10:05:00.000Z", Some("rate_limit"));
        let answer = claude("2026-12-29T10:06:00.000Z", None);
        let other = json!({"type":"last-prompt"}).to_string();
        let said = ended(&[answer.clone(), limit.clone(), other]).unwrap();
        assert!(said.starts_with("You've hit your weekly limit"), "{said}");
        assert!(!said.contains('\u{1b}'), "{said}");
        // Words alone say nothing, nor does another error.
        assert!(ended(&[limit.clone(), answer]).is_none());
        assert!(ended(&[claude("2026-12-29T10:05:00.000Z", Some("server_error"))]).is_none());
        assert!(ended(&[claude("2026-12-28T10:05:00.000Z", Some("rate_limit"))]).is_none());
        // Turned away for the moment only.
        let mut moment: Value = serde_json::from_str(&limit).unwrap();
        moment["quotaLimits"] = Value::Null;
        assert!(ended(&[moment.to_string()]).is_none());
        moment["apiError"] = json!("usage_limit_reached");
        assert!(ended(&[moment.to_string()]).is_some());
        // Cut off in the middle of a line, as at the start of what is read.
        assert!(ended(&[limit[40..].to_string(), limit]).is_some());
        assert!(ended(&[]).is_none());
    }

    #[test]
    fn a_limit_of_codex_is_told_by_its_code() {
        let ended = |error: Value| {
            let line = json!({"type":"event_msg","timestamp":"2026-12-29T10:05:00.000Z",
                "payload":{"type":"task_complete","error":error}});
            limit_at_the_end("codex", &line.to_string(), SINCE)
        };
        let limit = json!({"message":"Used up","codex_error_info":"usage_limit_exceeded"});
        assert_eq!(ended(limit).as_deref(), Some("Used up"));
        let other = json!({"message":"usage limit","codex_error_info":"server_overloaded"});
        assert!(ended(other).is_none());
        assert!(ended(Value::Null).is_none());
    }

    #[test]
    fn a_conversation_opens_again_with_the_options_it_was_started_with() {
        let words = |line: &str| -> Vec<String> { line.split(' ').map(str::to_string).collect() };
        let (args, left_out) = again(
            "claude",
            "id",
            &words("--model opus --resume old --disallowedTools A B --new x --effort=high -- --model no"),
        );
        assert_eq!(
            args,
            words("--resume id --model opus --disallowedTools A B --effort=high")
        );
        assert_eq!(left_out, ["--new"]);
        let (args, left_out) = again("codex", "id", &words("resume --last --yolo -m gpt fix it"));
        assert_eq!(args, words("resume id --yolo -m gpt"));
        assert!(left_out.is_empty());
        for (agent, line, opens) in [
            ("claude", "-p hello", false),
            ("claude", "-- -p", true),
            ("claude", "--version", false),
            ("claude", "mcp list", false),
            ("claude", "--model opus fix", true),
            ("codex", "logout", false),
            ("codex", "--yolo exec hi", false),
            ("codex", "-p work resume --last", true),
        ] {
            assert_eq!(opens_a_conversation(agent, &words(line)), opens, "{line}");
        }
    }
}
