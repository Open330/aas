//! `aas` CLI entry point. Command surface mirrors asx (see `docs/PARITY_SPEC.md` §A).
//! Includes storage, account management, same-provider exec, and the cross-provider proxy.

mod background;
mod candidates;
mod exec;
mod export;
mod here;
mod login;
mod names;
mod order;
mod render;
mod sessions;
mod setup;
mod shim;
#[cfg(all(test, unix))]
#[path = "../../../tests/test_program.rs"]
mod test_program;
mod ui;
mod update;

use aas_core::model::{sort_accounts, AccountSort, ProfileType};
use aas_core::naming::{normalize_provider, normalize_provider_key};
use aas_core::secure_store;
use aas_core::share::{describe_share, resolve_share_selection, ShareOpts};
use aas_core::store::AccountStore;
use aas_providers::{all_providers, get_adapter, Provider, Relation};
use clap::builder::styling::{AnsiColor, Styles};
use clap::{Args, Parser, Subcommand, ValueEnum};
use futures_util::future::join_all;
use render::UsageRow;
use std::collections::HashMap;

const STYLES: Styles = Styles::styled()
    .header(AnsiColor::Cyan.on_default().bold())
    .usage(AnsiColor::Cyan.on_default().bold())
    .literal(AnsiColor::Green.on_default())
    .placeholder(AnsiColor::BrightBlack.on_default());

const EXAMPLES: &str = "\
Examples:
  aas load                 store the logins your agent CLIs use now (start here)
  aas usage                cached usage for every account (`--fresh` for live)
  aas login claude work    add a Claude account as an isolated profile
  aas e work               run the agent under a profile
  aas login codex personal add a Codex account; a name is used once across providers
  aas switch personal      make a stored account active
  aas e personal claude    cross-provider: run Claude's UI on this backend";

#[derive(Parser)]
#[command(
    name = "aas",
    version,
    about = "Agent Account Switcher — multi-account switcher for LLM coding agents",
    styles = STYLES,
    after_help = EXAMPLES,
    propagate_version = true,
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args, Default, Clone)]
struct ShareArgs {
    /// Share nothing: conversations, skills, agents, hooks and settings of its own.
    #[arg(long)]
    isolated: bool,
    /// Share all of them with the other accounts (default).
    #[arg(long)]
    shared: bool,
    /// Share only these: sessions, skills, agents, hooks, settings (comma-separated).
    #[arg(long, value_name = "CATEGORIES")]
    share: Option<String>,
    /// Share all but these.
    #[arg(long, value_name = "CATEGORIES")]
    isolate: Option<String>,
}

impl ShareArgs {
    fn to_opts(&self) -> ShareOpts {
        ShareOpts {
            isolated: self.isolated,
            shared: self.shared,
            share: self.share.clone(),
            isolate: self.isolate.clone(),
        }
    }
    fn any(&self) -> bool {
        self.isolated || self.shared || self.share.is_some() || self.isolate.is_some()
    }
}

const EXEC_OPTIONS: &str = "\
aas's own options, before `--`; everything else goes to the agent:
      --pick active         run the provider's active account instead of picking one
      --pick spread         count the sessions open on each account (always: `aas spread on`)
      --fallback <ACCOUNT>  go on with this one when the quota runs out (repeatable)
      --anyway              run an account that the folder's rule leaves out (see `aas here`)
  -b, --bypass              start the agent without its permission questions
  -d, --debug               say what is started, and how
With another provider's agent, as in `aas exec work claude`:
  -s, --shared | -i, --isolated | --share <CATEGORIES> | --isolate <CATEGORIES>
      --keep-context        leave the agent's context size as it is

Examples:
  aas exec work                       aas exec claude --pick active
  aas exec claude -- --resume         aas exec work --fallback home";

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
enum SortMode {
    /// Account name, case-insensitive (default).
    #[default]
    Name,
    /// Account registration time, oldest first.
    Added,
    /// Preserve the accounts.json array order.
    Stored,
}

