//! `aas here`: which accounts a folder may use.
//!
//! The rule is kept with aas on this computer, never in the folder. It holds for the folder and
//! everything below it, for each provider on its own: the nearest folder that names an account of
//! the provider decides. For a provider that none names, accounts of owners other than those of the
//! named accounts are not picked. An account given to a folder is not picked anywhere else, unless shared.

use crate::ui;
use aas_core::model::AccountRecord;
use aas_core::naming::{normalize_provider, shell_arg};
use aas_core::platform::{config_dir, home_dir};
use aas_core::store::AccountStore;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    provider: String,
    name: String,
    /// Also picked outside the folder.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    shared: bool,
}

impl Entry {
    fn is(&self, provider: &str, name: &str) -> bool {
        self.provider.eq_ignore_ascii_case(provider) && self.name == name
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Folder {
    path: PathBuf,
    accounts: Vec<Entry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Rules {
    version: u32,
    folders: Vec<Folder>,
}

fn rules_path() -> PathBuf {
    config_dir().join("folders.json")
}

impl Rules {
    /// Fails on a file it cannot read: running without the rules could use the wrong account.
    fn load() -> anyhow::Result<Self> {
        let path = rules_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    version: 1,
                    folders: Vec::new(),
                })
            }
            Err(error) => anyhow::bail!("cannot read the folder rules {}: {error}", path.display()),
        };
        let rules: Self = serde_json::from_str(&text).map_err(|error| {
            anyhow::anyhow!("cannot read the folder rules {}: {error}", path.display())
        })?;
        anyhow::ensure!(
            rules.version == 1,
            "the folder rules {} are of a newer aas",
            path.display()
        );
        Ok(rules)
    }

    fn change<T>(change: impl FnOnce(&mut Self) -> T) -> anyhow::Result<T> {
        let _lock = aas_core::keyed_lock::acquire("folder-rules", "all")?;
        let mut rules = Self::load()?;
        let result = change(&mut rules);
        rules.folders.retain(|folder| !folder.accounts.is_empty());
        rules.folders.sort_by(|a, b| a.path.cmp(&b.path));
        let text = serde_json::to_string_pretty(&rules)?;
        aas_core::secure_store::write_restricted_file(&rules_path(), &text)?;
        Ok(result)
    }

    /// The nearest folder at or above `dir` that names an account of `provider`.
    fn nearest(&self, dir: &Path, provider: &str) -> Option<&Folder> {
        dir.ancestors().find_map(|above| {
            self.folders.iter().find(|folder| {
                same_folder(&folder.path, above)
                    && folder
                        .accounts
                        .iter()
                        .any(|entry| entry.provider.eq_ignore_ascii_case(provider))
            })
        })
    }

    /// The folders that keep the account to themselves; none if `dir` is in one that names it.
    fn kept_for(&self, dir: Option<&Path>, provider: &str, name: &str) -> Vec<&Folder> {
        let naming: Vec<_> = self
            .folders
            .iter()
            .filter(|folder| folder.accounts.iter().any(|e| e.is(provider, name)))
            .collect();
        let inside = dir.is_some_and(|dir| {
            dir.ancestors()
                .any(|above| naming.iter().any(|folder| same_folder(&folder.path, above)))
        });
        let keeps = |folder: &&Folder| {
            let mut entries = folder.accounts.iter();
            entries.any(|entry| entry.is(provider, name) && !entry.shared)
        };
        if inside {
            return Vec::new();
        }
        naming.into_iter().filter(keeps).collect()
    }
}

/// By name, or else by what is on the disk: a file system may take a name in more than one spelling.
fn same_folder(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let id = |path: &Path| std::fs::metadata(path).map(|m| (m.dev(), m.ino())).ok();
        a.file_name().map(|n| n.to_ascii_lowercase())
            == b.file_name().map(|n| n.to_ascii_lowercase())
            && id(a).is_some()
            && id(a) == id(b)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn current_folder() -> std::io::Result<PathBuf> {
    std::env::current_dir()?.canonicalize()
}

/// `path` as a person writes it.
pub(crate) fn shown(path: &Path) -> String {
    let home = home_dir();
    let home = home.canonicalize().unwrap_or(home);
    match path.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
        Err(_) => {
            let text = path.display().to_string();
            text.strip_prefix(r"\\?\").unwrap_or(&text).to_string()
        }
    }
}

/// What the rules say about one provider's accounts in the current folder.
#[derive(Debug, Default)]
pub struct Place {
    /// The folder and the accounts it may use, if it is limited.
    only: Option<(String, Vec<String>)>,
    /// Accounts that other folders keep for themselves, and those folders.
    kept: Vec<(String, String)>,
    /// Whose accounts are picked: those of the account in use. Counts only if there are `others`.
    owner: Option<String>,
    /// Accounts of another owner, which are not picked, and whose they are.
    others: Vec<(String, Option<String>)>,
    /// The CLI has a login that may be of accounts of different owners, so all are `others`.
    unclear: bool,
    /// Nobody said whose any is, so only the emails keep them apart.
    by_email: bool,
    /// The folder that names accounts of other providers only: `others` are of none of their owners.
    of_folder: Option<String>,
    /// That folder names accounts of more than one owner.
    several: bool,
    /// Whose the account in use is, if that keeps everything from being picked in that folder.
    default_of: Option<Option<String>>,
    /// Accounts that run only by their name.
    hidden: Vec<String>,
}

/// Whose accounts a folder names, for a provider that it does not name.
struct FolderOwners {
    folder: String,
    owners: Vec<Option<String>>,
}

impl FolderOwners {
    /// `None` if a folder names accounts of the provider, or if it is not known whose the named ones are.
    fn of(
        store: &AccountStore,
        rules: &Rules,
        dir: &Path,
        provider: &str,
    ) -> anyhow::Result<Option<Self>> {
        if rules.nearest(dir, provider).is_some() {
            return Ok(None);
        }
        let Some(folder) = dir.ancestors().find_map(|above| {
            let mut folders = rules.folders.iter();
            folders.find(|folder| same_folder(&folder.path, above))
        }) else {
            return Ok(None);
        };
        let mut owners: Vec<Option<String>> = Vec::new();
        for entry in &folder.accounts {
            let Some(account) = store.get(&entry.provider, &entry.name)? else {
                continue;
            };
            // A key without an email says nothing; one of a public mail service has no owner.
            let known = account.owner().is_some() || account.email.is_some();
            let owner = account.owner().map(str::to_string);
            if known && !owners.contains(&owner) {
                owners.push(owner);
            }
        }
        Ok((!owners.is_empty()).then(|| Self {
            folder: shown(&folder.path),
            owners,
        }))
    }

    fn has(&self, owner: Option<&str>) -> bool {
        let mut owners = self.owners.iter();
        owners.any(|of| aas_core::model::same_owner(of.as_deref(), owner))
    }

    fn name(&self) -> Option<String> {
        let named: Vec<_> = self.owners.iter().flatten().map(String::as_str).collect();
        let more = if self.has(None) {
            ", or without an owner"
        } else {
            ""
        };
        (!named.is_empty()).then(|| named.join(" or ") + more)
    }
}

/// The store as it counts in this folder: `aas owner --together` is about all accounts, so it does not
/// open a folder that was given to those of one owner.
pub fn store_here<'a>(
    store: &'a AccountStore,
    provider: &str,
) -> anyhow::Result<std::borrow::Cow<'a, AccountStore>> {
    use std::borrow::Cow;
    if !store.together() {
        return Ok(Cow::Borrowed(store));
    }
    let (rules, apart) = (Rules::load()?, store.apart());
    if let Ok(dir) = current_folder() {
        if let Some(of) = FolderOwners::of(&apart, &rules, &dir, provider)? {
            let accounts = apart.list(Some(provider))?;
            if accounts.iter().any(|account| !of.has(account.owner())) {
                return Ok(Cow::Owned(apart));
            }
        }
    }
    Ok(Cow::Borrowed(store))
}

