//! The two things worth saying once: whether plain `claude` and `codex` start through aas, asked when
//! a second account is stored or by `aas setup`, and that accounts of different email domains are
//! kept apart.
use crate::here::{Place, Scope};
use crate::{shim, ui};
use aas_core::model::same_owner;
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
    apart: bool,
    /// The notice of an update, which is no question.
    told: bool,
    /// The email domains the question was about.
    domains: Vec<String>,
}

fn asked_path() -> PathBuf {
    config_dir().join("asked.json")
}

fn asked() -> Asked {
    let text = std::fs::read_to_string(asked_path()).unwrap_or_default();
    serde_json::from_str(&text).unwrap_or_default()
}

/// The accounts of each owner, if the email domains alone keep a session from one to the other.
pub(crate) fn apart_by_email(
    accounts: &[AccountRecord],
) -> Vec<(Option<&str>, Vec<&AccountRecord>)> {
    let by_email = |a: &AccountRecord| a.said_owner().is_none() && a.owner().is_some();
    let matters = accounts.iter().filter(|a| by_email(a)).any(|account| {
        let others = accounts.iter().filter(|o| o.provider == account.provider);
        others.into_iter().any(|other| !other.has_owner_of(account))
    });
    let mut found: Vec<(Option<&str>, Vec<&AccountRecord>)> = Vec::new();
    for account in accounts.iter().filter(|_| matters) {
        match found
            .iter_mut()
            .find(|(owner, _)| same_owner(*owner, account.owner()))
        {
            Some((_, of)) => of.push(account),
            None => found.push((account.owner(), vec![account])),
        }
    }
    found.sort_by_key(|(owner, _)| owner.is_none());
    found
}

/// Once, to a person: what an update to this version changes for somebody with such accounts, or
/// what a second login brings with it.
pub fn say_apart_once(store: &AccountStore) {
    let known = asked();
    if !std::io::stderr().is_terminal()
        || known.apart
        || known.told
        || store.said_together().is_some()
    {
        return;
    }
    let accounts = store.list(None).unwrap_or_default();
    let groups = apart_by_email(&accounts);
    if groups.is_empty() {
        return;
    }
    eprintln!(
        "aas keeps accounts of different email domains apart: by a provider's name (aas exec claude) it picks only among \
         those of your default one's, if you have one.\n  Say once whether that is right, also for scripts:  aas setup"
    );
    told();
}

/// It is said again next time if this cannot be kept.
pub fn told() {
    let _ = remember(|asked| asked.told = true);
}

/// Another answer that was given while a question was open stays.
pub fn is_answered_meanwhile(store: &AccountStore, before: Option<bool>) -> bool {
    let meanwhile = store.said_together() != before;
    if meanwhile {
        eprintln!("     This was answered in another terminal meanwhile, which stays. To see it:  aas owner");
    }
    meanwhile
}

fn say_groups(groups: &[(Option<&str>, Vec<&AccountRecord>)]) {
    for (owner, of) in groups {
        eprintln!("  {}  {}", owner.unwrap_or("others"), ids(of));
    }
}

/// Whether the emails tell whose the accounts are. Enter alone decides nothing: they are apart until
/// it matters, and asked about then.
fn ask_apart(
    store: &AccountStore,
    groups: &[(Option<&str>, Vec<&AccountRecord>)],
) -> anyhow::Result<()> {
    eprintln!("\nYour accounts have different email domains:");
    say_groups(groups);
    let accounts = || groups.iter().flat_map(|(_, of)| of);
    let said = if accounts().any(|a| a.said_owner().is_some()) {
        " (those I gave an owner stay apart)"
    } else {
        ""
    };
    println!(
        "Which of them may aas pick?\n  \
         1  any, for any work: always the one with most quota{said}\n  \
         2  kept apart: only within the domain of my default account, and go to another only after my yes"
    );
    // With neither a default account nor a login in the CLI there is no domain to keep to.
    let mut open: Vec<&str> = Vec::new();
    for account in accounts() {
        let provider = account.provider.as_str();
        let mixed = accounts().any(|o| o.provider == provider && !o.has_owner_of(account));
        if !mixed || open.contains(&provider) || store.get_active(provider)?.is_some() {
            continue;
        }
        let place = Place::scoped(store, provider, Scope::Here)?;
        if !place.is_limited() && !place.leaves_out_owners() {
            open.push(provider);
        }
    }
    if !open.is_empty() {
        println!(
            "     {} has no default account yet: aas picks among all of its accounts until you choose one (aas switch <account>)",
            open.join(" and ")
        );
    }
    let folders = crate::here::freed_by_together(store)?;
    if !folders.is_empty() {
        println!("     1 also counts for: {}", folders.join(", "));
    }
    let before = store.said_together();
    crate::exec::carry::forget_typed();
    let answer = ui::choose("Enter alone keeps them as they are now.", 2)?;
    if answer.is_some() && is_answered_meanwhile(store, before) {
        return Ok(());
    }
    match answer {
        Some(1) => crate::here::set_together(store, true),
        Some(2) => {
            store.set_together(false)?;
            ui::success("Kept apart. Back:  aas owner --together");
            Ok(())
        }
        _ => Ok(()),
    }
}