impl From<SortMode> for AccountSort {
    fn from(value: SortMode) -> Self {
        match value {
            SortMode::Name => Self::Name,
            SortMode::Added => Self::Added,
            SortMode::Stored => Self::Stored,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// List accounts per provider (or all). `-u` usage table, `-d` check stored credentials.
    #[command(visible_alias = "ls")]
    List {
        #[arg(value_name = "PROVIDER_OR_ACCOUNT")]
        provider: Option<String>,
        #[arg(short, long)]
        usage: bool,
        #[arg(short, long)]
        debug: bool,
        /// Account order within each provider.
        #[arg(long, value_enum, default_value_t)]
        sort: SortMode,
    },
    /// Usage table for every account (shorthand for `list -u`).
    #[command(visible_alias = "u")]
    Usage {
        #[arg(value_name = "PROVIDER_OR_ACCOUNT", conflicts_with = "only")]
        provider: Option<String>,
        /// The same as naming the provider, as `aas candidates` takes it.
        #[arg(long = "provider", id = "only", value_name = "PROVIDER", hide = true)]
        only: Option<String>,
        /// Emit machine-readable JSON (for aas-bar and other integrations).
        #[arg(long)]
        json: bool,
        /// Bypass the success cache; Claude long-lived probes can recheck backoff once per minute.
        #[arg(long)]
        fresh: bool,
        /// Account order within each provider.
        #[arg(long, value_enum, default_value_t)]
        sort: SortMode,
    },
    /// Rank account candidates using quota observations (not a model compatibility guarantee).
    Candidates {
        /// Only this provider's accounts, as with `--provider`.
        #[arg(value_name = "PROVIDER", conflicts_with = "provider")]
        only: Option<String>,
        #[arg(long)]
        provider: Option<String>,
        /// Exclude a stored account name; repeat for each attempted account.
        #[arg(long)]
        exclude: Vec<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        fresh: bool,
    },
    /// Show the active account(s).
    Status { provider: Option<String> },
    /// Print shell env for a profile (`eval "$(aas export <name>)"`), or `--all` for a
    /// portable credential bundle to migrate every account to another host.
    Export {
        /// Globally unique account name, or provider when followed by `account`.
        name: Option<String>,
        /// Optional account name for the `export <provider> <account>` form.
        account: Option<String>,
        /// Export every account + credential as a portable bundle (for `aas import`).
        #[arg(short = 'a', long)]
        all: bool,
        /// Encrypt the portable bundle with an age/scrypt passphrase.
        #[arg(long, visible_alias = "encrypted")]
        vault: bool,
        #[arg(long, value_enum, default_value_t = export::Shell::Posix)]
        shell: export::Shell,
        /// Write the bundle to a file (0600) instead of stdout.
        #[arg(short = 'o', long)]
        out: Option<std::path::PathBuf>,
    },
    /// Restore a JSON/encrypted vault bundle from `aas export --all` (file, or `-` for stdin).
    Import {
        /// Bundle path; encrypted age vaults are detected automatically.
        file: String,
    },
    /// Store the login an agent CLI uses now, or every CLI's, as a system profile.
    Load {
        provider: Option<String>,
        name: Option<String>,
        #[command(flatten)]
        share: ShareArgs,
    },
    /// Login and store a new isolated profile.
    Login {
        provider: Option<String>,
        name: Option<String>,
        #[arg(long)]
        long_lived: bool,
        /// Headless / no browser: use the provider's device-code flow (codex).
        #[arg(long, visible_alias = "headless")]
        device_auth: bool,
        /// API host for providers that run several (kimi: moonshot-ai | kimi-code | moonshot-cn).
        /// Keys are scoped to the platform that issued them.
        #[arg(long, value_name = "ID")]
        endpoint: Option<String>,
        /// Replace the login or key the account has, even by one of another workspace of the same
        /// email. The account's settings and sessions stay.
        #[arg(long)]
        replace: bool,
        #[command(flatten)]
        share: ShareArgs,
    },
    /// Switch the active credential.
    #[command(visible_alias = "s")]
    Switch {
        #[arg(value_name = "PROVIDER_OR_ACCOUNT")]
        provider: String,
        name: Option<String>,
    },
    /// Rename an account.
    Rename { from: String, to: String },
    /// Show, set or `--clear` the email `aas list` shows for an account. Sign-in fills it when the
    /// provider reports one; a Claude long-lived token never does.
    Email {
        name: String,
        address: Option<String>,
        /// Forget the recorded email.
        #[arg(long, conflicts_with = "address")]
        clear: bool,
    },
    /// Say whose an account is, such as a company's or a client's; list the owners without arguments.
    ///
    /// aas then never goes from one owner's account to another's by itself: not when it picks an
    /// account, and at the usage limit only after a yes. Where you say nothing, an account is of the
    /// domain of its email, if your accounts have different ones. Those with an address of a public
    /// mail service, as gmail.com, or no known email have no owner, and belong together.
    Owner {
        account: Option<String>,
        /// A short name: `aas owner work acme`
        owner: Option<String>,
        /// Forget whose it is.
        #[arg(long, conflicts_with = "owner", requires = "account")]
        clear: bool,
        /// Let emails of different domains say nothing: aas picks among all accounts that you gave no
        /// owner.
        #[arg(long, conflicts_with_all = ["account", "owner", "clear", "by_email"])]
        together: bool,
        /// Back to keeping accounts of different email domains apart.
        #[arg(long, conflicts_with_all = ["account", "owner", "clear"])]
        by_email: bool,
    },
    /// List the open sessions that aas started, and the account and folder of each.
    Sessions {
        provider: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Share new sessions out over your accounts, instead of starting all on the one with most quota.
    ///
    /// It is about `aas exec <provider>`, which then counts the sessions that are open on each
    /// account. An account that you name runs as before. Without `on` or `off`, say which it is.
    Spread {
        #[arg(value_parser = ["on", "off"])]
        state: Option<String>,
    },
    /// Ask whether plain `claude` and `codex` may start through aas, and show which accounts are kept
    /// apart. Nothing changes without a yes.
    Setup,
    /// Remove a stored account.
    #[command(visible_alias = "rm")]
    Remove {
        /// `[provider] <name>`
        args: Vec<String>,
        /// Do not ask. Needed where nobody can answer, as in a script.
        #[arg(long, short)]
        yes: bool,
    },
    /// Show/change profile sharing.
    Sharing {
        name: String,
        #[command(flatten)]
        share: ShareArgs,
    },
    /// Keep an account out of automatic picks (`aas exec <provider>`, `aas candidates`); it then
    /// runs only when named, e.g. `aas e <name>`.
    Hide {
        /// `[provider] <name>`
        #[arg(num_args = 1..=2, required = true)]
        args: Vec<String>,
    },
    /// Say which accounts this folder may use, and everything below it; show it without arguments.
    ///
    /// `aas exec claude`, and plain `claude` with the shim, then pick only among them, and another
    /// account does not start here. They are not picked in other folders, unless `--shared`.
    Here {
        /// The accounts, of one or more providers: `aas here client client.codex`
        #[arg(value_name = "ACCOUNT")]
        accounts: Vec<String>,
        /// An account for this folder that other folders may use as well (repeatable).
        #[arg(long, value_name = "ACCOUNT")]
        shared: Vec<String>,
        /// Let this folder use any account again.
        #[arg(long, conflicts_with_all = ["accounts", "shared", "list"])]
        clear: bool,
        /// Show every folder that has accounts of its own.
        #[arg(long, conflicts_with_all = ["accounts", "shared"])]
        list: bool,
        /// Make plain `claude` and `codex` keep to the folders too: add aas's wrappers to PATH in your
        /// shell's startup file. Needed once.
        #[arg(long, conflicts_with_all = ["clear", "list"])]
        setup: bool,
        /// Make the rule for `aas exec` alone: plain `claude` and `codex` do not keep to it.
        #[arg(long, conflicts_with_all = ["clear", "list", "setup"])]
        exec_only: bool,
        /// For the wrappers: may a shell that is already on an account run its CLI here?
        #[arg(long, value_name = "PROVIDER", hide = true, exclusive = true)]
        holds: Option<String>,
    },
    /// Let a hidden account be picked automatically again.
    Unhide {
        /// `[provider] <name>`
        #[arg(num_args = 1..=2, required = true)]
        args: Vec<String>,
    },
    /// Refresh (rotate) a stored credential.
    Refresh {
        #[arg(value_name = "PROVIDER_OR_ACCOUNT")]
        provider: String,
        name: Option<String>,
        #[arg(long = "no-login")]
        no_login: bool,
    },
    /// Run a profile, or a provider's best-paced account (`--pick active` for its active one).
    /// `--fallback <account>` (repeatable, before `--`) enables proxy HTTP 429 failover.
    #[command(visible_alias = "e", after_help = EXEC_OPTIONS)]
    Exec {
        /// An account, or a provider to pick the best-paced account of.
        name: String,
        /// `[agent] [options] [-- arguments for the agent]`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        rest: Vec<String>,
    },
    /// Standalone cross-provider proxy for `<name>`'s backend, targeting a `<frontend>` agent.
    Proxy { name: String, frontend: String },
    /// Print the active account for `<provider>`. Exits 1 when none is set.
    Active {
        #[arg(value_name = "PROVIDER")]
        provider: String,
    },
    /// Update the agent CLIs `exec` launches and prune the releases they superseded.
    Update {
        /// Providers to update (default: every installed agent CLI).
        #[arg(value_name = "PROVIDER")]
        providers: Vec<String>,
        /// Print what would run and be pruned, without changing anything.
        #[arg(long)]
        dry_run: bool,
        /// Keep superseded standalone releases (Codex `releases/`, Claude `versions/`).
        #[arg(long)]
        no_prune: bool,
    },
    /// Show, or with `--finish` complete, the move of state from the old `asx` directory.
    Migrate {
        /// Remove the old directory's link and Keychain items once no agent runs from it.
        #[arg(long)]
        finish: bool,
        /// Finish even while agents still run from the old directory; they lose their profile.
        #[arg(long, requires = "finish")]
        force: bool,
    },
    /// Put the bare provider CLI (`claude`, `codex`, …) on the active account.
    Shim {
        #[command(subcommand)]
        action: shim::ShimAction,
    },
}

#[tokio::main]
async fn main() {
    // Behave like a normal Unix CLI: exit quietly on a broken pipe (e.g. `aas export … | head`)
    // instead of panicking when a downstream reader goes away.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    move_state_dir();
    let store = AccountStore::open_default();
    let cli = match parse_cli_with_default_exec(&store) {
        Ok(cli) => cli,
        Err(error) => {
            ui::error(error);
            std::process::exit(1);
        }
    };
    if matches!(
        cli.command,
        Command::Exec { .. }
            | Command::Switch { .. }
            | Command::List { .. }
            | Command::Usage { json: false, .. }
            | Command::Candidates { json: false, .. }
    ) {
        setup::say_apart_once(&store);
    }
    let result = match cli.command {
        Command::List {
            provider,
            usage,
            debug,
            sort,
        } => {
            cmd_list(
                &store,
                provider.as_deref(),
                usage,
                debug,
                sort.into(),
                aas_providers::UsageCacheMode::PreferCache,
            )
            .await
        }
        Command::Usage {
            provider,
            only,
            json,
            fresh,
            sort,
        } => {
            let provider = provider.or(only);
            let cache_mode = if fresh {
                aas_providers::UsageCacheMode::Refresh
            } else {
                aas_providers::UsageCacheMode::PreferCache
            };
            if json {
                cmd_usage_json(&store, provider.as_deref(), sort.into(), cache_mode).await
            } else {
                cmd_list(
                    &store,
                    provider.as_deref(),
                    true,
                    false,
                    sort.into(),
                    cache_mode,
                )
                .await
            }
        }
        Command::Status { provider } => cmd_status(&store, provider.as_deref()).await,
        Command::Export {
            name,
            account,
            all,
            vault,
            shell,
            out,
        } => export::run(&store, name, account, all, vault, shell, out).await,
        Command::Import { file } => cmd_import(&store, &file),
        Command::Migrate { finish, force } => cmd_migrate(finish, force),
        Command::Load {
            provider,
            name,
            share,
        } => cmd_load(&store, provider, name, &share).await,
        Command::Login {
            provider,
            name,
            long_lived,
            device_auth,
            endpoint,
            replace,
            share,
        } => {
            cmd_login(
                &store,
                provider,
                name,
                long_lived,
                device_auth,
                endpoint.as_deref(),
                replace,
                &share,
            )
            .await
        }
        Command::Candidates {
            only,
            provider,
            exclude,
            json,
            fresh,
        } => candidates::run(&store, only.or(provider).as_deref(), &exclude, json, fresh).await,
        Command::Switch { provider, name } => cmd_switch(&store, &provider, name.as_deref()).await,
        Command::Rename { from, to } => cmd_rename(&store, &from, &to),
        Command::Email {
            name,
            address,
            clear,
        } => cmd_email(&store, &name, address.as_deref(), clear),
        Command::Owner {
            account,
            owner,
            clear,
            together,
            by_email,
        } => {
            if together || by_email {
                here::set_together(&store, together)
            } else {
                here::owner(&store, account.as_deref(), owner.as_deref(), clear)
            }
        }
        Command::Sessions { provider, json } => sessions::list(provider.as_deref(), json),
        Command::Spread { state } => sessions::set_spread(state.map(|state| state == "on")),
        Command::Setup => setup::run(&store),
        Command::Remove { args, yes } => cmd_remove(&store, &args, yes),
        Command::Sharing { name, share } => cmd_sharing(&store, &name, &share),
        Command::Hide { args } => cmd_set_hidden(&store, &args, true),
        Command::Here {
            accounts,
            shared,
            clear,
            list,
            setup,
            exec_only,
            holds,
        } => match holds {
            Some(provider) => {
                if let Err(error) = here::check_shell(&store, &provider) {
                    ui::error(error);
                    std::process::exit(shim::NOT_HERE);
                }
                Ok(())
            }
            None => here::run(&store, &accounts, &shared, clear, list, setup, exec_only),
        },
        Command::Unhide { args } => cmd_set_hidden(&store, &args, false),
        Command::Refresh {
            provider,
            name,
            no_login,
        } => cmd_refresh(&store, &provider, name.as_deref(), no_login).await,
        Command::Exec { name, rest } => exec::cmd_exec(&store, &name, &rest).await,
        Command::Proxy { name, frontend } => exec::cmd_proxy(&store, &name, &frontend).await,
        Command::Active { provider } => cmd_active(&store, &provider).await,
        Command::Update {
            providers,
            dry_run,
            no_prune,
        } => update::run(&providers, dry_run, no_prune).await,
        Command::Shim { action } => match action {
            shim::ShimAction::Install {
                providers,
                bin,
                setup,
            } => shim::install(&providers, bin.as_deref(), setup),
            shim::ShimAction::Uninstall { providers } => shim::uninstall(&providers),
            shim::ShimAction::Status => shim::status(),
        },
    };
    aas_providers::finish_renewals().await;
    warn_of_unreached_items();
    aas_providers::stop_if_asked().await;
    if let Err(e) = result {
        ui::error(e);
        std::process::exit(1);
    }
}

// ---- helpers ----

fn parse_cli_with_default_exec(store: &AccountStore) -> anyhow::Result<Cli> {
    let args = rewrite_default_exec_args(store, std::env::args_os().collect())?;
    let error = match Cli::try_parse_from(&args) {
        Ok(cli) => return Ok(cli),
        Err(error) => error,
    };
    let command = args.get(1).map(|word| word.to_string_lossy().into_owned());
    let command = match command.as_deref() {
        Some("exec" | "e") => "aas exec",
        Some("switch" | "s") => "aas switch",
        Some(typed)
            if error.kind() == clap::error::ErrorKind::InvalidSubcommand && !is_command(typed) =>
        {
            // The first word may be an account as well.
            let Some(accounts) = names::commands_for_near(store, "aas exec", typed)? else {
                error.exit()
            };
            if error
                .get(clap::error::ContextKind::SuggestedSubcommand)
                .is_some()
            {
                let _ = error.print();
                ui::hint(format!("or, for an account: {accounts}"));
            } else {
                ui::error(format!(
                    "Neither a command nor an account: {typed}. Did you mean {accounts}?"
                ));
            }
            std::process::exit(2);
        }
        _ => error.exit(),
    };
    if error.kind() != clap::error::ErrorKind::MissingRequiredArgument {
        error.exit();
    }
    let accounts = store.list(None)?;
    let names: Vec<_> = accounts
        .iter()
        .map(|account| aas_core::naming::shell_arg(&account.name))
        .collect();
    let Some(first) = names.first() else {
        error.exit()
    };
    ui::error(format!("Which account? For example: {command} {first}"));
    ui::hint(format!("stored: {}", names.join(", ")));
    if command == "aas exec" {
        ui::hint("or a provider, to let aas pick the account: aas exec claude");
    }
    ui::hint("what each has left: aas usage");
    std::process::exit(2);
}

/// Whether `word` names a subcommand or one of its aliases. Asked of clap rather than a list kept
/// beside it, so an account can never shadow a command the list forgot.
fn is_command(word: &str) -> bool {
    use clap::CommandFactory;
    word == "help"
        || Cli::command().get_subcommands().any(|command| {
            command.get_name() == word || command.get_all_aliases().any(|a| a == word)
        })
}

/// `aas exec -b work` is `aas exec work -b`: aas's own options may also come before the name.
fn options_after_name(args: &mut Vec<std::ffi::OsString>) {
    let mut end = 2;
    while let Some(option) = args.get(end).and_then(|value| value.to_str()) {
        end += match option {
            "-b" | "--bypass" | "-d" | "--debug" | "-i" | "--isolated" | "-s" | "--shared"
            | "--keep-context" | "--anyway" => 1,
            "--pick" | "--fallback" | "--share" | "--isolate" => 2,
            _ if ["--pick=", "--fallback=", "--share=", "--isolate="]
                .iter()
                .any(|with_value| option.starts_with(with_value)) =>
            {
                1
            }
            _ => break,
        };
    }
    let is_name = |value: &std::ffi::OsString| !value.to_string_lossy().starts_with('-');
    if end > 2 && args.get(end).is_some_and(is_name) {
        let name = args.remove(end);
        args.insert(2, name);
    }
}

fn rewrite_default_exec_args(
    store: &AccountStore,
    mut args: Vec<std::ffi::OsString>,
) -> anyhow::Result<Vec<std::ffi::OsString>> {
    let first = args
        .get(1)
        .and_then(|value| value.to_str())
        .filter(|value| !value.starts_with('-'));
    if let Some(candidate) = first {
        // A provider with accounts but no active one still runs: `exec` auto-picks among them.
        let pickable_provider = || -> anyhow::Result<bool> {
            Ok(normalize_provider(candidate)
                .map(|provider| store.list(Some(&provider)))
                .transpose()?
                .is_some_and(|accounts| !accounts.is_empty()))
        };
        if !is_command(candidate)
            && (store.resolve_run_target(candidate)?.is_some() || pickable_provider()?)
        {
            order::refuse(store, candidate, &args[2..])?;
            args.insert(1, "exec".into());
        }
    }
    // clap takes a `--` right after the exec target as its own separator and drops it, which
    // would hand the agent's arguments (`-d`, `-b`, a provider name) to aas's exec options. An
    // extra `--` survives as the first argument, where exec treats it as "forward the rest".
    let is_exec = args
        .get(1)
        .and_then(|value| value.to_str())
        .is_some_and(|value| value == "exec" || value == "e");
    if is_exec {
        options_after_name(&mut args);
    }
    if is_exec && args.get(3).is_some_and(|value| value == "--") {
        args.insert(3, "--".into());
    }
    Ok(args)
}

/// The stored account of `<provider> <name>` or `<name>`. `command` is only for the error.
fn resolve_provider_name(
    store: &AccountStore,
    command: &str,
    a: &str,
    b: Option<&str>,
) -> anyhow::Result<(String, String)> {
    if let Some(b) = b {
        let prov = normalize_provider(a).unwrap_or_else(|| a.to_lowercase());
        if store.get(&prov, b)?.is_none() {
            return Err(names::not_found(store, command, Some(a), b));
        }
        return Ok((prov, b.to_string()));
    }
    match store.get_by_name(a)? {
        Some(acct) => Ok((acct.provider, a.to_string())),
        None if normalize_provider(a).is_some() => {
            let accounts = store.list(normalize_provider(a).as_deref())?;
            let names: Vec<_> = accounts
                .iter()
                .map(|account| aas_core::naming::shell_arg(&account.name))
                .collect();
            anyhow::bail!(
                "Name the account too: <provider> <name>. Stored for {a}: {}. What each has left: aas usage {a}",
                if names.is_empty() { "none".to_string() } else { names.join(", ") }
            )
        }
        None => Err(names::not_found(store, command, None, a)),
    }
}

fn can_show_sharing(provider: &str, profile_type: Option<ProfileType>) -> bool {
    profile_type != Some(ProfileType::System)
        && matches!(
            normalize_provider_key(provider).as_str(),
            "claude" | "codex" | "grok" | "pi" | "agy"
        )
}

/// Fetch the live system credential for each provider concurrently.
async fn live_credentials(providers: &[Provider]) -> HashMap<String, Option<String>> {
    let futs = providers
        .iter()
        .map(|p| async move { (p.id().to_string(), p.current_credential().await) });
    join_all(futs).await.into_iter().collect()
}

// ---- commands ----

/// Say how to add an account while none is stored at all.
fn hint_first_account(store: &AccountStore) -> anyhow::Result<()> {
    if store.list(None)?.is_empty() {
        ui::hint("keep the logins you already use:  aas load");
        ui::hint("sign in to another account:       aas login <provider> <name>");
    }
    Ok(())
}

fn known_scope(store: &AccountStore, command: &str, typed: &str) -> anyhow::Result<()> {
    if get_adapter(typed).is_none() && store.get_by_name(typed)?.is_none() {
        return Err(names::not_found(store, command, None, typed));
    }
    Ok(())
}

async fn cmd_list(
    store: &AccountStore,
    provider: Option<&str>,
    usage: bool,
    debug: bool,
    sort: AccountSort,
    cache_mode: aas_providers::UsageCacheMode,
) -> anyhow::Result<()> {
    if let Some(typed) = provider {
        known_scope(store, if usage { "aas usage" } else { "aas list" }, typed)?;
    }
    let (provs, single_name) = aas_providers::resolve_scope(store, provider)?;
    let live = live_credentials(&provs).await;

    if usage {
        // Shared fetch path (also used by aas-bar): parallel usage for every account.
        let items =
            aas_providers::snapshot_sorted_with_cache(store, provider, sort, cache_mode).await?;
        background::refresh_stale(&items);
        let scope = provs.first().filter(|_| provider.is_some());
        let scope = scope.map(|p| p.id().to_string());
        // Rules and hidden accounts are found by the provider's own name.
        let provider = provider.map(normalize_provider_key);
        let ranked = match single_name {
            None => candidates::rank_items(
                store,
                provider.as_deref(),
                &[],
                items.clone(),
                Some(here::Scope::Here),
            )?,
            Some(_) => Vec::new(),
        };
        let rows: Vec<UsageRow> = items
            .into_iter()
            .map(|it| {
                let live_cred = live.get(&it.provider).and_then(|c| c.clone());
                let stored = secure_store::get_secret(&it.provider, &it.name);
                let current = matches!((&stored, &live_cred), (Some(s), Some(l)) if exec::same_credential(&it.provider, s, l));
                UsageRow {
                    note: ranked
                        .iter()
                        .find(|c| c.provider == it.provider && c.name == it.name)
                        .and_then(|c| match c.reason {
                            "hidden" => Some("hidden"),
                            "not_for_this_folder" => Some("not for this folder"),
                            "kept_for_another_folder" => Some("for another folder"),
                            _ => None,
                        }),
                    uncertain: it.uncertain,
                    provider: it.provider,
                    name: it.name,
                    email: it.email,
                    active: it.active,
                    current_in_system: current,
                    usage: it.usage,
                }
            })
            .collect();
        if rows.is_empty() {
            println!("(no accounts)");
            hint_first_account(store)?;
        } else {
            render::render_usage_table(&rows);
            candidates::print_next(store, &ranked).await?;
            sessions::print_open(&sessions::all(), scope.as_deref(), single_name.as_deref());
        }
        return Ok(());
    }

    // `-d` says whether a credential is stored and readable, never what it is: this output ends
    // up in scrollback, logs and bug reports.
    if debug {
        for p in &provs {
            let mut accts: Vec<_> = store
                .list(Some(p.id()))?
                .into_iter()
                .filter(|a| single_name.as_ref().is_none_or(|n| &a.name == n))
                .collect();
            sort_accounts(&mut accts, sort);
            if accts.is_empty() {
                continue;
            }
            println!("{}", ui::heading(&format!("{}:", p.id())));
            for a in &accts {
                let cred = match secure_store::get_secret_result(p.id(), &a.name) {
                    Ok(Some(raw)) => format!("(stored, {} bytes, not shown)", raw.len()),
                    Ok(None) => "(none)".into(),
                    Err(error) => format!("(unreadable: {error})"),
                };
                println!("   {} {}", a.name, ui::dim(&format!("→ {cred}")));
            }
        }
        return Ok(());
    }

    // Build display rows for the table.
    let mut rows: Vec<render::ListRow> = Vec::new();
    let mut named_empty = false;
    for p in &provs {
        let mut accts: Vec<_> = store
            .list(Some(p.id()))?
            .into_iter()
            .filter(|a| single_name.as_ref().is_none_or(|n| &a.name == n))
            .collect();
        sort_accounts(&mut accts, sort);
        if accts.is_empty() {
            if provider.is_some() && single_name.is_none() {
                named_empty = true;
            }
            continue;
        }
        let active = store.get_active(p.id())?;
        let live_cred = live.get(p.id()).and_then(|c| c.clone());
        for a in &accts {
            let stored = secure_store::get_secret(p.id(), &a.name);
            let current =
                matches!((&stored, &live_cred), (Some(s), Some(l)) if p.same_credential(s, l));
            let sharing = if current {
                render::Sharing::CurrentInSystem
            } else if !can_show_sharing(p.id(), a.profile_type) {
                render::Sharing::System
            } else {
                let txt = match a.share.as_deref() {
                    None => "shared: all".to_string(),
                    Some([]) => "isolated".to_string(),
                    Some(v) => format!("shared: {}", v.join(", ")),
                };
                render::Sharing::Categories(txt)
            };
            rows.push(render::ListRow {
                provider: p.id().to_string(),
                name: a.name.clone(),
                email: a.email.clone(),
                active: active.as_deref() == Some(a.name.as_str()),
                current_in_system: current,
                sharing,
                hidden: a.hidden,
                folder: here::kept_folders(p.id(), &a.name),
                owner: a.owner().map(String::from),
            });
        }
    }

    if rows.is_empty() {
        let msg = if named_empty {
            "(none)"
        } else {
            "(no accounts)"
        };
        println!("{}", ui::dim(msg));
        return hint_first_account(store);
    }
    render::render_list_table(&rows);
    Ok(())
}

/// Machine-readable usage for aas-bar / integrations: the same parallel fetch as the table,
/// serialized as a typed `{"accounts":[{provider,name,email,active,plan,planLabel,headline,
/// error,notes,meters:[…]}]}` contract.
async fn cmd_usage_json(
    store: &AccountStore,
    provider: Option<&str>,
    sort: AccountSort,
    cache_mode: aas_providers::UsageCacheMode,
) -> anyhow::Result<()> {
    let items =
        aas_providers::snapshot_sorted_with_cache(store, provider, sort, cache_mode).await?;
    background::refresh_stale(&items);
    println!("{}", serde_json::to_string(&usage_json_response(&items))?);
    Ok(())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct UsageJsonResponse<'a> {
    accounts: Vec<UsageJsonAccount<'a>>,
    provider_groups: Vec<UsageJsonProviderGroup<'a>>,
    worst_remaining_pct: Option<f64>,
    /// `worst_remaining_pct` comes from an uncertain reading alone; no confirmed one is as low.
    worst_remaining_uncertain: bool,
    /// The lowest confirmed reading: what is known to be running out.
    worst_confirmed_remaining_pct: Option<f64>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct UsageJsonProviderGroup<'a> {
    provider: &'a str,
    title: &'static str,
    accounts: Vec<UsageJsonAccount<'a>>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct UsageJsonAccount<'a> {
    provider: &'a str,
    name: &'a str,
    email: Option<&'a str>,
    active: bool,
    cached: bool,
    fetched_at_ms: Option<i64>,
    /// The meters are an older reading that may no longer hold.
    uncertain: bool,
    plan: Option<&'a str>,
    plan_label: Option<String>,
    headline: &'a str,
    error: Option<&'a str>,
    notes: &'a [String],
    meters: Vec<UsageJsonMeter<'a>>,
    remaining_pct: Option<f64>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct UsageJsonMeter<'a> {
    label: &'a str,
    used_pct: f64,
    reset_ms: Option<i64>,
}

/// Quota left on the tightest meter. A cached meter whose reset already passed measured an
/// earlier window, so it is left out rather than reported as that window's (often 0%) remainder.
fn remaining_pct(meters: &[aas_core::usage::Meter], now_ms: i64) -> Option<f64> {
    meters
        .iter()
        .filter(|meter| meter.reset_ms.is_none_or(|reset| reset > now_ms))
        .map(|meter| 100.0 - meter.used_pct.clamp(0.0, 100.0))
        .reduce(f64::min)
}

fn usage_json_account(item: &aas_providers::AccountUsage, now_ms: i64) -> UsageJsonAccount<'_> {
    UsageJsonAccount {
        provider: &item.provider,
        name: &item.name,
        email: item.email.as_deref(),
        active: item.active,
        cached: item.cached,
        fetched_at_ms: item.fetched_at_ms,
        uncertain: item.uncertain,
        plan: item.usage.plan.as_deref(),
        // Only a real plan gets a pretty label; long-lived tokens (plan=None) stay null so the
        // app falls back cleanly instead of chipping the raw headline.
        plan_label: item
            .usage
            .plan
            .as_ref()
            .map(|_| render::plan_label(&item.usage)),
        headline: &item.usage.headline,
        error: item.usage.error.as_deref(),
        notes: &item.usage.notes,
        meters: item
            .usage
            .meters
            .iter()
            .map(|meter| UsageJsonMeter {
                label: &meter.label,
                used_pct: meter.used_pct,
                reset_ms: meter.reset_ms,
            })
            .collect(),
        remaining_pct: remaining_pct(&item.usage.meters, now_ms),
    }
}

fn provider_title(provider: &str) -> &'static str {
    match provider {
        "claude" => "Claude",
        "codex" => "Codex",
        "zai" => "Zai",
        "kimi" => "Kimi",
        "grok" => "Grok",
        "cursor" => "Cursor",
        "pi" => "Pi",
        "agy" => "Antigravity",
        _ => "Other",
    }
}

fn usage_json_response(items: &[aas_providers::AccountUsage]) -> UsageJsonResponse<'_> {
    let now_ms = candidates::now_ms();
    let accounts = items
        .iter()
        .map(|item| usage_json_account(item, now_ms))
        .collect();
    let mut provider_groups: Vec<UsageJsonProviderGroup<'_>> = Vec::new();
    for item in items {
        if let Some(group) = provider_groups
            .last_mut()
            .filter(|group| group.provider == item.provider)
        {
            group.accounts.push(usage_json_account(item, now_ms));
        } else {
            provider_groups.push(UsageJsonProviderGroup {
                provider: &item.provider,
                title: provider_title(&item.provider),
                accounts: vec![usage_json_account(item, now_ms)],
            });
        }
    }
    let worst = |confirmed_only: bool| {
        items
            .iter()
            .filter(|item| !(confirmed_only && item.uncertain))
            .filter_map(|item| remaining_pct(&item.usage.meters, now_ms))
            .reduce(f64::min)
    };
    let worst_remaining_pct = worst(false);
    let worst_confirmed_remaining_pct = worst(true);
    UsageJsonResponse {
        accounts,
        provider_groups,
        worst_remaining_uncertain: worst_remaining_pct != worst_confirmed_remaining_pct,
        worst_confirmed_remaining_pct,
        worst_remaining_pct,
    }
}

/// Machine-readable half of `status`, for scripts and the generated shims: just the name on
/// stdout, or exit 1 so a caller can fall back without parsing anything.
async fn cmd_active(store: &AccountStore, provider: &str) -> anyhow::Result<()> {
    let key = normalize_provider_key(provider);
    let mut active = store.get_active(&key)?;
    if active.is_none() && std::env::var_os(shim::ASKS_ENV).is_some() {
        // Without an account the shim would run the bare CLI, past the folder's rule.
        let not_here = |why: String| -> ! {
            eprintln!("✗ {why}");
            std::process::exit(shim::NOT_HERE)
        };
        let place = match here::Place::by_folder(store, &key) {
            Ok(place) => place,
            Err(error) => not_here(error.to_string()),
        };
        let accounts = store.list(Some(&key))?;
        if place.is_limited() {
            active = accounts.into_iter().map(|account| account.name).next();
            if active.is_none() {
                not_here(place.none_left(&key).to_string());
            }
        } else if place.leaves_out_any() {
            // Nothing was switched to yet, so the bare CLI has the login it had: it may be one
            // that another folder keeps.
            let (kept, free): (Vec<_>, Vec<_>) = accounts
                .into_iter()
                .partition(|account| place.leaves_out(&account.name).is_some());
            let mut is_free = false;
            for account in &free {
                is_free |= exec::is_current_system_profile(&key, &account.name).await;
            }
            for account in kept {
                let may_be = if is_free {
                    exec::is_current_system_profile(&key, &account.name).await
                } else {
                    exec::may_be_signed_in_as(store, &key, &account.name).await
                };
                if may_be {
                    active = Some(account.name);
                    break;
                }
            }
        }
    }
    match active {
        Some(name) => {
            println!("{name}");
            Ok(())
        }
        None => {
            eprintln!("no active account for {key}");
            std::process::exit(1);
        }
    }
}

async fn cmd_status(store: &AccountStore, provider: Option<&str>) -> anyhow::Result<()> {
    let provs: Vec<String> = match provider {
        Some(p) => vec![normalize_provider_key(p)],
        None => all_providers().iter().map(|p| p.id().to_string()).collect(),
    };
    let mut rows: Vec<render::StatusRow> = Vec::new();
    let mut without = Vec::new();
    for prov in provs {
        let provider = prov.clone();
        let mut active = store.get_active(&provider)?;
        let mut current = "";
        if active.is_none() {
            // Nothing was switched to yet: the CLI uses the login it had, which `aas load` stored.
            for account in store.list(Some(&provider))? {
                if exec::is_current_system_profile(&provider, &account.name).await {
                    active = Some(account.name);
                    current = " (current in system)";
                    break;
                }
            }
        }
        if active.is_none() && store.list(Some(&prov))?.is_empty() {
            without.push(prov.clone());
        }
        let here = match here::in_use(store, &prov, active.as_deref()) {
            Ok(here) => here,
            Err(error) => Some(format!("unknown: {error}")),
        };
        rows.push(render::StatusRow {
            provider: prov,
            active: active.map(|name| format!("{name}{current}")),
            here,
        });
    }
    if without.len() < rows.len() {
        rows.retain(|row| !without.contains(&row.provider));
    } else {
        without.clear();
    }
    render::render_status_table(&rows);
    if !without.is_empty() {
        println!(
            "{}",
            ui::dim(&format!("no account: {}", without.join(", ")))
        );
    }
    Ok(())
}

/// Move state out of the old `asx` directory before anything opens the store.
fn move_state_dir() {
    match aas_core::migrate::ensure_config_dir() {
        Ok(Some(moved)) => eprintln!(
            "aas: moved state from {} to {}. The old path stays as a link for agents already \
             running from it; `aas migrate --finish` removes it once they exit.",
            moved.from.display(),
            moved.to.display()
        ),
        Ok(None) => {}
        Err(error) => eprintln!(
            "aas: could not move state to {}: {error}; still using {}",
            aas_core::platform::config_base_dir()
                .join(aas_core::platform::CONFIG_DIR_NAME)
                .display(),
            aas_core::platform::config_dir().display()
        ),
    }
}

fn cmd_migrate(finish: bool, force: bool) -> anyhow::Result<()> {
    use aas_core::migrate;
    let relinked = relink_codex_profiles();
    if relinked > 0 {
        println!(
            "{} {relinked} Codex profile(s) now keep their own skills/.system",
            ui::heading("skills:")
        );
    }
    println!(
        "{} {}",
        ui::heading("state:"),
        aas_core::platform::config_dir().display()
    );
    let Some(link) = migrate::legacy_link() else {
        if let Some(legacy) = aas_core::platform::legacy_config_dir().filter(|d| d.is_dir()) {
            if legacy != aas_core::platform::config_dir() {
                ui::warn(format!(
                    "{} also exists and is not used; remove it once nothing in it is needed.",
                    legacy.display()
                ));
                warn_stale_startup_files();
                return Ok(());
            }
        }
        if !warn_stale_startup_files() {
            ui::success("Nothing left from the old asx directory.");
        }
        return Ok(());
    };
    if finish {
        return match migrate::finish(force) {
            Ok(done) => {
                ui::success(format!(
                    "Removed {} (old Keychain items: {}, old Codex hook trust entries: {}).",
                    link.display(),
                    done.keychain_removed,
                    done.hook_trust_pruned
                ));
                warn_stale_startup_files();
                Ok(())
            }
            Err(migrate::FinishError::InUse(users)) => {
                print_legacy_users(&users);
                anyhow::bail!(
                    "{} agent(s) still run from {}; restart them, or pass --force",
                    users.len(),
                    link.display()
                )
            }
            Err(error) => Err(error.into()),
        };
    }
    let users = migrate::legacy_users();
    println!(
        "{} {} {}",
        ui::heading("old path:"),
        link.display(),
        ui::dim("(link kept for agents started before the move)")
    );
    print_legacy_users(&users);
    if users.is_empty() {
        println!("Nothing runs from it any more; `aas migrate --finish` removes it.");
    } else {
        println!("Restart them, then run `aas migrate --finish`.");
    }
    warn_stale_startup_files();
    Ok(())
}

/// Point at shell startup lines that still name the old directory. Only the location is shown:
/// startup files often hold secrets. Returns whether there were any.
pub(crate) fn warn_stale_startup_files() -> bool {
    let stale = aas_core::shell_startup::stale_references();
    if stale.is_empty() {
        return false;
    }
    ui::warn("shell startup files still name the old asx directory:");
    for reference in &stale {
        ui::hint(format!("{}:{}", reference.file.display(), reference.line));
    }
    ui::hint(format!(
        "change asx to aas in those paths, then open a new shell (state is in {}).",
        aas_core::platform::config_dir().display()
    ));
    true
}

/// Redo the shared-state links of every Codex profile, so a `skills` link left by an older aas
/// becomes a directory with a private `.system` without waiting for the profile's next launch.
/// Returns how many profiles were converted.
fn relink_codex_profiles() -> usize {
    let Ok(accounts) = AccountStore::open_default().list(None) else {
        return 0;
    };
    let mut converted = 0;
    for acct in accounts {
        if aas_core::naming::normalize_provider_key(&acct.provider) != "codex"
            || acct.profile_type == Some(aas_core::ProfileType::System)
        {
            continue;
        }
        let home = aas_core::naming::profile_home(&acct.provider, &acct.name);
        if !home.is_dir() {
            continue;
        }
        let was_link = std::fs::symlink_metadata(home.join("skills"))
            .is_ok_and(|m| m.file_type().is_symlink());
        aas_core::share::link_shared_state(&acct.provider, &home, false, acct.share.as_deref());
        let is_link = std::fs::symlink_metadata(home.join("skills"))
            .is_ok_and(|m| m.file_type().is_symlink());
        if was_link && !is_link {
            converted += 1;
        }
    }
    converted
}

fn print_legacy_users(users: &[aas_core::migrate::LegacyUser]) {
    // Everything an agent's shell started inherits its profile variable, so the list can run
    // to hundreds of processes; the first few show what to restart.
    const SHOWN: usize = 15;
    if !users.is_empty() {
        println!("{} {}", ui::heading("still running from it:"), users.len());
    }
    for user in users.iter().take(SHOWN) {
        let command: String = user.command.chars().take(100).collect();
        println!("  {} {}", ui::dim(&format!("{:>7}", user.pid)), command);
    }
    if users.len() > SHOWN {
        println!(
            "  {}",
            ui::dim(&format!("… and {} more", users.len() - SHOWN))
        );
    }
}

/// Say so when a stored login may not reach Claude Code, which reads its own Keychain item first.
fn warn_unreadable_claude_item(provider: &str, name: &str) {
    if secure_store::claude_own_item_is_unreadable(provider, name) {
        ui::warn(aas_providers::older_claude_item_warning(name));
    }
}

/// The same for the logins renewed since the last call, whichever part of aas renewed them.
fn warn_of_unreached_items() {
    for name in aas_providers::take_renewals_claude_misses() {
        ui::warn(aas_providers::older_claude_item_warning(&name));
    }
}

fn cmd_import(store: &AccountStore, src: &str) -> anyhow::Result<()> {
    // Restore a bundle produced by `aas export --all` (a file, or `-` for stdin).
    let data = if src == "-" {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::io::stdin().read_to_end(&mut bytes)?;
        bytes
    } else {
        std::fs::read(src)?
    };
    let bundle: aas_import::Bundle = if aas_import::is_encrypted_bundle(&data) {
        let passphrase = match std::env::var("AAS_VAULT_PASSPHRASE") {
            Ok(value) if !value.is_empty() => value,
            Ok(_) => anyhow::bail!("AAS_VAULT_PASSPHRASE cannot be empty"),
            Err(_) => rpassword::prompt_password("Vault passphrase: ")?,
        };
        aas_import::decrypt_bundle(&data, &passphrase)?
    } else {
        aas_import::parse_bundle(&data)?
    };
    if bundle.version != 1 {
        anyhow::bail!("unsupported bundle version: {}", bundle.version);
    }
    let report = aas_import::import_bundle(&bundle);
    ui::success(format!(
        "Imported {} accounts, {} credentials",
        report.accounts, report.credentials
    ));
    let mut stored = Vec::new();
    for account in &bundle.accounts {
        let (provider, name) = (&account.record.provider, &account.record.name);
        let id = format!("{provider}/{name}");
        let skipped = report.conflicts.iter().chain(&report.failed).any(|entry| {
            entry
                .strip_prefix(&id)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
        });
        if account.credential.is_some() && !skipped {
            warn_unreadable_claude_item(provider, name);
        }
        if !skipped {
            stored.push(id);
        }
    }
    if !report.conflicts.is_empty() {
        ui::warn("skipped, as the name is already used here:");
        for conflict in &report.conflicts {
            eprintln!("    {conflict}");
        }
    }
    if !report.without_credential.is_empty() {
        ui::hint(format!(
            "no credential in bundle for: {}",
            report.without_credential.join(", ")
        ));
    }
    if !report.failed.is_empty() {
        ui::warn(format!(
            "could not store credential for: {}",
            report.failed.join(", ")
        ));
    }
    if !report.conflicts.is_empty() || !report.failed.is_empty() {
        anyhow::bail!("import completed with errors");
    }
    if !stored.is_empty() {
        setup::after_a_login(store, &stored);
    }
    Ok(())
}

/// Where `aas load` puts a login that was given no name: into the account it certainly belongs to,
/// else under a new name. Fails if an account may be its own without that being certain, since
/// storing it there would replace what that account has.
async fn account_to_load_into(
    store: &AccountStore,
    adapter: aas_providers::Provider,
    email: Option<&str>,
    live: Option<&str>,
) -> anyhow::Result<String> {
    let derived = aas_core::naming::derive_account_name(email, adapter.id());
    let Some(live) = live else {
        return Ok(derived);
    };
    let mut unclear = None;
    let mut signed_out = None;
    for account in store.list(Some(adapter.id()))? {
        let same_email = match (&account.email, email) {
            (Some(a), Some(b)) if a.eq_ignore_ascii_case(b) => true,
            // Someone else's: if it has the derived name, the checks before storing say so.
            (Some(_), Some(_)) => continue,
            // Whose the account or the login is was never recorded.
            _ if account.name == derived => false,
            _ => continue,
        };
        if let Some(former) = adapter.relation_to_former(&account.name, live).await {
            match former {
                // A later account can have this very login.
                Relation::Same => {
                    signed_out.get_or_insert(account.name);
                }
                Relation::Unknown => {
                    unclear.get_or_insert(account.name);
                }
                // The new name is not free, and the checks before storing would let it be used.
                _ if account.name == derived => {
                    unclear.get_or_insert(account.name);
                }
                _ => {}
            }
            continue;
        }
        match adapter.relation(&account.name, live).await {
            Relation::Same => return Ok(account.name),
            Relation::Unknown => {
                unclear.get_or_insert(account.name);
            }
            // Handed over with `aas email`, perhaps.
            Relation::OtherPerson if same_email => {
                unclear.get_or_insert(account.name);
            }
            _ => {}
        }
    }
    match (signed_out, unclear) {
        (Some(name), _) => Ok(name),
        (None, None) => Ok(derived),
        (None, Some(name)) => {
            // Its name would not be enough then, and this says what is.
            login::reject_unknown_identity(adapter, &name, email, Some(live))?;
            anyhow::bail!(
                "could not tell whether the current {0} login is the one of {name}, which was left as \
                 it was. If it is, renew it with: aas load {0} {1}; otherwise store it under its own \
                 name: aas load {0} <new-name>",
                adapter.id(),
                aas_core::naming::shell_arg(&name)
            )
        }
    }
}

/// Refuse to put a login into an account that is of another workspace.
async fn reject_other_workspace(
    store: &AccountStore,
    adapter: aas_providers::Provider,
    name: &str,
    email: Option<&str>,
    live: Option<&str>,
) -> anyhow::Result<()> {
    let Some(live) = live else {
        return Ok(());
    };
    anyhow::ensure!(
        !login::is_of_another(store, adapter, name, email, live).await?,
        "the current {0} login is not the one of {name}: it is of another person, workspace or \
         organization, or another kind of credential. {name} was left as it was. Store this one \
         under its own name: aas load {0} <new-name>",
        adapter.id()
    );
    Ok(())
}

/// Refuse to store the current login under `name` if that would replace someone else's.
async fn check_load(
    store: &AccountStore,
    adapter: aas_providers::Provider,
    name: &str,
    email: Option<&str>,
    live: Option<&str>,
) -> anyhow::Result<()> {
    let signed_in = async { email.map(String::from) };
    login::reject_other_identity(adapter, name, signed_in, "load").await?;
    login::reject_unknown_identity(adapter, name, email, live)?;
    reject_other_workspace(store, adapter, name, email, live).await
}

async fn cmd_load(
    store: &AccountStore,
    provider: Option<String>,
    name: Option<String>,
    share: &ShareArgs,
) -> anyhow::Result<()> {
    if share.any() {
        anyhow::bail!("System profiles created by `aas load` cannot use --shared/--isolated/--share/--isolate.");
    }
    let targets: Vec<(String, Option<String>)> = match &provider {
        Some(p) => vec![(p.clone(), name.clone())],
        None => all_providers()
            .iter()
            .map(|p| (p.id().to_string(), None))
            .collect(),
    };
    let mut loaded = Vec::new();
    let mut refused_any = false;
    for (prov, explicit) in targets {
        let Some(adapter) = get_adapter(&prov) else {
            if provider.is_some() {
                if store.get_by_name(&prov).ok().flatten().is_some() {
                    ui::error(format!("\"{prov}\" is an account, not a provider."));
                    let name = aas_core::naming::shell_arg(&prov);
                    ui::hint(format!("activate it:   aas switch {name}"));
                    ui::hint(format!("run under it:  aas exec {name}"));
                    ui::hint(format!("shell env:     eval \"$(aas export {name})\""));
                } else {
                    ui::error(format!("Unknown provider: {prov}"));
                    ui::hint("providers: claude · codex · grok · zai · kimi · cursor · pi · agy");
                    ui::hint("`load` snapshots the currently logged-in credential, e.g.:  aas load codex");
                }
                std::process::exit(1);
            }
            continue;
        };
        let live = adapter.loadable_credential().await;
        // A scan snapshots sign-ins; a Grok key in the environment is loaded only when asked for.
        if provider.is_none() {
            let signed_in = adapter.current_credential().await;
            if signed_in.is_none() {
                continue;
            }
            if signed_in != live {
                ui::warn(format!(
                    "skipped {0}: a key in the environment hides its sign-in. Load the key by name \
                     (aas load {0} <name>), or unset it to load the sign-in",
                    adapter.id()
                ));
                refused_any = true;
                continue;
            }
        }
        if live
            .as_deref()
            .is_some_and(|live| adapter.is_signed_out(live))
        {
            if provider.is_none() {
                continue;
            }
            anyhow::bail!(
                "{0} is signed out, so there is no login to store",
                adapter.id()
            );
        }
        let email = adapter.current_email().await;
        let named = match &explicit {
            Some(name) => Ok(name.clone()),
            None => account_to_load_into(store, adapter, email.as_deref(), live.as_deref()).await,
        };
        // Also covers a derived name: `me@one.example` and `me@two.example` share one.
        let checked = match named {
            Ok(name) => check_load(store, adapter, &name, email.as_deref(), live.as_deref())
                .await
                .map(|()| name),
            Err(error) => Err(error),
        };
        let final_name = match checked {
            Ok(name) => name,
            Err(error) if provider.is_some() => return Err(error),
            Err(error) => {
                ui::warn(error);
                refused_any = true;
                continue;
            }
        };
        match adapter.load_current(&final_name, None).await {
            Ok(()) => {
                store.set_profile_type(adapter.id(), &final_name, ProfileType::System)?;
                ui::success(format!("Loaded {}/{}", adapter.id(), final_name));
                warn_unreadable_claude_item(adapter.id(), &final_name);
                loaded.push(format!("{}/{final_name}", adapter.id()));
            }
            Err(e) => {
                if provider.is_some() {
                    anyhow::bail!("Failed for {prov}: {e}");
                }
            }
        }
    }
    if provider.is_none() && loaded.is_empty() && !refused_any {
        ui::warn("No configured agents found to load.");
        ui::hint("sign in to one with: aas login <provider> <name>");
    }
    if !loaded.is_empty() {
        setup::after_a_login(store, &loaded);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn cmd_login(
    store: &AccountStore,
    provider: Option<String>,
    name: Option<String>,
    long_lived: bool,
    device_auth: bool,
    endpoint: Option<&str>,
    replace: bool,
    share: &ShareArgs,
) -> anyhow::Result<()> {
    // Resolve provider (explicit, or inferred from an existing account name).
    let (prov, name) = match (&provider, &name) {
        (Some(p), n) => (p.clone(), n.clone()),
        (None, _) => {
            ui::error("Specify a provider to log in.");
            ui::hint("providers:  claude · codex · grok · zai · kimi · pi · agy");
            ui::hint("example:    aas login claude work");
            std::process::exit(2);
        }
    };
    let Some(adapter) = get_adapter(&prov) else {
        // `login work claude` for `login claude work`.
        if let Some(meant) = name.as_deref().and_then(normalize_provider) {
            anyhow::bail!(
                "Unknown provider: {prov}. The provider comes before the name. Did you mean `aas login {meant} {}`?",
                aas_core::naming::shell_arg(&prov)
            );
        }
        if let Some(name) = name.as_deref() {
            let meant = names::near_provider(&prov).map_or(String::new(), |id| {
                format!(
                    " Did you mean `aas login {id} {}`?",
                    aas_core::naming::shell_arg(name)
                )
            });
            anyhow::bail!(
                "Unknown provider: {prov}.{meant} Providers: claude, codex, grok, zai, kimi, pi, agy"
            );
        }
        anyhow::bail!(
            "Unknown provider: {prov}. Give the provider, then a name for the account: aas login \
             claude {}. Providers: claude, codex, grok, zai, kimi, pi, agy",
            aas_core::naming::shell_arg(&prov)
        );
    };
    let share_sel = resolve_share_selection(&share.to_opts(), Some(adapter.id()))?;
    let system_home = match name.as_deref() {
        Some(account_name) => {
            store
                .get(adapter.id(), account_name)?
                .and_then(|account| account.profile_type)
                == Some(ProfileType::System)
        }
        None => false,
    };
    if system_home && share_sel.provided {
        anyhow::bail!(
            "System profiles cannot use --shared/--isolated/--share/--isolate during login."
        );
    }
    let is_new = match name.as_deref() {
        Some(name) => store.get(adapter.id(), name)?.is_none(),
        // Without a name the flow refuses one that exists.
        None => true,
    };
    // The flow removes them from this process, but the user's shell keeps them.
    let env_credential = adapter
        .credential_env()
        .into_iter()
        .find(|name| std::env::var(name).is_ok_and(|value| !value.is_empty()));
    let long_lived = long_lived && adapter == aas_providers::Provider::Claude;
    let final_name = login::run_login_flow(
        adapter,
        name.as_deref(),
        long_lived,
        device_auth,
        system_home,
        endpoint,
        replace,
    )
    .await?;
    if let Some(final_name) = final_name {
        store.set_profile_type(
            adapter.id(),
            &final_name,
            if system_home {
                ProfileType::System
            } else {
                ProfileType::Isolated
            },
        )?;
        if share_sel.provided {
            store.set_share(adapter.id(), &final_name, share_sel.value)?;
        }
        // API keys carry no identity, so an empty email is expected there.
        let email = store
            .get(adapter.id(), &final_name)?
            .and_then(|account| account.email);
        // The browser may have been signed in to another account than the name says.
        let of = email.as_ref().map(|email| format!(" as {email}"));
        let of = of.unwrap_or_default();
        ui::success(format!("Logged in: {}/{final_name}{of}", adapter.id()));
        warn_unreadable_claude_item(adapter.id(), &final_name);
        if email.is_none() && !adapter.takes_api_key_login() {
            ui::hint(format!(
                "the provider did not report whose account this is; record it with: aas email {} <address>",
                aas_core::naming::shell_arg(&final_name)
            ));
        }
        if is_new {
            hint_use_account(adapter, &final_name, long_lived, env_credential).await;
        } else if !system_home
            && !long_lived
            && adapter.login_command().is_some()
            && store.get_active(adapter.id())?.as_deref() == Some(final_name.as_str())
        {
            ui::hint(format!(
                "to use the new login outside aas too:  aas switch {} {}",
                adapter.id(),
                aas_core::naming::shell_arg(&final_name)
            ));
            if let Some(variable) = env_credential {
                ui::hint(format!(
                    "{variable} is set in this shell and hides stored logins: unset it first"
                ));
            }
        }
        if is_new {
            setup::after_a_login(store, &[format!("{}/{final_name}", adapter.id())]);
        }
    }
    Ok(())
}

/// A login leaves the agent's own CLI on the account it had, so say how to use the new one.
async fn hint_use_account(
    adapter: aas_providers::Provider,
    name: &str,
    long_lived: bool,
    env_credential: Option<String>,
) {
    let Some(cli) = adapter
        .login_command()
        .and_then(|command| command.into_iter().next())
    else {
        return;
    };
    let arg = aas_core::naming::shell_arg(name);
    ui::hint(format!("`{cli}` on its own does not use this account yet"));
    ui::hint(format!("for one session:  aas exec {arg}"));
    // A long-lived Claude token never reaches the native store, so a switch alone does nothing.
    if long_lived {
        return;
    }
    if let Some(variable) = env_credential {
        // `aas load` would store what the variable holds, and the CLI would go on using it.
        ui::hint(format!(
            "{variable} is set in this shell and hides stored logins: unset it before a switch"
        ));
    } else if let Some(load) = adapter.load_before_first_switch(name).await {
        ui::hint(format!(
            "store the login `{cli}` uses now, before the first switch:  {load}"
        ));
    }
    ui::hint(format!(
        "from now on:      aas switch {} {arg}",
        adapter.id()
    ));
}

async fn cmd_switch(store: &AccountStore, a: &str, b: Option<&str>) -> anyhow::Result<()> {
    let (prov, name) = resolve_provider_name(store, "aas switch", a, b)?;
    let Some(adapter) = get_adapter(&prov) else {
        anyhow::bail!("Unknown provider: {prov}");
    };
    let before = store.get_active(adapter.id())?;
    if let Some(owner) = adapter.switch_to(&name).await? {
        ui::success(format!(
            "Saved the login that was in use to {}/{owner}, which held an older copy",
            adapter.id()
        ));
    }
    ui::success(format!("Switched {} → {}", adapter.id(), name));
    if let Some(before) = before.filter(|before| *before != name) {
        ui::hint(format!(
            "it was {before}; back: aas switch {} {}\n  \
             a session that is open already may stay on {before}: quit it and start it again",
            adapter.id(),
            aas_core::naming::shell_arg(&before)
        ));
        let mut open = sessions::all();
        open.retain(|s| s.provider == adapter.id() && s.account == before);
        if !open.is_empty() {
            ui::hint(format!(
                "{} open on {before}: {}",
                sessions::sessions_are(open.len()),
                sessions::folders(&open)
            ));
        }
    }
    here::warn_shell(store, adapter.id(), &name)?;
    if store.list(Some(adapter.id()))?.len() > 1 {
        shim::hint_set_up(adapter.id());
    }
    if let Some(folders) = here::kept_folders(&prov, &name) {
        ui::hint(format!(
            "it is kept for {folders}, so elsewhere another account is started unless you name it"
        ));
    }
    Ok(())
}

fn cmd_rename(store: &AccountStore, from: &str, to: &str) -> anyhow::Result<()> {
    let Some(account) = store.get_by_name(from)? else {
        return Err(names::not_found(
            store,
            "aas rename {} <new name>",
            None,
            from,
        ));
    };
    let provider_key = normalize_provider_key(&account.provider);
    let _lifecycle =
        aas_core::keyed_lock::acquire("credential-lifecycle", &provider_key).map_err(|error| {
            anyhow::anyhow!("could not acquire {provider_key} lifecycle lock: {error}")
        })?;
    store.rename(from, to)?;
    here::renamed(&account.provider, from, to)?;
    sessions::renamed(&account.provider, from, to);
    aas_core::usage_cache::invalidate(&format!("{}/{from}", account.provider));
    aas_core::usage_cache::invalidate(&format!("{}/{to}", account.provider));
    ui::success(format!("Renamed {from} → {to}"));
    Ok(())
}

fn cmd_email(
    store: &AccountStore,
    name: &str,
    address: Option<&str>,
    clear: bool,
) -> anyhow::Result<()> {
    let Some(account) = store.get_by_name(name)? else {
        return Err(names::not_found(store, "aas email", None, name));
    };
    let id = format!("{}/{name}", account.provider);
    if clear {
        store.set_email(&account.provider, name, None)?;
        ui::success(format!("Cleared the email of {id}"));
    } else if let Some(address) = address {
        let address = address.trim();
        let valid = address.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty() && !domain.is_empty() && !domain.contains('@')
        }) && !address.contains(char::is_whitespace);
        if !valid {
            anyhow::bail!("Not an email address: {address:?}");
        }
        store.set_email(&account.provider, name, Some(address.to_string()))?;
        ui::success(format!("{id} is {address}"));
    } else {
        match account.email {
            Some(email) => println!("{email}"),
            None => anyhow::bail!(
                "No email recorded for {id}; set it: aas email {} <address>",
                aas_core::naming::shell_arg(name)
            ),
        }
    }
    Ok(())
}

/// A stored login may be the only copy, so a slip must not delete it: a yes, or `--yes`.
fn confirm_removal(store: &AccountStore, provider: &str, name: &str) -> anyhow::Result<()> {
    let active = store.get_active(provider)?.as_deref() == Some(name);
    let is = match here::folders_of(provider, name) {
        Some(folders) => format!("{provider}/{name} is the account of {folders}. "),
        None if active => format!("{provider}/{name} is the active {provider} account. "),
        None => String::new(),
    };
    if let Some(yes) = ui::ask(&format!(
        "{is}Remove the login of {provider}/{name} from aas? To have it back you sign in again."
    ))? {
        anyhow::ensure!(yes, "Nothing was removed.");
        return Ok(());
    }
    anyhow::bail!(
        "{is}Nothing was removed: to have {provider}/{name} back you would have to sign in again.\n  \
         Remove it all the same:             aas remove {provider} {0} --yes\n  \
         Only keep it from automatic picks:  aas hide {0}",
        aas_core::naming::shell_arg(name)
    )
}

fn cmd_remove(store: &AccountStore, args: &[String], yes: bool) -> anyhow::Result<()> {
    let (prov, name) = match args {
        [name] => {
            let Some(acct) = store.get_by_name(name)? else {
                return Err(names::not_found(store, "aas remove", None, name));
            };
            (acct.provider, name.clone())
        }
        [prov, name] => (normalize_provider_key(prov), name.clone()),
        _ => anyhow::bail!("Usage: aas remove [provider] <name>"),
    };
    // Asked before the lock is taken: every start and renewal of the provider waits for that.
    let login = || secure_store::get_secret(&prov, &name);
    let asked = (!yes && store.get(&prov, &name)?.is_some()).then(login);
    if asked.is_some() {
        confirm_removal(store, &prov, &name)?;
    }
    let provider_key = normalize_provider_key(&prov);
    let _lifecycle =
        aas_core::keyed_lock::acquire("credential-lifecycle", &provider_key).map_err(|error| {
            anyhow::anyhow!("could not acquire {provider_key} lifecycle lock: {error}")
        })?;
    let mut cleaned = false;
    match secure_store::cleanup_quarantines(&prov, &name) {
        Ok(count) if count > 0 => {
            cleaned = true;
            ui::success(format!(
                "Cleaned {count} deferred profile tombstone(s) for {prov}/{name}"
            ));
        }
        Ok(_) => {}
        Err(error) => ui::warn(format!("Deferred cleanup is still blocked: {error}")),
    }
    let Some(acct) = store.get(&prov, &name)? else {
        // Asked again to clean up what an earlier removal had to leave.
        anyhow::ensure!(
            cleaned,
            names::not_found(store, "aas remove", args.first().map(String::as_str), &name)
        );
        return Ok(());
    };
    // Stored or signed in to again since the question.
    anyhow::ensure!(
        yes || asked == Some(login()),
        "Nothing was removed: the login of {prov}/{name} has changed in the meantime. Run it again."
    );
    let home = aas_core::naming::profile_home(&prov, &name);
    if cfg!(windows) && home.is_dir() {
        // A session that was killed may have left a change to a shared file only here.
        aas_core::share::link_shared_state(&prov, &home, false, acct.share.as_deref());
        if aas_core::share::has_unshared_changes(&prov, &home) {
            anyhow::bail!(
                "{prov}/{name} was not removed: its folder has changes to shared files that the normal installation does not have, such as files named *.aas-kept-*. Move or delete them, then run this again: {}",
                home.display()
            );
        }
    }

    // Asked while its login is still there to compare with.
    let left = get_adapter(&prov).and_then(|adapter| adapter.left_after_removing(&name));
    let quarantine = secure_store::quarantine_secret(&prov, &name)?;
    match store.remove(&prov, &name) {
        Ok(true) => {
            if let Err(cleanup) = quarantine.commit() {
                ui::warn(format!(
                    "Removed {prov}/{name}; {cleanup}. Retry `aas remove {prov} {}` after open files close.",
                    aas_core::naming::shell_arg(&name)
                ));
            } else {
                ui::success(format!("Removed {prov}/{name}"));
                ui::hint(format!(
                    "to have it back, sign in again: aas login {prov} {}",
                    aas_core::naming::shell_arg(&name)
                ));
            }
            if let Err(error) = secure_store::delete_claude_own_item(&prov, &name) {
                ui::warn(format!(
                    "Claude Code's own login for this profile may still be in the Keychain ({error}). \
                     In a terminal on that Mac, delete it with: {}",
                    aas_providers::delete_claude_item_command(&name)
                ));
            }
            if let Some(give_up) = left {
                ui::hint(format!(
                    "outside aas, {prov} {} signed in with that login, of which aas has no copy \
                     now, so `aas switch` will not replace it. {}If you no longer need it, {give_up}",
                    if prov == "claude" {
                        "may still be"
                    } else {
                        "is still"
                    },
                    if prov == "claude" {
                        "If you are not sure whose it is, keep it with: aas load claude \
                         <new-name>. "
                    } else {
                        ""
                    }
                ));
            }
        }
        Ok(false) => {
            let rollback = quarantine.rollback().err();
            anyhow::bail!(
                "Account disappeared during removal: {prov}/{name}; credential rollback={rollback:?}"
            );
        }
        Err(error) => {
            let rollback = quarantine.rollback().err();
            anyhow::bail!(
                "Could not remove {prov}/{name}: {error}; credential rollback={rollback:?}"
            );
        }
    }
    aas_core::usage_cache::invalidate(&format!("{prov}/{name}"));
    Ok(())
}

fn cmd_set_hidden(store: &AccountStore, args: &[String], hidden: bool) -> anyhow::Result<()> {
    let account = match args {
        [name] => store.get_by_name(name)?,
        [provider, name] => store.get(&normalize_provider_key(provider), name)?,
        _ => anyhow::bail!(
            "Usage: aas {} [provider] <name>",
            if hidden { "hide" } else { "unhide" }
        ),
    };
    let Some(account) = account else {
        let (provider, name) = match args {
            [provider, name] => (Some(provider.as_str()), name),
            _ => (None, &args[0]),
        };
        let command = if hidden { "aas hide" } else { "aas unhide" };
        return Err(names::not_found(store, command, provider, name));
    };
    let id = format!("{}/{}", account.provider, account.name);
    if account.hidden == hidden {
        ui::success(format!(
            "{id} is already {}",
            if hidden { "hidden" } else { "visible" }
        ));
        return Ok(());
    }
    store.set_hidden(&account.provider, &account.name, hidden)?;
    if hidden {
        ui::success(format!(
            "Hid {id}: automatic picks skip it; run it with `aas e {}`",
            aas_core::naming::shell_arg(&account.name)
        ));
        if store.get_active(&account.provider)?.as_deref() == Some(account.name.as_str()) {
            ui::warn(format!(
                "{id} is still the active {} account; `aas switch` to another to stop using it by default",
                account.provider
            ));
        }
    } else {
        ui::success(format!("{id} can be picked automatically again"));
    }
    Ok(())
}

fn cmd_sharing(store: &AccountStore, name: &str, share: &ShareArgs) -> anyhow::Result<()> {
    let Some(acct) = store.get_by_name(name)? else {
        return Err(names::not_found(store, "aas sharing", None, name));
    };
    if !matches!(
        normalize_provider_key(&acct.provider).as_str(),
        "claude" | "codex" | "grok" | "pi" | "agy"
    ) {
        anyhow::bail!(
            "Sharing is only available for agent profiles (claude, codex, grok, pi, agy)."
        );
    }
    if acct.profile_type == Some(ProfileType::System) {
        anyhow::bail!(
            "{0}/{name} was stored by `aas load` and always shares everything with {0}'s own home. For \
             an account that keeps to itself, sign in under a new name: aas login {0} <name> --isolated",
            acct.provider
        );
    }
    let sel = resolve_share_selection(&share.to_opts(), Some(&acct.provider))?;
    if sel.provided {
        store.set_share(&acct.provider, name, sel.value.clone())?;
        ui::success(format!("Updated sharing for {}/{name}", acct.provider));
        // Apply now rather than on the next launch: links the new setting no longer covers are
        // removed (real data is never touched) and newly shared ones are created. Only a home
        // that already exists — a profile never launched gets its links on first launch.
        let home = aas_core::naming::profile_home(&acct.provider, name);
        if home.is_dir() {
            aas_core::share::link_shared_state(&acct.provider, &home, false, sel.value.as_deref());
        }
    }
    let cur = store.get(&acct.provider, name)?;
    let share = cur.as_ref().and_then(|account| account.share.as_deref());
    println!(
        "{}/{name}: {}",
        acct.provider,
        describe_share(share, Some(&acct.provider))
    );
    if cfg!(windows) && acct.provider == "agy" {
        ui::hint("On Windows an agy account keeps its own state.");
    }
    let home = aas_core::naming::profile_home(&acct.provider, name);
    let kept = aas_core::share::kept_entries(&acct.provider, &home, share);
    if !kept.is_empty() {
        ui::hint(format!(
            "The account has its own {}, which aas does not replace. To share it, move it out of {} and start the account again.",
            kept.join(", "),
            home.display()
        ));
    }
    Ok(())
}

async fn cmd_refresh(
    store: &AccountStore,
    a: &str,
    b: Option<&str>,
    no_login: bool,
) -> anyhow::Result<()> {
    let (prov, name) = resolve_provider_name(store, "aas refresh", a, b)?;
    let Some(adapter) = get_adapter(&prov) else {
        anyhow::bail!("Unknown provider: {prov}");
    };
    let r = adapter.refresh(&name).await;
    aas_providers::stop_if_asked().await;
    if r.ok {
        ui::success(format!("{name}: {}", r.message));
        return Ok(());
    }
    let sign_in = r.needs_relogin && !no_login;
    let message = match r.message.split_once(". Sign in again: ") {
        Some((reason, _)) if sign_in => reason, // which happens right below
        _ => &r.message,
    };
    ui::error(format!("{name}: {message}"));
    if sign_in {
        let account = store.get(&prov, &name)?;
        let system_home = account.and_then(|item| item.profile_type) == Some(ProfileType::System);
        let relogged =
            login::run_login_flow(adapter, Some(&name), false, false, system_home, None, false)
                .await?;
        if relogged.is_some() {
            warn_unreadable_claude_item(&prov, &name);
            return Ok(());
        }
        anyhow::bail!("refresh failed and re-login was not completed");
    }
    anyhow::bail!("refresh failed");
}

#[cfg(test)]
mod tests {
    use super::*;
    use aas_core::model::AccountRecord;