/// Whose accounts may be picked, besides what the folder says.
#[derive(Clone, Copy)]
pub enum Scope<'a> {
    /// For a new start: those of the owner of the account in use. Where a folder names its accounts,
    /// the choice was made there.
    Here,
    /// For a new start of the agent on a conversation that is there already, whose account is not known.
    Resume,
    /// To go on with a conversation of this account.
    From(&'a AccountRecord),
    AnyOwner,
}

/// Whose accounts are picked, the others with their owners, whether that is unclear, and whether any
/// account is known to be in use.
type Owners = (Option<String>, Vec<(String, Option<String>)>, bool, bool);

/// The accounts that the login of the CLI may belong to, where none has just that one: the CLI
/// renews its login by itself. Asked once, as it can take a request.
async fn maybe_signed_in(
    store: &AccountStore,
    provider: &str,
    accounts: &[AccountRecord],
) -> Vec<String> {
    use std::collections::HashMap;
    static ASKED: std::sync::Mutex<Option<HashMap<String, Vec<String>>>> =
        std::sync::Mutex::new(None);
    let asked = ASKED.lock().ok();
    if let Some(names) = asked.and_then(|asked| asked.as_ref()?.get(provider).cloned()) {
        return names;
    }
    let adapter = aas_providers::get_adapter(provider);
    let names: Vec<String> = if adapter.is_some_and(|a| a.native_login_is_unreadable()) {
        accounts.iter().map(|a| a.name.clone()).collect()
    } else {
        let each = accounts.iter().map(|account| async {
            futures_util::future::join(
                crate::exec::is_signed_in_as(provider, &account.name),
                crate::exec::may_be_signed_in_as(store, provider, &account.name),
            )
            .await
        });
        let told = futures_util::future::join_all(each).await;
        // One that it certainly is rules out those that are only not known.
        let certain = told.iter().any(|(is, _)| *is);
        let of = accounts.iter().zip(told);
        of.filter(|(_, (is, may_be))| if certain { *is } else { *may_be })
            .map(|(account, _)| account.name.clone())
            .collect()
    };
    if let Ok(mut asked) = ASKED.lock() {
        let asked = asked.get_or_insert_default();
        asked.insert(provider.to_string(), names.clone());
    }
    names
}

/// The accounts that are left out because they are someone else's, and whose the picked ones are.
/// None is left out as long as no account has an owner.
fn of_others(
    store: &AccountStore,
    provider: &str,
    scope: Scope,
    limited: bool,
) -> anyhow::Result<Owners> {
    let accounts = store.list(Some(provider))?;
    if accounts.iter().all(|account| account.owner().is_none()) {
        return Ok((None, Vec::new(), false, true));
    }
    // An email tells what must not cross over. It does not tell whose account was meant where
    // nothing is in use, so then any may be picked for a new start, as without owners.
    let only_by_email = accounts
        .iter()
        .all(|account| account.said_owner().is_none());
    let mut unclear = false;
    let mut any_in_use = true;
    let owner = match scope {
        Scope::AnyOwner => return Ok((None, Vec::new(), false, true)),
        Scope::Here | Scope::Resume if limited => return Ok((None, Vec::new(), false, true)),
        Scope::From(account) => account.owner(),
        Scope::Here | Scope::Resume => {
            let active = store.get_active(provider)?;
            // Nothing was switched to yet: then it is the login that the CLI has.
            let current = || {
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        for account in &accounts {
                            if crate::exec::is_current_system_profile(provider, &account.name).await
                            {
                                return vec![account.name.clone()];
                            }
                        }
                        maybe_signed_in(store, provider, &accounts).await
                    })
                })
            };
            let names = active.map_or_else(current, |name| vec![name]);
            let in_use = accounts.iter().filter(|a| names.contains(&a.name));
            let in_use: Vec<_> = in_use.map(AccountRecord::owner).collect();
            let same = |owners: &[Option<&str>]| {
                owners
                    .windows(2)
                    .all(|two| aas_core::model::same_owner(two[0], two[1]))
            };
            let new = matches!(scope, Scope::Here);
            if new && only_by_email && (in_use.is_empty() || !same(&in_use)) {
                return Ok((None, Vec::new(), false, true));
            }
            any_in_use = !in_use.is_empty();
            if in_use.is_empty() {
                // The login is of no stored account, or there is none.
                let all: Vec<_> = accounts.iter().map(AccountRecord::owner).collect();
                unclear = !new && !same(&all);
                all[0].filter(|_| same(&all))
            } else {
                unclear = !same(&in_use);
                in_use[0].filter(|_| !unclear)
            }
        }
    };
    let owner = owner.map(str::to_string);
    let others = accounts
        .iter()
        .filter(|account| {
            unclear || !aas_core::model::same_owner(account.owner(), owner.as_deref())
        })
        .map(|account| (account.name.clone(), account.owner().map(str::to_string)))
        .collect();
    Ok((owner, others, unclear, any_in_use))
}

