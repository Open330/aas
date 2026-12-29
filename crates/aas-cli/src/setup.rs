//! The two things worth saying once: whether plain `claude` and `codex` start through aas, and whether
//! the accounts belong to different companies or people. Asked when a second account is stored, or by
//! `aas setup`. Nothing changes without a yes.
use crate::{shim, ui};
use aas_core::naming::shell_arg;
use aas_core::platform::config_dir;
use aas_core::secure_store::write_restricted_file;
use aas_core::store::AccountStore;
use aas_core::AccountRecord;
use std::io::IsTerminal;
use std::path::PathBuf;

/// What was asked and answered, so that a login does not ask again.
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Asked {
    wrappers: bool,
    owners: bool,
}

fn asked_path() -> PathBuf {
    config_dir().join("asked.json")
}

fn asked() -> Asked {
    let text = std::fs::read_to_string(asked_path()).unwrap_or_default();
    serde_json::from_str(&text).unwrap_or_default()
}

/// The accounts of each email domain, if there are several and nobody said whose any is.
fn domains(accounts: &[AccountRecord]) -> Vec<(String, Vec<&AccountRecord>)> {
    let mut found: Vec<(String, Vec<&AccountRecord>)> = Vec::new();
    for account in accounts {
        let Some((_, domain)) = account.email.as_deref().and_then(|e| e.rsplit_once('@')) else {
            continue;
        };
        let domain = domain.to_lowercase();
        // It becomes the name of an owner, which has a limit.
        if domain.is_empty() || domain.chars().count() > 40 || domain.contains(char::is_control) {
            continue;
        }
        match found.iter_mut().find(|(known, _)| *known == domain) {
            Some((_, of)) => of.push(account),
            None => found.push((domain, vec![account])),
        }
    }
    let said = accounts.iter().any(|account| account.owner().is_some());
    // They matter only where a session could go from one to the other.
    let apart = found.iter().any(|(domain, of)| {
        of.iter().any(|account| {
            let other = |(name, others): &(String, Vec<&AccountRecord>)| {
                name != domain && others.iter().any(|o| o.provider == account.provider)
            };
            found.iter().any(other)
        })
    });
    if said || !apart {
        return Vec::new();
    }
    found
}

/// The CLIs of stored accounts, by whether new terminals start them through aas.
fn plain(accounts: &[AccountRecord]) -> (Vec<&'static str>, Vec<&'static str>) {
    if cfg!(windows) {
        return Default::default();
    }
    let bins = ["claude", "codex"].into_iter();
    bins.filter(|bin| accounts.iter().any(|account| account.provider == *bin))
        .filter(|bin| shim::launched_binary(bin).is_some())
        .partition(|bin| shim::is_ready(bin))
}

fn quoted(bins: &[&str]) -> String {
    let bins: Vec<_> = bins.iter().map(|bin| format!("`{bin}`")).collect();
    bins.join(" and ")
}

fn yes(question: &str) -> anyhow::Result<bool> {
    // An Enter from before, as while the browser was open, is not an answer.
    crate::exec::carry::forget_typed();
    Ok(ui::ask(question)? == Some(true))
}

fn ids(accounts: &[&AccountRecord]) -> String {
    let ids = accounts
        .iter()
        .map(|a| format!("{}/{}", a.provider, a.name));
    ids.collect::<Vec<_>>().join(", ")
}

/// After an account was stored: ask what was not asked before, once there is a second account to go
/// on with. A failure here does not undo the login.
pub fn after_a_login(store: &AccountStore, stored: &[String]) {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return;
    }
    if let Err(error) = ask(store, false, stored) {
        ui::warn(format!(
            "could not finish the questions: {error}. Again:  aas setup"
        ));
    }
}

/// `aas setup`
pub fn run(store: &AccountStore) -> anyhow::Result<()> {
    ask(store, true, &[])
}

fn ask(store: &AccountStore, again: bool, stored: &[String]) -> anyhow::Result<()> {
    let accounts = store.list(None)?;
    let can_ask = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let several = ["claude", "codex"]
        .iter()
        .any(|p| accounts.iter().filter(|a| a.provider == *p).count() > 1);
    if again && accounts.is_empty() {
        println!("No account is stored yet.");
        ui::hint("store the login a CLI uses now:  aas load");
        return Ok(());
    }

    let (ready, bins) = plain(&accounts);
    if !bins.is_empty() && (again || (several && !asked().wrappers)) {
        let quoted = quoted(&bins);
        let file = crate::here::shown(&shim::path_line().0);
        if can_ask {
            println!(
                "\nPlain {quoted} can start through aas too: at a usage limit you are then asked whether to go on \
                 with another account, and folders keep to their accounts (aas here)."
            );
            let yes = yes(&format!(
                "Do that? {file} gets a line for it; `aas shim uninstall` ends it."
            ))?;
            remember(|asked| asked.wrappers = true)?;
            if yes {
                shim::set_up(&bins)?;
            }
        } else {
            println!(
                "Plain {quoted} starts without aas. To change that:  aas shim install --setup"
            );
        }
    }
    if again && !ready.is_empty() {
        ui::success(format!(
            "new terminals start plain {} through aas",
            quoted(&ready)
        ));
    }

    let domains = domains(&accounts);
    if !domains.is_empty() && (again || !asked().owners) {
        println!("\nYour accounts are of different email domains:");
        for (domain, of) in &domains {
            println!("  {domain}  {}", ids(of));
        }
        if !can_ask {
            println!(
                "aas picks among all of them. To keep them apart:  aas owner <account> <whose>"
            );
            return Ok(());
        }
        let yes = yes(
            "Keep these apart? aas then goes from one group to another only after your y, or in a folder \
             that you give to both.",
        )?;
        remember(|asked| asked.owners = true)?;
        if yes {
            for (domain, of) in &domains {
                for account in of {
                    // It may have been removed meanwhile, which is no reason to leave out the others.
                    if let Err(error) =
                        store.set_owner(&account.provider, &account.name, Some(domain))
                    {
                        ui::warn(format!("{}/{}: {error}", account.provider, account.name));
                    }
                }
            }
            ui::success("They are kept apart. To see or change whose they are:  aas owner");
            let rest: Vec<_> = accounts
                .iter()
                .filter(|a| {
                    !domains.iter().any(|(_, of)| {
                        of.iter()
                            .any(|o| o.name == a.name && o.provider == a.provider)
                    })
                })
                .collect();
            if !rest.is_empty() {
                ui::hint(format!(
                    "no email says whose these are: {}. Say it:  aas owner <account> <whose>",
                    ids(&rest)
                ));
            }
        } else {
            ui::hint("aas picks among all of them. To change that later:  aas setup");
        }
    } else if accounts.iter().any(|account| account.owner().is_some()) {
        // A new one belongs with none of them until somebody says so.
        let new = accounts.iter().filter(|a| a.owner().is_none());
        let new = new.filter(|a| again || stored.contains(&format!("{}/{}", a.provider, a.name)));
        for account in new {
            ui::hint(format!(
                "{}/{} is without an owner, so it does not stand in for those that have one:  aas owner {} <whose>",
                account.provider,
                account.name,
                shell_arg(&account.name)
            ));
        }
    } else if again {
        ui::success("no accounts of different email domains to keep apart");
    }
    Ok(())
}

fn remember(answer: impl FnOnce(&mut Asked)) -> anyhow::Result<()> {
    let mut asked = asked();
    answer(&mut asked);
    write_restricted_file(&asked_path(), &serde_json::to_string(&asked)?)?;
    Ok(())
}