    fn test_store() -> (AccountStore, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("aas-cli-test-{}", uuid::Uuid::new_v4()));
        (AccountStore::at(&dir), dir)
    }

    #[test]
    fn existing_account_is_rewritten_to_default_exec() {
        let (store, dir) = test_store();
        store.add(AccountRecord::new("codex", "work")).unwrap();
        let args = vec!["aas".into(), "work".into(), "--".into(), "--version".into()];

        let rewritten = rewrite_default_exec_args(&store, args).unwrap();
        assert_eq!(rewritten[1], "exec");
        assert_eq!(rewritten[2], "work");
        let parsed = Cli::try_parse_from(rewritten).unwrap();
        match parsed.command {
            Command::Exec { name, rest } => {
                assert_eq!(name, "work");
                assert_eq!(rest, ["--", "--version"]);
            }
            _ => panic!("expected exec command"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn arguments_after_the_separator_reach_the_agent() {
        let (store, dir) = test_store();
        for argv in [
            ["aas", "exec", "work", "--", "-d", "claude"],
            ["aas", "e", "work", "--", "-d", "claude"],
        ] {
            let args = argv.iter().map(Into::into).collect();
            let rewritten = rewrite_default_exec_args(&store, args).unwrap();
            let Command::Exec { rest, .. } = Cli::try_parse_from(rewritten).unwrap().command else {
                panic!("expected exec command");
            };
            let parsed = aas_core::execargs::parse_exec_args(&rest, false, Some("codex")).unwrap();
            assert!(!parsed.debug);
            assert_eq!(parsed.forward_args, ["-d", "claude"]);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_provider_name_is_rewritten_to_its_active_account() {
        let (store, dir) = test_store();
        store.add(AccountRecord::new("codex", "work")).unwrap();
        store.set_active("codex", "work").unwrap();
        let args = vec!["aas".into(), "codex".into()];

        let rewritten = rewrite_default_exec_args(&store, args).unwrap();
        assert_eq!(rewritten[1], "exec");
        assert_eq!(rewritten[2], "codex");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_provider_with_accounts_but_no_active_one_is_rewritten_for_auto_pick() {
        let (store, dir) = test_store();
        let args = vec!["aas".into(), "codex".into()];
        let rewritten = rewrite_default_exec_args(&store, args.clone()).unwrap();
        assert_eq!(rewritten.len(), 2, "no accounts: left alone");

        store.add(AccountRecord::new("codex", "work")).unwrap();
        let rewritten = rewrite_default_exec_args(&store, args).unwrap();
        assert_eq!(rewritten[1], "exec");
        assert_eq!(rewritten[2], "codex");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn known_commands_and_unknown_names_are_not_rewritten() {
        let (store, dir) = test_store();
        // An account named like a command must not take the command over.
        store.add(AccountRecord::new("codex", "shim")).unwrap();
        store.add(AccountRecord::new("codex", "rm")).unwrap();
        for candidate in ["list", "shim", "active", "email", "rm", "help", "unknown"] {
            let args = vec!["aas".into(), candidate.into()];
            let rewritten = rewrite_default_exec_args(&store, args).unwrap();
            assert_eq!(rewritten.len(), 2);
            assert_eq!(rewritten[1], candidate);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn export_accepts_provider_and_account_positionals() {
        let parsed =
            Cli::try_parse_from(["aas", "export", "zai", "work", "--shell", "fish"]).unwrap();
        match parsed.command {
            Command::Export {
                name,
                account,
                shell: export::Shell::Fish,
                ..
            } => {
                assert_eq!(name.as_deref(), Some("zai"));
                assert_eq!(account.as_deref(), Some("work"));
            }
            _ => panic!("expected two-positional export"),
        }
    }

    #[test]
    fn account_sort_defaults_to_name_and_accepts_alternatives() {
        let parsed = Cli::try_parse_from(["aas", "list"]).unwrap();
        assert!(matches!(
            parsed.command,
            Command::List {
                sort: SortMode::Name,
                ..
            }
        ));

        let parsed = Cli::try_parse_from(["aas", "usage", "--sort", "stored", "--json"]).unwrap();
        assert!(matches!(
            parsed.command,
            Command::Usage {
                sort: SortMode::Stored,
                json: true,
                ..
            }
        ));

        let parsed = Cli::try_parse_from(["aas", "usage", "--fresh"]).unwrap();
        assert!(matches!(parsed.command, Command::Usage { fresh: true, .. }));

        let parsed = Cli::try_parse_from(["aas", "list", "--sort", "added", "-u"]).unwrap();
        assert!(matches!(
            parsed.command,
            Command::List {
                sort: SortMode::Added,
                usage: true,
                ..
            }
        ));
    }

    #[test]
    fn agent_interfaces_parse_without_swallowing_native_flags() {
        let command = Cli::try_parse_from([
            "aas",
            "candidates",
            "--provider",
            "codex",
            "--exclude",
            "a",
            "--exclude",
            "b",
            "--json",
            "--fresh",
        ])
        .unwrap()
        .command;
        assert!(
            matches!(command, Command::Candidates { exclude, json: true, fresh: true, .. } if exclude == vec!["a", "b"])
        );
        let command = Cli::try_parse_from([
            "aas",
            "exec",
            "primary",
            "--fallback",
            "backup",
            "--",
            "--fallback",
            "native",
        ])
        .unwrap()
        .command;
        let Command::Exec { rest, .. } = command else {
            panic!("expected exec")
        };
        let parsed = aas_core::execargs::parse_exec_args(&rest, false, None).unwrap();
        assert_eq!(parsed.fallback, vec!["backup"]);
        assert_eq!(parsed.forward_args, vec!["--fallback", "native"]);
    }

    #[test]
    fn usage_json_schema_includes_notes_and_camel_case_meters() {
        let items = vec![aas_providers::AccountUsage {
            provider: "grok".into(),
            name: "work".into(),
            email: None,
            active: true,
            cached: true,
            fetched_at_ms: Some(456),
            stale: false,
            uncertain: true,
            usage: aas_core::usage::Usage {
                headline: "Grok team".into(),
                plan: Some("team".into()),
                meters: vec![aas_core::usage::Meter::new("credits", 25.0, Some(i64::MAX))],
                notes: vec!["rate remaining req=3 tok=9".into()],
                error: None,
            },
        }];
        let value = serde_json::to_value(usage_json_response(&items)).unwrap();
        let account = &value["accounts"][0];
        assert_eq!(account["notes"][0], "rate remaining req=3 tok=9");
        assert_eq!(account["cached"], true);
        assert_eq!(account["fetchedAtMs"], 456);
        assert_eq!(account["uncertain"], true);
        assert_eq!(account["meters"][0]["usedPct"], 25.0);
        assert_eq!(account["meters"][0]["resetMs"], i64::MAX);
        assert_eq!(account["remainingPct"], 75.0);
        assert_eq!(value["worstRemainingPct"], 75.0);
        assert_eq!(value["providerGroups"][0]["provider"], "grok");
        assert_eq!(value["providerGroups"][0]["title"], "Grok");
        assert_eq!(value["providerGroups"][0]["accounts"][0]["name"], "work");
        assert!(account["meters"][0].get("used_pct").is_none());
    }

    #[test]
    fn usage_json_remaining_ignores_meters_from_an_already_reset_window() {
        use aas_core::usage::Meter;
        let now = candidates::now_ms();
        let account =
            |name: &str, uncertain: bool, meters: Vec<Meter>| aas_providers::AccountUsage {
                provider: "claude".into(),
                name: name.into(),
                email: None,
                active: false,
                cached: true,
                fetched_at_ms: Some(now - 5 * 60_000),
                stale: false,
                uncertain,
                usage: aas_core::usage::Usage {
                    meters,
                    ..Default::default()
                },
            };
        let passed = || Meter::new("7d", 100.0, Some(now - 60_000));
        let items = [
            // Snapshot taken before the weekly reset: 100% belonged to the previous window.
            account("reset", true, vec![passed()]),
            account(
                "mixed",
                false,
                vec![
                    Meter::new("5h", 100.0, Some(now - 60_000)),
                    Meter::new("7d", 40.0, Some(now + 3_600_000)),
                ],
            ),
        ];
        let value = serde_json::to_value(usage_json_response(&items)).unwrap();
        // The raw observation is still reported as-is...
        assert_eq!(value["accounts"][0]["meters"][0]["usedPct"], 100.0);
        // ...but it is not summarized as 0% left in the current window.
        assert!(value["accounts"][0]["remainingPct"].is_null());
        assert_eq!(value["accounts"][1]["remainingPct"], 60.0);
        assert!(value["providerGroups"][0]["accounts"][0]["remainingPct"].is_null());
        assert_eq!(value["worstRemainingPct"], 60.0);
        // The uncertain reading is left out, so the number rests on a confirmed one.
        assert_eq!(value["worstRemainingUncertain"], false);

        // A failed refresh served with an already-reset snapshot keeps its error and its
        // original observation time; it is not summarized as current quota.
        let mut failed = account("failed", false, vec![passed()]);
        failed.usage.error = Some("network error".into());
        let items = [failed];
        let value = serde_json::to_value(usage_json_response(&items)).unwrap();
        let account = &value["accounts"][0];
        assert_eq!(account["error"], "network error");
        assert_eq!(account["fetchedAtMs"], now - 5 * 60_000);
        assert_eq!(account["meters"][0]["resetMs"], now - 60_000);
        assert!(account["remainingPct"].is_null());
        assert!(value["worstRemainingPct"].is_null());
        assert_eq!(value["worstRemainingUncertain"], false);
    }
}
