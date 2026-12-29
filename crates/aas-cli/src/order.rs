//! `aas work switch`: a command of aas after the account. The shorthand `aas <account>` would start
//! a session there with the word as its prompt, so stop and say what to type.
use std::ffi::OsString;

use aas_core::naming::{normalize_provider, shell_arg};
use aas_core::store::AccountStore;
use clap::CommandFactory;

use crate::names::{agent_commands, distance};

/// Stop if what follows `first` (a stored account, or a provider) is a command of aas, nearly one,
/// or a second account. Commands of the agent's own, prompts, and all after `--` pass.
pub fn refuse(store: &AccountStore, first: &str, rest: &[OsString]) -> anyhow::Result<()> {
    let account = store.resolve_run_target(first)?;
    let provider = account
        .as_ref()
        .map(|account| account.provider.clone())
        .or_else(|| normalize_provider(first))
        .unwrap_or_default();
    let by_name = account.is_some_and(|account| account.name == first);
    let rest: Vec<&str> = rest.iter().map_while(|word| word.to_str()).collect();
    // aas's own switches, and the agent to run instead (`aas work.zai claude`), may come before.
    let own = |word: &&&str| {
        let flags = [
            "-b",
            "--bypass",
            "-d",
            "--debug",
            "-i",
            "--isolated",
            "-s",
            "--shared",
        ];
        flags.contains(*word) || ["--keep-context", "--anyway"].contains(*word)
    };
    let mut at = rest.iter().take_while(own).count();
    let mut agent = provider.clone();
    let mut named = format!("aas exec {}", shell_arg(first));
    if let Some(other) = rest.get(at).and_then(|word| normalize_provider(word)) {
        if !agent_commands(&other).is_empty() {
            named = format!("{named} {}", rest[at]);
            agent = other;
            at += 1;
            at += rest[at..].iter().take_while(own).count();
        }
    }
    let Some(&word) = rest.get(at) else {
        return Ok(());
    };
    let after = &rest[at + 1..];
    if word == "help" || agent_commands(&agent).contains(&word) {
        return Ok(());
    }
    let pass_on = if agent_commands(&agent).is_empty() {
        String::new()
    } else {
        format!(" To pass {word} to {agent} instead: {named} -- {word}")
    };
    let cli = crate::Cli::command();
    let command = cli.get_subcommands().find(|command| {
        command.get_name() == word || command.get_all_aliases().any(|alias| alias == word)
    });
    if let Some(command) = command {
        let command = command.get_name();
        let right = right_order(store, command, first, by_name, &provider, after);
        let say = right.unwrap_or_else(|| format!("aas {command} --help"));
        anyhow::bail!("The command comes first: `{say}`. Nothing was started.{pass_on}");
    }
    // A single word only: a longer line is a prompt.
    if !after.is_empty() {
        return Ok(());
    }
    // After a provider's name `exec` says it, with what else it knows.
    let accounts = store.list(None)?;
    if by_name && accounts.iter().any(|account| account.name == word) {
        anyhow::bail!(
            "{word} is an account too. Nothing was started. Name one: `aas exec {}` or `aas exec {}`.{pass_on}",
            shell_arg(first),
            shell_arg(word)
        );
    }
    // Short commands are one letter from too many words (`list`, `lint`) to guess.
    let near = cli
        .get_subcommands()
        .map(|command| command.get_name())
        .find(|name| name.len() > 4 && distance(word, name) == 1);
    if let Some(command) = near {
        let right = right_order(store, command, first, by_name, &provider, after);
        let say = right.unwrap_or_else(|| format!("aas {command} --help"));
        anyhow::bail!("Did you mean `{say}`? Nothing was started.{pass_on}");
    }
    Ok(())
}

/// The line that was meant, only where every word typed has its place in it.
fn right_order(
    store: &AccountStore,
    command: &str,
    first: &str,
    by_name: bool,
    provider: &str,
    after: &[&str],
) -> Option<String> {
    let runs = command != "exec" || !agent_commands(provider).is_empty();
    let name = shell_arg(first);
    match (by_name, after) {
        (true, []) => {
            let takes_account = [
                "list", "usage", "exec", "switch", "remove", "hide", "unhide", "refresh",
                "sharing", "export", "email", "owner", "here",
            ];
            (runs && takes_account.contains(&command)).then(|| format!("aas {command} {name}"))
        }
        (true, [value]) if ["rename", "owner", "email"].contains(&command) => {
            (!value.starts_with('-')).then(|| format!("aas {command} {name} {}", shell_arg(value)))
        }
        (true, [value]) if command == "switch" => (normalize_provider(value).as_deref()
            == Some(provider))
        .then(|| format!("aas switch {name}")),
        (false, []) => {
            let takes_provider = [
                "list",
                "usage",
                "candidates",
                "exec",
                "status",
                "load",
                "login",
                "active",
                "sessions",
                "update",
            ];
            (runs && takes_provider.contains(&command)).then(|| format!("aas {command} {name}"))
        }
        (false, [account]) => {
            let account_arg = shell_arg(account);
            if ["login", "load"].contains(&command) && !account.starts_with('-') {
                return Some(format!("aas {command} {name} {account_arg}"));
            }
            store.get(provider, account).ok()??;
            if runs && ["exec", "list", "usage"].contains(&command) {
                return Some(format!("aas {command} {account_arg}"));
            }
            ["switch", "remove", "hide", "unhide", "refresh"]
                .contains(&command)
                .then(|| format!("aas {command} {name} {account_arg}"))
        }
        _ => None,
    }
}