impl Place {
    pub fn scoped(store: &AccountStore, provider: &str, scope: Scope) -> anyhow::Result<Self> {
        let store = &*store_here(store, provider)?;
        let mut place = Self::by_folder(store, provider)?;
        let (owner, others, unclear, in_use) =
            of_others(store, provider, scope, place.is_limited())?;
        let accounts = store.list(Some(provider))?;
        place.by_email = accounts
            .iter()
            .all(|account| account.said_owner().is_none());
        let named = matches!(scope, Scope::From(_) | Scope::AnyOwner);
        let foreign = |owner: Option<&str>| {
            let mut others = place.others.iter();
            others.any(|(_, of)| aas_core::model::same_owner(of.as_deref(), owner))
        };
        if named || unclear || place.others.is_empty() {
            (place.owner, place.others, place.unclear) = (owner, others, unclear);
            place.of_folder = None;
        } else if !others.is_empty() && in_use && !foreign(owner.as_deref()) {
            // The account in use is one that the folder's owners allow: those of its owner.
            (place.owner, place.others) = (owner, others);
        } else if !others.is_empty() && (matches!(scope, Scope::Resume) || place.several) {
            // It is someone else's. For a new start the folder says whose are picked instead, if that
            // is one owner; a conversation may be of the account in use, and does not go to them.
            place.default_of = in_use.then_some(owner);
            place.others = accounts
                .iter()
                .map(|account| (account.name.clone(), account.owner().map(str::to_string)))
                .collect();
        }
        Ok(place)
    }

    /// Without whose the accounts are, which can take a request to find out.
    pub fn by_folder(store: &AccountStore, provider: &str) -> anyhow::Result<Self> {
        let store = &*store_here(store, provider)?;
        let rules = Rules::load()?;
        if rules.folders.is_empty() {
            return Ok(Self::default());
        }
        let dir = current_folder().ok();
        let only = dir
            .as_deref()
            .and_then(|dir| rules.nearest(dir, provider))
            .map(|folder| {
                let names = folder
                    .accounts
                    .iter()
                    .filter(|entry| entry.provider.eq_ignore_ascii_case(provider))
                    .map(|entry| entry.name.clone());
                (shown(&folder.path), names.collect())
            });
        let mut kept = Vec::new();
        for account in store.list(Some(provider))? {
            let folders = rules.kept_for(dir.as_deref(), provider, &account.name);
            if !folders.is_empty() {
                let folders: Vec<_> = folders.iter().map(|folder| shown(&folder.path)).collect();
                kept.push((account.name, folders.join(" and ")));
            }
        }
        let mut place = Self {
            only,
            kept,
            ..Self::default()
        };
        let accounts = store.list(Some(provider))?;
        let of = match dir.as_deref() {
            Some(dir) => FolderOwners::of(store, &rules, dir, provider)?,
            None => None,
        };
        if let Some(of) = of {
            let others = accounts.iter().filter(|account| !of.has(account.owner()));
            place.others = others
                .map(|account| (account.name.clone(), account.owner().map(str::to_string)))
                .collect();
            if !place.others.is_empty() {
                place.owner = of.name();
                place.several = of.owners.len() > 1;
                let hidden = accounts.iter().filter(|account| account.hidden);
                place.hidden = hidden.map(|account| account.name.clone()).collect();
                place.of_folder = Some(of.folder);
            }
        }
        Ok(place)
    }

    pub fn is_limited(&self) -> bool {
        self.only.is_some()
    }

    /// Whether the folder names this account, which also makes a hidden one usable in it.
    pub fn names(&self, name: &str) -> bool {
        self.only
            .as_ref()
            .is_some_and(|(_, names)| names.iter().any(|n| n == name))
    }

    /// Why an automatic pick here must leave the account out, as `aas candidates` says it.
    pub fn leaves_out(&self, name: &str) -> Option<&'static str> {
        if self.is_limited() && !self.names(name) {
            Some("not_for_this_folder")
        } else if !self.is_limited() && self.is_kept(name) {
            Some("kept_for_another_folder")
        } else {
            let mut others = self.others.iter();
            let reason = if self.unclear {
                "owner_unclear"
            } else {
                "other_owner"
            };
            others.any(|(other, _)| other == name).then_some(reason)
        }
    }

    /// Whether another folder keeps the account for itself.
    pub fn is_kept(&self, name: &str) -> bool {
        self.kept.iter().any(|(kept, _)| kept == name)
    }

    pub fn leaves_out_any(&self) -> bool {
        self.is_limited() || !self.kept.is_empty() || !self.others.is_empty()
    }

    /// Whose accounts are picked, if others are left out for that.
    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref().filter(|_| !self.others.is_empty())
    }

    /// How to end that accounts are left out for good, if nobody asked for it.
    pub fn ends_with(&self) -> &'static str {
        if self.by_email && !self.others.is_empty() && self.of_folder.is_none() {
            "; always: aas owner --together"
        } else {
            ""
        }
    }

    /// The folder that names accounts of other providers only, where that leaves some of this one out.
    pub fn of_folder(&self) -> Option<&str> {
        self.of_folder.as_deref()
    }

    pub fn leaves_out_owners(&self) -> bool {
        !self.others.is_empty()
    }

    /// `~/work (client, client.codex)`, for a message.
    fn described(&self) -> String {
        match &self.only {
            Some((folder, names)) => format!("{folder} ({})", names.join(", ")),
            None => String::new(),
        }
    }

    /// What runs in this folder where that is not simply the active account, for `aas status`.
    pub fn instead_of(&self, active: Option<&str>) -> Option<String> {
        if let Some((_, names)) = &self.only {
            return Some(format!("only {}", names.join(", ")));
        }
        let active = active?;
        if let Some((_, folder)) = self.kept.iter().find(|(name, _)| name == active) {
            return Some(format!("not {active}, which is for {folder}"));
        }
        let folder = self.of_folder.as_ref()?;
        let (_, owner) = self.others.iter().find(|(name, _)| name == active)?;
        Some(format!(
            "not {active}, which is {}: {folder} is for accounts {}",
            whose(owner.as_deref()),
            whose(self.owner())
        ))
    }

    pub fn folder(&self) -> Option<&str> {
        self.only.as_ref().map(|(folder, _)| folder.as_str())
    }

    /// Refuse an account that was named but is not one of the folder's.
    pub fn check(&self, provider: &str, name: &str) -> anyhow::Result<()> {
        if !self.is_limited() || self.names(name) {
            return Ok(());
        }
        anyhow::bail!(
            "{provider}/{name} is not one of the {provider} accounts for {}. Nothing was started.\n  \
             Run it here once:   aas exec {} --anyway\n  \
             See or change it:   aas here",
            self.described(),
            shell_arg(name)
        )
    }

    fn wrong_shell(&self, provider: &str, name: &str) -> anyhow::Error {
        anyhow::anyhow!(
            "This shell is on {provider}/{name}, which is not one of the {provider} accounts for {}. \
             Nothing was started.\n  \
             Run one of them:        aas exec {provider}\n  \
             Take the shell off it:  {}",
            self.described(),
            leave_shell(provider)
        )
    }

    /// Say it where refusing would not help: the account is used by hand from there on.
    pub fn warn(&self, provider: &str, name: &str) {
        if self.is_limited() && !self.names(name) {
            ui::warn(format!(
                "{provider}/{name} is not one of the {provider} accounts for {}",
                self.described()
            ));
        }
    }

    /// Nothing here may be picked.
    pub fn none_left(&self, provider: &str) -> anyhow::Error {
        if self.is_limited() {
            return anyhow::anyhow!(
                "None of the {provider} accounts for {} can run. Nothing was started on another one.\n  \
                 See what they are:  aas list {provider}\n  \
                 Use others here:    aas here <account>",
                self.described()
            );
        }
        let kept: Vec<_> = self
            .kept
            .iter()
            .map(|(name, folder)| format!("{name} for {folder}"))
            .collect();
        if !self.others.is_empty() {
            let others = self.others.iter().filter(|(name, _)| !self.is_kept(name));
            let others = others.map(|(name, owner)| format!("{name} {}", whose(owner.as_deref())));
            let all: Vec<_> = kept.into_iter().chain(others).collect();
            if self.unclear {
                return anyhow::anyhow!(
                    "Nothing was switched to yet, and aas cannot tell which {provider} account the CLI is signed in to, so \
                     not whose to pick: {}. Nothing was started.\n  \
                     Run one of them:       aas exec <account>\n  \
                     Choose the default:    aas switch <account>\n  \
                     Pick among them all:   aas exec {provider} --anyway",
                    all.join(", ")
                );
            }
            if let Some(folder) = &self.of_folder {
                let known = |name: &String| {
                    self.is_kept(name) || self.others.iter().any(|(other, _)| other == name)
                };
                let hidden = self.hidden.iter().filter(|name| !known(name));
                let hidden = hidden.map(|name| format!("{name} (hidden)"));
                let all: Vec<_> = all.into_iter().chain(hidden).collect();
                return anyhow::anyhow!(
                    "No {provider} account is picked by itself here: {folder} is for accounts {}{}. There are: {}. \
                     Nothing was started.\n  \
                     Run one of them once:  aas exec <account> --anyway\n  \
                     Use one here always:   aas here <account>",
                    whose(self.owner()),
                    match &self.default_of {
                        Some(of) => format!(
                            ", and the default {provider} account is {}",
                            whose(of.as_deref())
                        ),
                        None => String::new(),
                    },
                    all.join(", ")
                );
            }
            return anyhow::anyhow!(
                "No {provider} account{} can be picked here; the others are: {}. Nothing was started.\n  \
                 Run one of them:       aas exec <account>\n  \
                 Pick among them all:   aas exec {provider} --anyway{}",
                self.owner.as_ref().map(|o| format!(" of {o}")).unwrap_or_default(),
                all.join(", "),
                if self.by_email { "\n  Always, for every one: aas owner --together" } else { "" }
            );
        }
        anyhow::anyhow!(
            "Every {provider} account is kept for a folder: {}. Nothing was started.\n  \
             Run one here once:  aas exec <account>\n  \
             Use it everywhere:  in its folder, aas here --shared <account>",
            kept.join(", ")
        )
    }
}