fn say_apart(groups: &[(Option<&str>, Vec<&AccountRecord>)]) {
    eprintln!("aas keeps accounts of different email domains apart:");
    say_groups(groups);
    eprintln!(
        "  By a provider's name (aas exec claude) it picks only among those of your default account's domain, or among all while you have no default. At a \
         usage limit a conversation goes to the others only after your y.\n  \
         Whose one is, if not its domain's:  aas owner <account> <whose>\n  \
         Pick among all of them instead:      aas owner --together"
    );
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

/// Accounts whose email is of a domain that none of the others has: what they share all the same,
/// and where nobody can be asked, that aas keeps them apart.
fn say_further_domain(store: &AccountStore, stored: &[String]) {
    let accounts = store.list(None).unwrap_or_default();
    let is_new = |a: &&AccountRecord| stored.contains(&format!("{}/{}", a.provider, a.name));
    let (new, others): (Vec<_>, Vec<_>) = accounts.iter().partition(is_new);
    let asks = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let mut told: Vec<&AccountRecord> = Vec::new();
    for first in &new {
        let Some(domain) = first.owner().filter(|_| first.said_owner().is_none()) else {
            continue;
        };
        let known = others.iter().chain(&told).any(|o| o.has_owner_of(first));
        if others.is_empty() || known {
            continue;
        }
        told.push(first);
        let of: Vec<_> = new.iter().filter(|a| a.has_owner_of(first)).collect();
        if !asks && store.said_together().is_none() {
            let of: Vec<_> = of.iter().map(|a| **a).collect();
            ui::hint(format!(
                "of {domain}, which no other account is: {}. aas exec picks only among those of your default account's domain, if you have one (aas switch). To say whether it may mix them:  aas setup",
                ids(&of)
            ));
        }
        for account in of {
            let provider = &account.provider;
            if account.share.is_none()
                && crate::can_show_sharing(provider, account.profile_type)
                && others.iter().any(|o| o.provider == *provider)
            {
                ui::hint(format!(
                    "{provider}/{0} shares conversations, skills and settings with your other {provider} accounts. To share nothing:  aas sharing {0} --isolated",
                    shell_arg(&account.name)
                ));
            }
        }
    }
}

/// After an account was stored: ask what was not asked before, once there is a second account to go
/// on with. A failure here does not undo the login.
pub fn after_a_login(store: &AccountStore, stored: &[String]) {
    say_further_domain(store, stored);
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

    let groups = apart_by_email(&accounts);
    if !groups.is_empty() {
        let undecided = store.said_together().is_none();
        // Enter left it open; a domain that the question was not about is a reason to ask again.
        let known = asked().domains;
        let mut domains: Vec<String> = Vec::new();
        for account in accounts.iter().filter(|a| a.said_owner().is_none()) {
            domains.extend(account.owner().map(str::to_ascii_lowercase));
        }
        domains.sort();
        domains.dedup();
        let one_more = domains.iter().any(|domain| !known.contains(domain));
        if can_ask && (again || (undecided && one_more)) {
            ask_apart(store, &groups)?;
            remember(|asked| {
                asked.apart = true;
                asked.domains = domains;
            })?;
        } else if again {
            say_apart(&groups);
            remember(|asked| asked.apart = true)?;
        } else if asked().apart {
            // It was told with the accounts of then.
            let new = accounts.iter().filter(|a| a.said_owner().is_none());
            for account in new.filter(|a| stored.contains(&format!("{}/{}", a.provider, a.name))) {
                let id = format!("{}/{}", account.provider, account.name);
                match account.owner() {
                    Some(domain) => ui::hint(format!(
                        "{id} is of {domain}, by its email: aas does not go to it from accounts of others by itself"
                    )),
                    None => ui::hint(format!(
                        "{id} is of no company, by its email, so it does not stand in for a company's accounts. If it \
                         should:  aas owner {} <whose>",
                        shell_arg(&account.name)
                    )),
                }
            }
        } else {
            say_apart_once(store);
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
        ui::success(if store.together() {
            "aas picks among all accounts. To keep email domains apart:  aas owner --by-email"
        } else {
            "no accounts of different email domains to keep apart"
        });
    }
    Ok(())
}

fn remember(answer: impl FnOnce(&mut Asked)) -> anyhow::Result<()> {
    let mut asked = asked();
    answer(&mut asked);
    write_restricted_file(&asked_path(), &serde_json::to_string(&asked)?)?;
    Ok(())
}
