//! What to say about a name that is not a stored account: the account that was probably meant, and
//! the command that names it. Nothing here picks an account by itself.
use aas_core::naming::{normalize_provider, shell_arg};
use aas_core::store::AccountStore;
use aas_core::AccountRecord;

/// Changes that turn `a` into `b`, with two swapped letters counted as one.
pub(crate) fn distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.to_lowercase().chars().collect();
    let b: Vec<char> = b.to_lowercase().chars().collect();
    let mut rows = vec![(0..=b.len()).collect::<Vec<usize>>()];
    for i in 1..=a.len() {
        let mut row = vec![i];
        for j in 1..=b.len() {
            let same = a[i - 1] == b[j - 1];
            let mut best = (rows[i - 1][j] + 1)
                .min(row[j - 1] + 1)
                .min(rows[i - 1][j - 1] + usize::from(!same));
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(rows[i - 2][j - 2] + 1);
            }
            row.push(best);
        }
        rows.push(row);
    }
    rows[a.len()][b.len()]
}

/// The provider that `typed` is one change away from.
pub fn near_provider(typed: &str) -> Option<&'static str> {
    let providers = aas_providers::all_providers();
    let mut known = providers.iter().map(|provider| provider.id());
    known.find(|id| typed.len() > 2 && distance(typed, id) == 1)
}

/// The accounts `typed` probably stands for, likeliest first. `typed` may be `provider/name`, the
/// form aas prints, and `provider` is the one given next to it.
fn meant(
    store: &AccountStore,
    provider: Option<&str>,
    typed: &str,
) -> anyhow::Result<Vec<AccountRecord>> {
    let given = provider.and_then(normalize_provider);
    let (provider, typed) = split_id(typed);
    let provider = provider.or(given);
    let short = typed.to_lowercase();
    if short.is_empty() {
        return Ok(Vec::new());
    }
    let mut found: Vec<(usize, bool, AccountRecord)> = Vec::new();
    for account in store.list(None)? {
        let name = account.name.to_lowercase();
        let changes = distance(&short, &name);
        // `work` for `work.codex` and `work@codex` too.
        let longer = name
            .strip_prefix(&short)
            .is_some_and(|rest| rest.starts_with(['.', '@', '-', '_']));
        let rank = if changes <= (short.chars().count() / 3).max(1) && changes < short.len() {
            changes
        } else if longer {
            1
        } else {
            continue;
        };
        let other = provider.as_deref().is_some_and(|p| p != account.provider);
        found.push((rank, other, account));
    }
    found.sort_by(|a, b| (a.0, a.1, &a.2.name).cmp(&(b.0, b.1, &b.2.name)));
    // The very name, or that of the given provider, leaves nothing to guess.
    if found
        .first()
        .is_some_and(|(rank, other, _)| *rank == 0 && !other)
    {
        found.retain(|(rank, other, _)| *rank == 0 && !other);
    }
    // Of the provider that was given, if that has any.
    if found.iter().any(|(_, other, _)| !other) {
        found.retain(|(_, other, _)| !other);
    }
    found.truncate(3);
    Ok(found.into_iter().map(|(_, _, account)| account).collect())
}

/// Commands that name `accounts`, as `aas switch work`. `{}` in `command` is where the name goes,
/// the end if there is none.
fn commands(store: &AccountStore, command: &str, accounts: &[AccountRecord]) -> String {
    let command = |account: &AccountRecord| {
        let name = shell_arg(&account.name);
        if command.contains("{}") {
            format!("`{}`", command.replace("{}", &name))
        } else if command != "aas exec" && store.get_by_name(&account.name).is_err() {
            // One name under two providers needs the provider, which `exec` cannot take.
            format!("`{command} {} {name}`", account.provider)
        } else {
            format!("`{command} {name}`")
        }
    };
    accounts
        .iter()
        .map(command)
        .collect::<Vec<_>>()
        .join(" or ")
}

/// `command` for each account that `typed` could be meant as.
pub fn commands_for_near(
    store: &AccountStore,
    command: &str,
    typed: &str,
) -> anyhow::Result<Option<String>> {
    let accounts = meant(store, None, typed)?;
    Ok((!accounts.is_empty()).then(|| commands(store, command, &accounts)))
}