/// `of acme`, after the name of an account.
pub fn whose(owner: Option<&str>) -> String {
    owner.map_or("without an owner".to_string(), |owner| {
        format!("of {owner}")
    })
}

/// `aas owner`: whose the accounts are. aas does not go from one owner's to another's by itself.
pub fn owner(
    store: &AccountStore,
    account: Option<&str>,
    owner: Option<&str>,
    clear: bool,
) -> anyhow::Result<()> {
    let Some(word) = account else {
        let all = store.list(None)?;
        let mut owners: Vec<&str> = Vec::new();
        for owner in all.iter().filter_map(AccountRecord::owner) {
            if !owners.iter().any(|o| o.eq_ignore_ascii_case(owner)) {
                owners.push(owner);
            }
        }
        if owners.is_empty() {
            println!("No account has an owner, so aas picks among all of them.");
            if store.together() {
                ui::hint("keep accounts of different email domains apart:  aas owner --by-email");
            }
            ui::hint("say whose one is:  aas owner <account> <company or client>");
            return Ok(());
        }
        let list = |owner: Option<&str>| {
            let of = all
                .iter()
                .filter(|a| aas_core::model::same_owner(a.owner(), owner));
            let ids: Vec<_> = of.map(|a| format!("{}/{}", a.provider, a.name)).collect();
            ids.join(", ")
        };
        for owner in &owners {
            println!("{}  {}", ui::heading(owner), list(Some(owner)));
        }
        let rest = list(None);
        if !rest.is_empty() {
            println!("{}  {rest}", ui::dim("without an owner"));
        }
        if all
            .iter()
            .any(|a| a.said_owner().is_none() && a.owner().is_some())
        {
            println!(
                "Where you said nothing, an account is of the domain of its email. aas does not go from one owner's to \
                 another's by itself."
            );
            ui::hint("say it yourself:           aas owner <account> <company or client>");
            ui::hint("pick among all of them:    aas owner --together");
        }
        return Ok(());
    };
    let account = match accounts(store, &[word.to_string()], "aas owner") {
        Ok(mut found) => found.remove(0),
        Err(error) => {
            // The other way round: the first one is an owner that is known already.
            let all = store.list(None)?;
            let is_owner = all
                .iter()
                .any(|a| a.owner().is_some() && aas_core::model::same_owner(a.owner(), Some(word)));
            return Err(match owner {
                Some(second) if store.get_by_name(second)?.is_some() => {
                    let swapped = format!("aas owner {} {}", shell_arg(second), shell_arg(word));
                    if is_owner {
                        anyhow::anyhow!("The account comes first: {swapped}")
                    } else {
                        anyhow::anyhow!(
                            "{error}\n  The account comes first, then whose it is:  {swapped}"
                        )
                    }
                }
                _ => error,
            });
        }
    };
    let id = format!("{}/{}", account.provider, account.name);
    if clear {
        store.set_owner(&account.provider, &account.name, None)?;
        let now = store.get(&account.provider, &account.name)?;
        match now.as_ref().and_then(|account| account.owner()) {
            Some(domain) => ui::success(format!(
                "{id} is {} again, by its email",
                whose(Some(domain))
            )),
            None => ui::success(format!("{id} has no owner any more")),
        }
        return Ok(());
    }
    let Some(owner) = owner else {
        println!("{}", account.owner().unwrap_or("(none)"));
        return Ok(());
    };
    let owner = owner.trim();
    anyhow::ensure!(
        !owner.is_empty() && owner.chars().count() <= 40 && !owner.contains(char::is_control),
        "Not a name of an owner: {owner:?}. Take a short one, such as a company or client."
    );
    // As it was written first.
    let all = store.list(None)?;
    let known = all.iter().filter_map(AccountRecord::owner);
    let owner = { known }
        .find(|known| aas_core::model::same_owner(Some(known), Some(owner)))
        .unwrap_or(owner);
    store.set_owner(&account.provider, &account.name, Some(owner))?;
    ui::success(format!("{id} is {}", whose(Some(owner))));
    println!(
        "  aas now picks it only while the default {0} account is {1} too, or in a folder that names it.\n  \
         While it is the default, aas picks no {0} account that is not {1}.",
        account.provider,
        whose(Some(owner))
    );
    Ok(())
}

/// `aas owner --together` and `--by-email`
pub fn set_together(store: &AccountStore, together: bool) -> anyhow::Result<()> {
    // Nothing is kept if the rules cannot be read.
    let of_folders = kept_by_owner(store)?;
    store.set_together(together)?;
    if !together {
        ui::success("Accounts of different email domains are kept apart");
        return owner(store, None, None, false);
    }
    ui::success("aas no longer keeps accounts of different email domains apart");
    let said = store.list(None)?.iter().any(|a| a.owner().is_some());
    println!(
        "  It picks among all{}. Back: aas owner --by-email",
        if said { " that you gave no owner" } else { "" }
    );
    for (folder, provider, of) in of_folders {
        println!(
            "  Not for {provider} in {folder}, which you gave to accounts {}. Others there: aas exec <account> --anyway, or always: aas here --shared <account>",
            whose(of.as_deref())
        );
    }
    Ok(())
}

/// The folders that leave accounts of a provider they do not name out, for the owners of those they
/// name.
fn kept_by_owner(store: &AccountStore) -> anyhow::Result<Vec<(String, String, Option<String>)>> {
    let (rules, store) = (Rules::load()?, &store.apart());
    let mut kept = Vec::new();
    for folder in &rules.folders {
        for provider in aas_providers::all_providers() {
            let provider = provider.id();
            let Some(of) = FolderOwners::of(store, &rules, &folder.path, provider)? else {
                continue;
            };
            let mut accounts = store.list(Some(provider))?;
            accounts.retain(|account| !account.hidden);
            if accounts.iter().any(|account| !of.has(account.owner())) {
                kept.push((shown(&folder.path), provider.to_string(), of.name()));
            }
        }
    }
    Ok(kept)
}

/// The folders that name accounts of `provider`, which another account does not start in.
pub fn limited_folders(provider: &str) -> Option<String> {
    let rules = Rules::load().ok()?;
    let of = rules.folders.iter().filter(|folder| {
        let mut accounts = folder.accounts.iter();
        accounts.any(|entry| entry.provider.eq_ignore_ascii_case(provider))
    });
    let folders: Vec<_> = of.map(|folder| shown(&folder.path)).collect();
    (!folders.is_empty()).then(|| folders.join(", "))
}

/// The folders that keep an account for themselves, for `aas list`.
pub fn kept_folders(provider: &str, name: &str) -> Option<String> {
    let rules = Rules::load().ok()?;
    let folders = rules.kept_for(None, provider, name);
    let shown: Vec<_> = folders.iter().map(|folder| shown(&folder.path)).collect();
    (!shown.is_empty()).then(|| shown.join(" and "))
}

/// How a shell is taken off the account it was put on.
fn leave_shell(provider: &str) -> String {
    let home = crate::exec::agent_home_env(provider);
    if home == Some(aas_core::platform::AGY_HOME_ENV) {
        // No shell can do without its `HOME`.
        return "open a new terminal".to_string();
    }
    let mut vars = vec![crate::exec::agent_home_env(provider).unwrap_or_default()];
    if provider == "claude" {
        vars.push("CLAUDE_CODE_OAUTH_TOKEN");
    }
    format!("unset {}", vars.join(" "))
}

/// After a switch: a terminal that `aas export` has put on another account does not follow it.
pub fn warn_shell(store: &AccountStore, provider: &str, name: &str) -> anyhow::Result<()> {
    if let Some(other) = shell_account(store, provider)?.filter(|other| other != name) {
        ui::warn(format!(
            "this terminal stays on {provider}/{other}, which was exported in it. To follow the switch:  {}",
            leave_shell(provider)
        ));
    }
    Ok(())
}

/// After a switch: a folder that is for other accounts does not follow it. The switch is done, so
/// rules that cannot be read do not make it fail.
pub fn warn_folder(store: &AccountStore, provider: &str, name: &str) {
    let Ok(place) = Place::by_folder(store, provider) else {
        return;
    };
    let rule = if place.is_limited() {
        (!place.names(name)).then(|| place.described())
    } else if place.is_kept(name) {
        // `kept_folders` says that.
        None
    } else {
        place.instead_of(Some(name))
    };
    if let Some(rule) = rule {
        ui::warn(format!(
            "here `aas exec {provider}` still goes by the folder: {rule}. What runs here:  aas status"
        ));
    }
}

/// A run with `--anyway` says which rule it leaves aside.
pub fn say_anyway(store: &AccountStore, target: &str) -> anyhow::Result<()> {
    let provider = match store.get_by_name(target)? {
        Some(account) => account.provider,
        None => aas_core::naming::normalize_provider(target).unwrap_or_default(),
    };
    let place = Place::by_folder(store, &provider)?;
    let has_owner = |accounts: Vec<AccountRecord>| accounts.iter().any(|a| a.owner().is_some());
    if place.is_limited() {
        eprintln!(
            "aas: --anyway: this run is outside the rule of {}",
            place.described()
        );
    } else if store.get_by_name(target)?.is_none() && has_owner(store.list(Some(&provider))?) {
        eprintln!("aas: --anyway: accounts of every owner may be picked");
    }
    Ok(())
}

/// Every folder whose rule names an account.
pub fn folders_of(provider: &str, name: &str) -> Option<String> {
    let rules = Rules::load().ok()?;
    let folders = rules.folders.iter();
    let named = folders.filter(|folder| folder.accounts.iter().any(|e| e.is(provider, name)));
    let shown: Vec<_> = named.map(|folder| shown(&folder.path)).collect();
    (!shown.is_empty()).then(|| shown.join(" and "))
}

/// What runs in this folder and this terminal where that is not simply the active account.
pub fn in_use(
    store: &AccountStore,
    provider: &str,
    active: Option<&str>,
) -> anyhow::Result<Option<String>> {
    // A rule that the bare CLI does not keep to is no answer to what it runs with.
    let bare = bare_bins([provider]);
    let missed = bare.iter().find(|bin| !crate::shim::follows(bin));
    let rule = Place::by_folder(store, provider)?.instead_of(active);
    let rule = rule.map(|rule| match missed {
        Some(bin) => format!(
            "{rule} by `aas exec`, but plain `{bin}` {}",
            active.map_or("keeps its own login".to_string(), |active| format!(
                "is on {active}"
            ))
        ),
        None => rule,
    });
    let shell = shell_account(store, provider)?
        .filter(|name| Some(name.as_str()) != active || rule.is_some())
        .map(|name| format!("this terminal is on {name}"));
    let both: Vec<_> = rule.into_iter().chain(shell).collect();
    Ok((!both.is_empty()).then(|| both.join("; ")))
}