/// The error for an account that is not stored. `command` is what was run, as `aas switch`.
pub fn not_found(
    store: &AccountStore,
    command: &str,
    provider: Option<&str>,
    typed: &str,
) -> anyhow::Error {
    let id = match provider {
        Some(provider) => format!("{provider}/{typed}"),
        None => typed.to_string(),
    };
    // `switch work claude` for `switch claude work`.
    if let (Some(first), Some(second)) = (provider, normalize_provider(typed)) {
        if normalize_provider(first).is_none() {
            let accounts = match store.get(&second, first) {
                Ok(Some(account)) => vec![account],
                _ => meant(store, Some(&second), first).unwrap_or_default(),
            };
            if !accounts.is_empty() {
                return anyhow::anyhow!(
                    "Unknown provider: {first}. The provider comes before the name. Did you mean {}?",
                    commands(store, command, &accounts)
                );
            }
        }
    }
    let accounts = meant(store, provider, typed).unwrap_or_default();
    if accounts.is_empty() {
        // `exec codx`: a provider stands for an account there, and in `usage` and `list`.
        let takes_provider = ["aas exec", "aas usage", "aas list"].contains(&command);
        let providers = aas_providers::all_providers();
        let mut known = providers.iter().map(|p| p.id());
        let near = |id: &&str| distance(typed, id) == 1 && typed.len() > 2;
        if let Some(id) = known.find(near).filter(|_| takes_provider) {
            return anyhow::anyhow!(
                "Neither an account nor a provider: {typed}. Did you mean `{command} {id}`?"
            );
        }
        return anyhow::anyhow!("Account not found: {id}. See the stored ones with: aas list");
    }
    let named = store.get_by_name(typed).ok().flatten();
    let other =
        named.filter(|account| provider.is_some_and(|provider| provider != account.provider));
    let whose = other.map_or(String::new(), |account| {
        format!(" {typed} is a {} account.", account.provider)
    });
    anyhow::anyhow!(
        "Account not found: {id}.{whose} Did you mean {}? See the stored ones with: aas list",
        commands(store, command, &accounts)
    )
}

/// The commands of an agent's own CLI. A word that is none of these and stands where an account
/// name would is not passed on without `--`.
pub(crate) fn agent_commands(bin: &str) -> &'static [&'static str] {
    match bin {
        "claude" => &[
            "accept-program",
            "agents",
            "attach",
            "auth",
            "auto-mode",
            "config",
            "daemon",
            "doctor",
            "gateway",
            "help",
            "import",
            "install",
            "kill",
            "logs",
            "mcp",
            "migrate-installer",
            "plugin",
            "plugins",
            "purge",
            "rc",
            "remote-control",
            "respawn",
            "rm",
            "self-hosted-agent-proxy",
            "self-hosted-runner",
            "setup-token",
            "stop",
            "ultrareview",
            "update",
            "upgrade",
        ],
        "codex" => &[
            "a",
            "agents",
            "app",
            "app-server",
            "apply",
            "archive",
            "cloud",
            "cloud-tasks",
            "completion",
            "debug",
            "delete",
            "doctor",
            "e",
            "exec",
            "exec-server",
            "execpolicy",
            "features",
            "fork",
            "git-credential",
            "help",
            "login",
            "logout",
            "mcp",
            "mcp-server",
            "migrate-nfs-db",
            "migrate-rollouts",
            "plugin",
            "proto",
            "queue",
            "remote-control",
            "responses-api-proxy",
            "resume",
            "review",
            "sandbox",
            "tcp-tunnel",
            "unarchive",
            "update",
        ],
        "grok" => &[
            "agent",
            "completions",
            "dashboard",
            "export",
            "help",
            "import",
            "inspect",
            "login",
            "logout",
            "mcp",
            "memory",
            "models",
            "plugin",
            "sessions",
            "setup",
            "update",
            "version",
            "worktree",
            "wrap",
        ],
        "pi" => &[
            "auth",
            "config",
            "help",
            "install",
            "list",
            "mcp",
            "remove",
            "uninstall",
            "update",
        ],
        "agy" => &[
            "acp",
            "agent",
            "agents",
            "agentview",
            "changelog",
            "conversations",
            "help",
            "install",
            "login",
            "logout",
            "mcp",
            "mic-serve",
            "models",
            "plugin",
            "plugins",
            "remote-control",
            "server",
            "update",
            "usage",
        ],
        _ => &[],
    }
}