/// The account that `aas export`, or a session of aas, has put this shell on.
fn shell_account(store: &AccountStore, provider: &str) -> anyhow::Result<Option<String>> {
    let home = crate::exec::agent_home_env(provider)
        .and_then(|var| std::env::var(var).ok())
        .map(|raw| aas_core::platform::expand_home(&raw))
        .filter(|home| aas_core::platform::is_managed_home(home));
    let token = std::env::var("CLAUDE_CODE_OAUTH_TOKEN")
        .ok()
        .filter(|token| provider == "claude" && !token.is_empty());
    let accounts = store.list(Some(provider))?;
    let of_token = token.and_then(|token| {
        accounts.iter().find(|account| {
            aas_core::secure_store::get_secret(provider, &account.name)
                .and_then(|raw| crate::exec::claude_long_lived_token(&raw))
                .is_some_and(|stored| stored == token)
        })
    });
    let of_home = home.and_then(|home| {
        accounts.iter().find(|account| {
            same_folder(
                &aas_core::naming::profile_home(provider, &account.name),
                &home,
            )
        })
    });
    // Claude takes the token before what its home holds.
    Ok(of_token.or(of_home).map(|account| account.name.clone()))
}

/// Stop the bare CLI if its shell is on an account that this folder does not use. The wrapper would
/// otherwise leave the choice to the shell, which may have been made for another folder.
pub fn check_shell(store: &AccountStore, provider: &str) -> anyhow::Result<()> {
    let place = Place::by_folder(store, provider)?;
    if !place.is_limited() {
        return Ok(());
    }
    match shell_account(store, provider)? {
        Some(name) if !place.names(&name) => Err(place.wrong_shell(provider, &name)),
        _ => Ok(()),
    }
}

/// Follow a rename, so that the folder does not lose its account.
pub fn renamed(provider: &str, from: &str, to: &str) -> anyhow::Result<()> {
    if !Rules::load()?
        .folders
        .iter()
        .any(|folder| folder.accounts.iter().any(|e| e.is(provider, from)))
    {
        return Ok(());
    }
    Rules::change(|rules| {
        let entries = rules.folders.iter_mut().flat_map(|f| f.accounts.iter_mut());
        for entry in entries.filter(|entry| entry.is(provider, from)) {
            entry.name = to.to_string();
        }
    })
}

/// The accounts named by `words`: `client`, `claude/client` or `claude client`.
fn accounts(
    store: &AccountStore,
    words: &[String],
    command: &str,
) -> anyhow::Result<Vec<AccountRecord>> {
    let mut found = Vec::new();
    let mut provider: Option<String> = None;
    for word in words {
        if store.get_by_name(word)?.is_none() {
            if let Some(named) = normalize_provider(word) {
                anyhow::ensure!(
                    provider.is_none(),
                    "Name an account after {}: aas here <account>",
                    provider.unwrap_or_default()
                );
                provider = Some(named);
                continue;
            }
        }
        let (prefix, name) = match word.split_once('/') {
            Some((prefix, name)) if normalize_provider(prefix).is_some() => {
                (normalize_provider(prefix), name)
            }
            _ => (None, word.as_str()),
        };
        let wanted = provider.take().or(prefix);
        let named = store.get_by_name(name)?;
        if command.starts_with("aas here") {
            // An owner stands for the accounts it has now.
            let of = store.list(wanted.as_deref())?.into_iter();
            let of = of.filter(|a| a.owner().is_some());
            let (hidden, of): (Vec<_>, Vec<_>) = of
                .filter(|a| aas_core::model::same_owner(a.owner(), Some(name)))
                .partition(|a| a.hidden);
            if let Some(named) = &named {
                let others = of.iter().filter(|a| a.name != named.name);
                let others: Vec<_> = others.map(|a| a.name.as_str()).collect();
                anyhow::ensure!(
                    wanted.is_some() || others.is_empty(),
                    "{name} is an account, and also an owner with other accounts: {}. Name the accounts, this \
                     one as {}/{name}.",
                    others.join(", "),
                    named.provider
                );
            } else if !of.is_empty() || !hidden.is_empty() {
                let hidden: Vec<_> = hidden.iter().map(|a| a.name.as_str()).collect();
                let hidden = hidden.join(", ");
                anyhow::ensure!(
                    !of.is_empty(),
                    "Every account of {name} is hidden: {hidden}. To use one here, name it."
                );
                if !hidden.is_empty() {
                    ui::warn(format!(
                        "left out, as hidden: {hidden}. To use one here, name it too."
                    ));
                }
                found.extend(of);
                continue;
            }
        }
        let account =
            named.filter(|account| wanted.as_ref().is_none_or(|w| *w == account.provider));
        match account {
            Some(account) => found.push(account),
            None => {
                return Err(crate::names::not_found(
                    store,
                    command,
                    wanted.as_deref(),
                    name,
                ))
            }
        }
    }
    if let Some(provider) = provider {
        anyhow::bail!("Name the {provider} account too. See them with: aas list {provider}");
    }
    Ok(found)
}

/// One line for each provider that the folder limits, and for those it does not.
fn print_rule(store: &AccountStore, rules: &Rules, dir: &Path) -> anyhow::Result<Vec<String>> {
    let mut stored: Vec<String> = Vec::new();
    for account in store.list(None)? {
        if !stored.contains(&account.provider) {
            stored.push(account.provider);
        }
    }
    let mut limited = Vec::new();
    let mut lines = Vec::new();
    let mut open = Vec::new();
    for provider in aas_providers::all_providers()
        .iter()
        .map(|p| p.id().to_string())
    {
        let Some(folder) = rules.nearest(dir, &provider) else {
            if stored.contains(&provider) {
                open.push(provider);
            }
            continue;
        };
        for entry in &folder.accounts {
            if entry.provider != provider {
                continue;
            }
            let mut note = if store.get(&provider, &entry.name)?.is_none() {
                "no longer stored".to_string()
            } else if entry.shared {
                "also picked in other folders".to_string()
            } else {
                "picked only here".to_string()
            };
            if folder.path != dir {
                note.push_str(&format!(" (set for {})", shown(&folder.path)));
            }
            lines.push((provider.clone(), entry.name.clone(), note));
        }
        limited.push(provider);
    }
    let width = |of: fn(&(String, String, String)) -> &str| {
        lines
            .iter()
            .map(|l| of(l).chars().count())
            .max()
            .unwrap_or(0)
    };
    let (a, b) = (width(|l| &l.0), width(|l| &l.1));
    for (provider, name, note) in &lines {
        println!("  {provider:a$}  {name:b$}  {}", ui::dim(note));
    }
    let mut free = Vec::new();
    for provider in open {
        let accounts = store.list(Some(&provider))?;
        // As a start would pick.
        let place = Place::scoped(store, &provider, Scope::Here)?;
        if place.of_folder().is_none() {
            free.push(provider);
            continue;
        }
        let (picked, others): (Vec<_>, Vec<_>) = accounts
            .iter()
            .partition(|account| !account.hidden && place.leaves_out(&account.name).is_none());
        let others: Vec<_> = others.iter().map(|a| a.name.as_str()).collect();
        let (whose, others) = (whose(place.owner()), others.join(", "));
        println!(
            "  {}",
            ui::dim(&if picked.is_empty() {
                let default = match &place.default_of {
                    Some(of) => format!(" and the default one is {}", self::whose(of.as_deref())),
                    None => String::new(),
                };
                format!("{provider}: none is picked, as this is for accounts {whose}{default}. By its name one runs: {others}")
            } else {
                format!(
                    "{provider}: picked only among those {whose}. By its name also runs: {others}"
                )
            })
        );
        limited.push(provider);
    }
    let open = free;
    if !open.is_empty() {
        println!(
            "  {}",
            ui::dim(&format!("not limited here: {}", open.join(", ")))
        );
    }
    Ok(limited)
}

/// The CLIs of these providers that can keep to a folder by themselves.
fn bare_bins<'a>(providers: impl IntoIterator<Item = &'a str>) -> Vec<&'static str> {
    providers
        .into_iter()
        .filter(|provider| crate::shim::SHIMMABLE.contains(provider))
        .filter_map(crate::exec::agent_bin)
        .collect()
}

/// A rule that plain `claude` walks past looks kept and is not. So where that can be helped, and
/// nobody has said which of the two is wanted, no rule is made. Returns whether to set it up.
fn whole_rule(providers: &[&str], words: &[String], shared: &[String]) -> anyhow::Result<bool> {
    let miss: Vec<&str> = bare_bins(providers.iter().copied())
        .into_iter()
        .filter(|bin| !crate::shim::follows(bin) && crate::shim::shim_dir().join(bin).is_file())
        .collect();
    let (file, line) = crate::shim::path_line();
    if miss.is_empty() || cfg!(windows) || crate::shim::is_set_up(&file, &line, &miss) {
        return Ok(false);
    }
    let bins: Vec<_> = miss.iter().map(|bin| format!("`{bin}`")).collect();
    let (bins, file) = (bins.join(" and "), shown(&file));
    if let Some(answer) = agreed(&bins, &file)? {
        return Ok(answer);
    }
    let mut command = "aas here".to_string();
    for word in words {
        command.push_str(&format!(" {}", shell_arg(word)));
    }
    for word in shared {
        command.push_str(&format!(" --shared {}", shell_arg(word)));
    }
    anyhow::bail!(
        "Plain {bins} would not keep to this yet, only `aas exec` would. No rule was made; say which you want:\n  \
         Plain {bins} too:   {command} --setup      (once for all folders: adds a line to {file})\n  \
         Only `aas exec`:   {command} --exec-only"
    )
}

/// Whether the bare CLIs keep to the rule, and what is missing if not. `setup` adds it to the
/// shell's startup file.
fn print_bare(limited: &[String], setup: bool) -> anyhow::Result<()> {
    let bins = bare_bins(limited.iter().map(String::as_str));
    let (follow, miss): (Vec<&str>, Vec<&str>) =
        bins.iter().partition(|bin| crate::shim::follows(bin));
    let quoted = |bins: &[&str], before: &str| {
        let bins: Vec<_> = bins.iter().map(|b| format!("`{before}{b}`")).collect();
        bins.join(" and ")
    };
    let verb = |bins: &[&str], one, more| if bins.len() == 1 { one } else { more };
    if !follow.is_empty() {
        ui::success(format!(
            "plain {} {} to this as well",
            quoted(&follow, ""),
            verb(&follow, "keeps", "keep")
        ));
    }
    if miss.is_empty() {
        return Ok(());
    }
    let there = miss
        .iter()
        .all(|bin| crate::shim::shim_dir().join(bin).is_file());
    let (file, line) = crate::shim::path_line();
    let at = shown(&file);
    let possible = there && !cfg!(windows);
    let mut added = crate::shim::is_set_up(&file, &line, &miss);
    if possible && !added && setup {
        if !crate::shim::add_line(&file, &line)? {
            crate::shim::warn_not_first(&at);
            return Ok(());
        }
        added = true;
    }
    if possible && added {
        ui::success(format!(
            "plain {} {} to this as well in every new terminal ({at} puts aas first on PATH)",
            quoted(&miss, ""),
            verb(&miss, "keeps", "keep")
        ));
        ui::warn(format!(
            "not in this terminal yet, which started before. {}",
            match std::env::var("SHELL").ok().filter(|_| at_startup(&file)) {
                Some(shell) => format!("Start it afresh:  exec {}", shell_arg(&shell)),
                None => format!("Open a new one, or run:  {line}"),
            }
        ));
        return Ok(());
    }
    ui::warn(format!(
        "plain {} {} not keep to this yet, only {} {}",
        quoted(&miss, ""),
        verb(&miss, "does", "do"),
        quoted(&miss, "aas exec "),
        verb(&miss, "does", "do")
    ));
    if possible {
        ui::hint(format!(
            "set that up, once for all folders:  aas here --setup   (adds a line to {at})"
        ));
    }
    Ok(())
}

/// Whether an interactive shell that is not a login shell reads the file as well.
fn at_startup(file: &Path) -> bool {
    let login = [".bash_profile", ".bash_login", ".profile"];
    !login.iter().any(|name| file.ends_with(name))
}

/// Ask before a startup file is changed.
fn agreed(bins: &str, file: &str) -> anyhow::Result<Option<bool>> {
    Ok(ui::ask(&format!(
        "Let plain {bins} keep to this too? It adds one line to {file}."
    ))?)
}