/// The provider and name of `provider/name`, the form aas prints, or just the name.
fn split_id(typed: &str) -> (Option<String>, &str) {
    if let Some((prefix, name)) = typed.split_once('/') {
        if let Some(provider) = normalize_provider(prefix) {
            return (Some(provider), name);
        }
    }
    (None, typed)
}

/// Whether `word` has the form of an account name rather than that of a prompt or a path.
fn like_a_name(word: &str) -> bool {
    let (_, word) = split_id(word);
    word.starts_with(char::is_alphanumeric)
        && word
            .chars()
            .all(|c| c.is_alphanumeric() || "@._-+".contains(c))
}

/// `--pik active` would go to the agent, and the run be on an account that was not asked for.
pub fn refuse_mistyped_option(rest: &[String]) -> anyhow::Result<()> {
    for arg in rest.iter().take_while(|arg| *arg != "--") {
        let typed = arg.split('=').next().unwrap_or(arg);
        let own = ["--pick", "--fallback", "--anyway"];
        let Some(meant) = own.iter().find(|own| distance(typed, own) == 1) else {
            continue;
        };
        anyhow::bail!(
            "{typed} is not an option of aas. Did you mean {meant}? Nothing was started. To pass \
             {typed} to the agent, put it after `--`."
        );
    }
    Ok(())
}

/// `aas exec claude work` names a provider, so aas picks the account and `work` would only be an
/// argument of the agent: the run would be under another account than the one asked for. Refuse
/// a `word` that is a stored account or could be meant as one.
pub fn refuse_account_as_argument(
    store: &AccountStore,
    target: &str,
    agent: &str,
    bin: &str,
    word: &str,
) -> anyhow::Result<()> {
    if agent_commands(bin).contains(&word) {
        return Ok(());
    }
    let provider = normalize_provider(target);
    let accounts = meant(store, provider.as_deref(), word)?;
    let (prefix, name) = split_id(word);
    let stored = accounts.iter().any(|account| {
        account.name == name && prefix.as_ref().is_none_or(|p| *p == account.provider)
    });
    // A name may have spaces, so a sentence can still be the name of an account, or nearly.
    let near =
        !accounts.is_empty() && !name.contains('/') && name.starts_with(char::is_alphanumeric);
    if !stored && !near && !like_a_name(word) {
        return Ok(());
    }
    let named = if agent == target {
        format!("aas exec {target}")
    } else {
        format!("aas exec {target} {agent}")
    };
    let pass_on = format!(
        "To pass it to {bin} instead: {named} -- {}",
        shell_arg(word)
    );
    let run = |account: &AccountRecord| {
        let name = shell_arg(&account.name);
        if normalize_provider(agent).as_deref() == Some(account.provider.as_str()) {
            format!("`aas exec {name}`")
        } else {
            format!("`aas exec {name} {agent}`")
        }
    };
    let runs = accounts.iter().map(run).collect::<Vec<_>>().join(" or ");
    if stored {
        anyhow::bail!(
            "{word} is an account, but `{named}` picks one by itself. Nothing was started. Run it with {runs}. {pass_on}"
        );
    }
    if !accounts.is_empty() {
        anyhow::bail!(
            "Account not found: {word}. Nothing was started. Did you mean {runs}? {pass_on}"
        );
    }
    anyhow::bail!(
        "{word} is neither a stored account nor a {bin} command that aas knows. Nothing was started. \
         To run an account: aas exec <account> (see them with: aas list). {pass_on}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typo_is_near_and_another_word_is_not() {
        for (typed, name, changes) in [
            ("work", "work", 0),
            ("wrok", "work", 1),
            ("hoem", "home", 1),
            ("wor", "work", 1),
            ("Work", "work", 0),
            ("", "ab", 2),
            ("fix", "work", 4),
        ] {
            assert_eq!(distance(typed, name), changes, "{typed} {name}");
        }
    }

    #[test]
    fn prompts_and_paths_do_not_look_like_names() {
        for word in ["work", "me@home.example", "home.codex", "claude/home", "집"] {
            assert!(like_a_name(word), "{word}");
        }
        for word in [
            "fix the bug",
            "/usage",
            "./notes.md",
            "@file",
            "why?",
            "",
            "src/main.rs",
        ] {
            assert!(!like_a_name(word), "{word}");
        }
    }
}