pub fn run(
    store: &AccountStore,
    words: &[String],
    shared: &[String],
    clear: bool,
    list: bool,
    setup: bool,
    exec_only: bool,
) -> anyhow::Result<()> {
    if list {
        let rules = Rules::load()?;
        if rules.folders.is_empty() {
            println!("No folder has accounts of its own.");
            ui::hint("in a project folder:  aas here <account>...");
        }
        for folder in &rules.folders {
            let names: Vec<_> = folder
                .accounts
                .iter()
                .map(|e| {
                    let shared = if e.shared { " (shared)" } else { "" };
                    format!("{}/{}{shared}", e.provider, e.name)
                })
                .collect();
            println!(
                "{}  {}",
                ui::heading(&shown(&folder.path)),
                names.join(", ")
            );
        }
        return Ok(());
    }
    let dir = current_folder()?;
    if clear {
        let gone = Rules::change(|rules| {
            let before = rules.folders.len();
            rules
                .folders
                .retain(|folder| !same_folder(&folder.path, &dir));
            before != rules.folders.len()
        })?;
        if gone {
            ui::success(format!(
                "{} has no accounts of its own any more",
                shown(&dir)
            ));
        } else {
            ui::success(format!("{} had no accounts of its own", shown(&dir)));
        }
        let rules = Rules::load()?;
        if aas_providers::all_providers()
            .iter()
            .any(|provider| rules.nearest(&dir, provider.id()).is_some())
        {
            println!("Set for a folder above it, and so still in force:");
            print_rule(store, &rules, &dir)?;
        }
        return Ok(());
    }
    let own = accounts(store, words, "aas here")?;
    let shared_words = shared;
    let shared = accounts(store, shared, "aas here --shared")?;
    if own.is_empty() && shared.is_empty() {
        let rules = Rules::load()?;
        let any = aas_providers::all_providers()
            .iter()
            .any(|provider| rules.nearest(&dir, provider.id()).is_some());
        if setup {
            // For every folder: the providers that any of them limits.
            let mut all: Vec<String> = Vec::new();
            for entry in rules.folders.iter().flat_map(|folder| &folder.accounts) {
                if !all.contains(&entry.provider) {
                    all.push(entry.provider.clone());
                }
            }
            if all.is_empty() {
                // Useful without a rule too: plain `claude` then goes on when an account runs out.
                return crate::shim::install(&[], None, true);
            }
            // And those that are kept to the owners of these.
            let store = &store.apart();
            for account in store.list(None)? {
                if all.contains(&account.provider) {
                    continue;
                }
                for folder in &rules.folders {
                    let of = FolderOwners::of(store, &rules, &folder.path, &account.provider)?;
                    if of.is_some_and(|of| !of.has(account.owner())) {
                        all.push(account.provider);
                        break;
                    }
                }
            }
            all.iter()
                .for_each(|provider| crate::shim::ensure(provider));
            return print_bare(&all, true);
        }
        if !any {
            println!("{}: any account may be used here.", shown(&dir));
            ui::hint("keep it to some:         aas here <account>...");
            ui::hint("one used elsewhere too:  aas here --shared <account>");
            return Ok(());
        }
        println!("{} uses only:", shown(&dir));
        let limited = print_rule(store, &rules, &dir)?;
        print_bare(&limited, false)?;
        for provider in &limited {
            if let Err(error) = check_shell(store, provider) {
                ui::warn(error.to_string().replace(" Nothing was started.", ""));
            }
        }
        ui::hint("change: aas here <account>...   remove: aas here --clear   all folders: aas here --list");
        return Ok(());
    }

    let mut entries: Vec<Entry> = Vec::new();
    for (account, shared) in shared
        .into_iter()
        .map(|account| (account, true))
        .chain(own.into_iter().map(|account| (account, false)))
    {
        if !entries
            .iter()
            .any(|e| e.is(&account.provider, &account.name))
        {
            entries.push(Entry {
                provider: account.provider,
                name: account.name,
                shared,
            });
        }
    }
    let mut providers: Vec<&str> = Vec::new();
    for entry in &entries {
        if !providers.contains(&entry.provider.as_str()) {
            providers.push(&entry.provider);
            crate::shim::ensure(&entry.provider);
        }
    }
    let setup = setup || (!exec_only && whole_rule(&providers, words, shared_words)?);
    let rules = Rules::change(|rules| {
        let at = rules
            .folders
            .iter()
            .position(|f| same_folder(&f.path, &dir));
        let at = at.unwrap_or_else(|| {
            rules.folders.push(Folder {
                path: dir.clone(),
                accounts: Vec::new(),
            });
            rules.folders.len() - 1
        });
        // What is not mentioned stays: naming a Codex account does not free the Claude ones.
        let accounts = &mut rules.folders[at].accounts;
        accounts.retain(|old| !entries.iter().any(|new| new.provider == old.provider));
        accounts.extend(entries.iter().cloned());
        rules.clone()
    })?;
    ui::success(format!(
        "{} and everything below it uses only:",
        shown(&dir)
    ));
    let limited = print_rule(store, &rules, &dir)?;
    for provider in &limited {
        crate::shim::ensure(provider);
    }
    print_bare(&limited, setup)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(provider: &str, name: &str, shared: bool) -> Entry {
        Entry {
            provider: provider.into(),
            name: name.into(),
            shared,
        }
    }

    fn rules() -> Rules {
        Rules {
            version: 1,
            folders: vec![
                Folder {
                    path: "/w/client".into(),
                    accounts: vec![
                        entry("claude", "client", false),
                        entry("codex", "me.codex", true),
                    ],
                },
                Folder {
                    path: "/w/client/demo".into(),
                    accounts: vec![entry("claude", "demo", false)],
                },
            ],
        }
    }

    #[test]
    fn the_nearest_folder_that_names_the_provider_decides() {
        let rules = rules();
        let at = |dir: &str, provider: &str| {
            rules
                .nearest(Path::new(dir), provider)
                .map(|f| f.path.display().to_string())
        };
        assert_eq!(at("/w/client", "claude").as_deref(), Some("/w/client"));
        assert_eq!(
            at("/w/client/api/src", "claude").as_deref(),
            Some("/w/client")
        );
        assert_eq!(
            at("/w/client/demo/a", "claude").as_deref(),
            Some("/w/client/demo")
        );
        // The inner folder says nothing about Codex, so the outer one still holds.
        assert_eq!(
            at("/w/client/demo/a", "codex").as_deref(),
            Some("/w/client")
        );
        assert_eq!(at("/w/client-two", "claude"), None);
        assert_eq!(at("/w", "claude"), None);
        assert_eq!(at("/w/client", "grok"), None);
    }

    #[test]
    fn an_account_is_kept_for_its_folder_unless_shared() {
        let rules = rules();
        let kept = |dir: &str, provider: &str, name: &str| {
            !rules
                .kept_for(Some(Path::new(dir)), provider, name)
                .is_empty()
        };
        assert!(kept("/home", "claude", "client"));
        assert!(!kept("/w/client/api", "claude", "client"));
        assert!(!kept("/home", "codex", "me.codex"));
        assert!(!kept("/home", "claude", "other"));
    }

    #[test]
    fn a_place_leaves_out_what_is_not_its_own() {
        let limited = Place {
            only: Some(("~/w".into(), vec!["client".into()])),
            ..Place::default()
        };
        assert_eq!(limited.leaves_out("client"), None);
        assert_eq!(limited.leaves_out("home"), Some("not_for_this_folder"));
        assert!(limited.check("claude", "client").is_ok());
        assert!(limited.check("claude", "home").is_err());
        let open = Place {
            kept: vec![("client".into(), "~/w".into())],
            ..Place::default()
        };
        assert_eq!(open.leaves_out("client"), Some("kept_for_another_folder"));
        assert_eq!(open.leaves_out("home"), None);
        assert!(open.check("claude", "client").is_ok(), "named by hand");
    }
}
