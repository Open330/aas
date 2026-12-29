<div align="center"><img src="docs/assets/aas-mark.svg" alt="aas — Agent Account Switcher" width="360" /></div>

# aas — Agent Account Switcher

**Use several Claude Code, Codex and other coding-agent accounts side by side.** Switch in one
command, or run a single session on another account without touching your default login, and
see every account's remaining usage at a glance.

```bash
brew install open330/tap/aas
```

<div align="center">
  <img src="docs/assets/cli-demo.gif" alt="aas CLI demo: account list, usage table, an isolated session and a switch" width="920" />
  <br />
  <sub>Rendered from reproducible <a href="docs/demo/">VHS scenes</a> against a throwaway fixture.</sub>
</div>

- **Isolated sessions:** `aas exec work` runs the agent under another account for one session and
  leaves your default login as it was.
- **Instant switching:** each account's credential lives in its own `0600` file / OS keychain
  entry, and `aas switch` makes it the active login.
- **Go on when an account runs out:** if a Claude Code or Codex session ends at its usage limit, aas offers
  to open the same conversation on the next account that has quota.
- **Each project on its own accounts:** `aas here client` in a project folder, and everything started
  there runs on the client's account, never on yours, while your other work never uses the client's.
- **Usage at a glance:** `aas usage` fetches every account's quota in parallel through a shared
  success cache; use `--fresh` for an explicit live request.
- **Cross-provider execution:** run one agent's UI against another provider's backend (aas proxy).
- **One static binary, no dependencies.** Supports Claude Code, Codex, Grok/xAI, Z.AI,
  Kimi/Moonshot, Cursor, Pi and Antigravity (`agy`).
- **Coming from [`asx`](https://github.com/jiunbae/asx)?** aas moves its state directory
  (`…/asx` → `…/aas`) on first run, so existing logins appear without re-login. Agents already
  running keep working; `aas migrate` shows when the old path can go.

## Quickstart for Agents

Paste this into your coding agent (Claude Code, Codex, …) to install and set up `aas`:

<div><img src="https://quickstart-for-agents.vercel.app/api/header.svg?theme=claude-code&title=Set+up+aas&lang=Agents" width="100%" /></div>

```
Install the aas CLI (Agent Account Switcher) from https://github.com/Open330/aas

1. Install. If Homebrew is available:  brew install open330/tap/aas
   Otherwise, macOS/Linux (needs the GitHub CLI `gh`, signed in, to verify the release):
     curl -fsSL https://raw.githubusercontent.com/open330/aas/main/install.sh | sh
   Windows PowerShell:  irm https://raw.githubusercontent.com/open330/aas/main/install.ps1 | iex
2. Verify it works:     aas --version
3. Show my accounts and live usage:  aas list  &&  aas usage
```

<div><img src="https://quickstart-for-agents.vercel.app/api/footer.svg?theme=claude-code&tokens=1.8k&model=Opus+4.8" /></div>

## Install

Homebrew (macOS Apple Silicon/Intel, Linux `x86_64`/`arm64`) from the
[Open330 tap](https://github.com/Open330/homebrew-tap):

```bash
brew install open330/tap/aas
```

macOS / Linux (the installed `aas` binary is static; the secure installer also requires the
[GitHub CLI](https://cli.github.com/), signed in with `gh auth login`, to verify release provenance):

```bash
curl -fsSL https://raw.githubusercontent.com/open330/aas/main/install.sh | sh
```

Windows PowerShell:

```powershell
irm https://raw.githubusercontent.com/open330/aas/main/install.ps1 | iex
```

The installers fetch the latest published GitHub Release, verify its SHA-256 checksum and GitHub
build-provenance attestation against this repository's release workflow, then run the downloaded
binary before replacing an existing installation. Constrained/offline hosts may explicitly set
`AAS_SKIP_ATTESTATION=1`. The checksum then still shows that the download is intact, but nothing
shows that it came from this project: it would not notice a release that someone else had replaced.

From source:

```bash
git clone https://github.com/Open330/aas.git
cd aas
cargo install --path crates/aas-cli --locked   # -> ~/.cargo/bin/aas
```

## Quick start

```bash
# Start with the logins your agent CLIs already use, so that you can switch back to them
aas load

# Add more accounts (each stored as its own isolated profile). A name can be used only once,
# whatever the provider: with `work` taken by Claude, call the Antigravity one `work.agy`
aas login claude work
aas login codex personal              # opens a browser
aas login codex server --headless     # CLI-only box: device-code flow (no browser)

# Pi authenticates in its TUI; snapshot its complete auth.json afterwards
pi                                      # run /login
aas load pi personal.pi

# Antigravity CLI: open the printed URL, sign in, paste the code back (works over SSH too)
aas login agy work.agy

# Claude long-lived tokens do not say whose they are; record it so `aas list` shows it
aas login claude server.claude --long-lived
aas email server.claude me@example.com

# API-key providers ask for the key
aas login zai work.zai

# See what you have, and live quota for every account (parallel fetch)
aas list
aas usage

# Make a stored account the active one (writes the provider's native login).
# `aas login` alone does not: until you switch, `codex` keeps the login it had
aas switch codex personal

# Run the native agent under a profile, without changing your default login
aas exec work -- --version
aas exec codex                             # a provider name auto-picks its best-paced account
aas exec codex --pick active               # …or runs its active account
aas spread on                              # share new sessions out over your accounts

# Keep a project to its accounts: nothing below this folder starts on another one
cd ~/work/client
aas here client client.codex --setup      # --setup, once: plain claude and codex keep to it too
aas exec claude                            # the best-paced of the folder's accounts

# Cross-provider: run Claude's UI on the codex backend (via the local proxy)
aas exec personal claude
aas exec personal pi -- -p "run Pi on the Codex backend"

# Use a profile in the *current shell* without switching your default
eval "$(aas export personal)"             # POSIX (bash/zsh)
aas export work.zai                        # prints: export ZAI_API_KEY="…"
aas export personal --shell fish | source            # fish
aas export personal --shell powershell | iex         # PowerShell

# Move ALL accounts + credentials to another host
aas export --all | ssh other-host aas import -    # over ssh — nothing touches disk
aas export --all -o creds.json                     # …or a file (0600); scp it, then: aas import creds.json

# Password-encrypted vault (age/scrypt); import auto-detects it
aas export --all --vault -o aas-vault.age
scp aas-vault.age laptop:
scp aas-vault.age desktop:
ssh -t laptop 'aas import ~/aas-vault.age'
ssh -t desktop 'aas import ~/aas-vault.age'
```

`switch` vs `exec` vs `export`:

- **`switch <name>`** writes the stored credential to the provider's native location
  (`~/.codex/auth.json`, Claude keychain, …) so running `codex`/`claude` directly uses it.
  A Claude **long-lived** token is the exception — Claude Code only accepts one through
  `CLAUDE_CODE_OAUTH_TOKEN`, never from its credential store, so `switch` cannot materialize it
  and the bare CLI keeps whatever it was already using. Install shims for that case. (A long-lived
  token also has inference scope only, so `usage` reads its quota from the rate-limit headers on a
  minimal completion request rather than the usage endpoint, which answers 403 for it.)
- **`shim install`** puts a wrapper for each agent CLI in `<config>/shims`, so a bare `claude` or
  `codex` re-enters through `aas exec <active>` and follows `switch` for *every* credential shape.
  Prepend the directory it prints to `PATH`. Because the active account is resolved per
  invocation, it also cannot drift away from a written-once native file.
  The executable path is pinned at install time. If multiple copies are installed (for example,
  standalone and npm Codex), updating another copy does not update the pinned one. `aas shim status`
  shows the pinned path and other installations on PATH. Select a copy explicitly with
  `aas shim install codex --bin "$(npm prefix -g)/bin/codex"`, or pass another executable path.
  `--bin` requires exactly one provider; launcher symlinks are preserved across upgrades.
- **`exec <name>`** runs an isolated profile under its own home, including after `aas switch`.
  An account stored by `aas load` (a system profile) uses the provider's native home while it is the
  login there, and its own home once you have switched to another account, so both can run at the
  same time. If aas cannot tell whose login the native home holds, or there is none, as after an
  import on another host, it asks for `aas switch <name>` first.
  A provider name such as `aas exec codex` auto-picks by quota. Use `--pick active` to run the
  account listed as active by `aas status`.
- **`export <name>`** prints the env (`CODEX_HOME=…`, `ZAI_API_KEY=…`, …) to activate a
  profile in the current shell only. It also unsets what another account of the same provider
  left there (such as `CLAUDE_CODE_OAUTH_TOKEN`), so the last one exported wins. Exports of
  different providers can be combined.

`load` is different: it snapshots the **currently logged-in** native credential into a profile
(`aas load codex`), rather than activating a stored one. It refuses to replace an account that
belongs to a different email; run `aas email <name> <address>` first to hand the name over. For
Claude and Grok it also refuses when it cannot tell whose credential it is loading.

## When an account runs out

If a Claude Code or Codex conversation ends at the account's usage limit, close the agent. aas then says which
account comes next and asks whether to go on:

```
aas: claude/work: You've hit your session limit · resets 3pm
     Next: claude/home  7d 58% left · resets 3d 23h · 5h 82% left · pace 1.02×
     home is signed in as me@home.example, work as me@company.example.
     If work belongs to a company or client, say so once and aas keeps to its accounts:  aas owner work <whose>
     Go on with this conversation on home instead of work? It is then sent with that login. [y/N]
```

- `y` opens the same conversation there, with the model, permission and tool options it was started with, and
  says which options it does not know and leaves out. Your default
  login stays as it was. Otherwise aas prints the command for later: `aas exec home -- --resume <id>`.
- If aas already knows that nothing is left when you start (`aas usage` or an earlier session showed it), it asks
  before the start whether to use the next account instead. After a `y` for your default account it gives the
  `aas switch` that makes the next one the default, so that plain `claude` or `codex` starts there without asking.
- In a folder kept to its accounts (below) only those are offered, and Enter alone usually means yes: the
  question then ends in `[Y/n]`.
- Without a terminal, or for `claude -p` and `codex exec`, nothing is asked: only the command is printed.
- It works for what `aas exec` starts, and for plain `claude` and `codex` with aas's wrappers. Set those up
  once with `aas setup`, which asks first and adds one line to your shell's startup file.
  An account that keeps its conversations to itself (`aas sharing`) is neither left nor offered this way.
- aas finds this out from the conversation file the agent keeps on this computer. If two sessions of one folder
  cannot be told apart, it gives the command that lets you choose. That is so for every Codex conversation on
  Windows, and wherever Codex runs through its background daemon, unless you started it with `resume <id>`.

To go on in the middle of an answer, without closing the agent, start with `--fallback` (see below).

## Several sessions at once

`aas usage` ends with the open sessions that aas started, by account, and `aas sessions` lists each with its
folder and how long it has been open:

```text
Open sessions that aas started:
  claude/home  1: ~/my/site
  claude/work  2: ~/code/app, ~/code/api
```

As usual, `aas exec claude` takes the account with the most quota for the time left, so sessions that you start
one after another, or in a loop, all end up on the same one. To share them out:

```bash
aas spread on                            # from now on; back with: aas spread off
aas exec claude --pick spread            # or for one start only
```

aas then divides the quota of each account by the sessions open on it and the new one, and starts on the account
with the most for each. So an account with twice as much gets twice as many. It says so when the pick is not the
one with most quota: `aas: work has more quota for the time left, but 2 sessions are open on it`.

- Several that start at the same moment, as in a loop, are counted one by one and do not all take the same account.
- It only chooses among the accounts that would be picked anyway: folders, owners and hidden accounts go first,
  and one that is nearly out stays last. An account that you name runs as before, and so does your default one with
  plain `claude`. A session that is open stays where it is.
- An open session counts the same whether it is busy or idle. Only sessions on this computer count that were started by
  `aas exec`, or by plain `claude` and `codex` with aas's wrappers (`aas shim install --setup`).

## Accounts of a folder

Say once which accounts a project may use:

```bash
cd ~/work/client
aas here client --shared personal --setup     # `client` for this folder only, `personal` for others too
```

From then on, in that folder and everything below it:

- `aas exec claude` picks by quota among the folder's Claude accounts, and says for which folder.
- Plain `claude` and `codex` do the same. That needs `--setup`, a single time for all folders: it adds one line
  to your shell's startup file, which puts aas's wrappers (see `shim install` above) first on `PATH` in new
  terminals. Until then `aas here <account>` asks for it, or in a script makes no rule without `--setup` or
  `--exec-only`, which limits only `aas exec`. So a rule is never kept by half without you knowing.
- `aas status` shows next to the active account what the folder, or a terminal set by `aas export`, uses instead.
- Naming another account (`aas exec home`) starts nothing. `aas exec home --anyway` runs it once.
- If the folder's accounts have no quota left, one of them is started all the same, never another.

Elsewhere an account given to a folder is not picked, and plain `claude` does not use it even if it is the
default login; name it to run it (`aas exec client`). `--shared <account>` leaves it usable everywhere.

Each provider is limited on its own: with only Claude accounts named, Codex stays free, and `aas here`
lists it as `not limited here`. In nested folders the nearest one that names an account of the provider
decides. Naming accounts again replaces those of the same provider. `aas here` shows what holds in this
folder, `aas here --list` every folder, and `aas here --clear` removes the rule. The rules are in aas's own
directory (`folders.json`), not in the project, and are not part of `aas export --all`. A session that is
already running is not moved. `aas export` and `aas proxy` only warn, but plain `claude` in a shell that is
still on another account by `aas export` does not start in the folder.

## Whose account it is

When you store a second Claude or Codex account in a terminal, aas asks two things once: whether plain `claude` and
`codex` may start through aas, and, if the emails are of different domains, whether to keep the accounts apart by
domain. Enter alone means no, and then nothing changes. `aas setup` asks again at any time.

To say it yourself: if some accounts are a company's or a client's, say so once:

```bash
aas owner work company          # and the same for each other account of it
aas owner client acme
```

aas then never goes from one owner's account to another's by itself. Accounts without an owner belong together,
so as long as you set none, nothing changes. If you never used `aas switch`, the login that the CLI has counts as
the default; where aas cannot tell whose that is, it starts nothing and asks you to name an account.

- `aas exec claude` picks among the accounts of the same owner as your default account (`aas switch`). To pick
  among all of them: `aas exec claude --anyway`. An account that you name runs, unless the folder is
  kept to other accounts.
- If none of them has quota left, aas asks before it starts whether to use another owner's account, or without
  a terminal names the one that has some.
- At the usage limit the next account of the same owner is offered. If there is none with quota left, aas names
  the best other one and whose it is, and moves the conversation only after a `y`; Enter alone means no.
- In a folder kept to its accounts the folder decides which are picked. `aas here acme` names all accounts that
  `acme` has at that time, except hidden ones.
- `aas owner` lists who has which, `aas list` shows it, and `aas owner work --clear` takes it back.

It does not hide anything: accounts still see each other's conversations, as in the agent's own list, unless you
separate them with `aas sharing <account> --isolate sessions`.

## Agent skill and account fallback

The bundled [aas skill](skills/aas/SKILL.md) teaches agents to discover registered
accounts, inspect quota, and retry unfinished work with an authorized alternate.
From a checkout, install it into your agent's skill directory (for example,
`~/.codex/skills/aas/SKILL.md` or `~/.claude/skills/aas/SKILL.md`). Shared aas profiles
inherit their provider's skills unless skill sharing has been disabled. A Codex profile links each
skill individually and keeps `skills/.system` (the skills bundled into the Codex binary) to
itself, so Codex builds of different versions never rewrite each other's bundle.

```bash
# Rank quota candidates; omit --provider to inspect all providers.
aas candidates --provider codex --exclude primary.codex --json

# Explicit HTTP 429 fallback; repeat --fallback for more accounts.
aas exec primary.codex --fallback backup.codex -- <agent arguments>
```

`candidates` returns `{ "schemaVersion": 1, "accounts": [...] }`. Entries contain
`id`, `name` (the exec argument), `provider`, `active`, `eligible`, `reason`,
`cached`, `fetchedAtMs`, `uncertain`, `remainingPct`, `paceScore`, `usageCooldownUntilMs`, and `meters`.
`uncertain` marks an older reading that could not be renewed and may no longer hold.
`remainingPct` here is what ranking uses: a window that has reset since it was measured counts as
100, where `aas usage --json` reports `null` for it.
Eligible entries sort first, then by pace (below) descending, remaining quota descending, the
active account, and ID ascending.
Reasons are `quota_available`, `not_for_this_folder`, `kept_for_another_folder`, `other_owner`, `owner_unclear`, `hidden`, `excluded`, `usage_rate_limited`, `usage_error`,
`usage_unknown`, or `quota_exhausted`. Eligibility is quota evidence, not a model
compatibility or inference-auth guarantee. `--fresh` bypasses success and failure caches;
usage endpoint cooldowns remain authoritative, except that a Claude long-lived token is
measured again during one (hourly, or each minute with `--fresh`). Empty results are an empty array.

### Auto-pick (`aas exec <provider>`)

Naming a provider instead of an account (`aas exec codex`, `aas claude`) runs the account that
`candidates` ranks first. Each usage window gets a *pace*: the share of quota left divided by the
share of the window left. `1.0` means even spending exhausts it exactly at reset; above `1.0`
quota would expire unused, so that account is spent first; below `1.0` it would hit its limit
early. An account scores its tightest window, and any window under 5% left that is not resetting
within 10 minutes sinks it below the rest. So 40% of a week that resets tomorrow (pace 2.8) beats
70% with six days to go (0.82). Windowless meters such as credits score their remaining share.

The choice and its reason go to stderr (`aas: → codex/work  7d 40% left · resets 1d 0h · 5h 90% left ·
pace 2.80× (1× lasts until the reset)  (3 candidates, cached 2m)`). `aas usage` ends with the same line for each provider and says when
the active account is nearly out, with the command that goes on with your last conversation on the next one
(accounts share their sessions unless you isolate them), and `aas candidates <provider>` lists the whole ranking, with
what is left of each window and the pace of every account. Usage
comes from the same 10-minute cache as `usage`; if it is not available within 4 seconds, or no
account has usable quota, the provider's active account runs instead. A system profile is not
picked while its stored login may be out of date, and accounts named with `--fallback` are never
picked as the primary. The active account is never changed.
`--pick active` (consumed only for provider targets) restores the active-account behavior. `--pick spread`, or
`aas spread on` for every pick, divides the pace by the open sessions of the account plus one before it compares
([Several sessions at once](#several-sessions-at-once)); `candidates` then ranks by that too, and always gives
`openSessions`.

An account is named in place of the provider, not after it: `aas exec work`. As `aas exec claude work`
could mean either, aas does not start anything and gives both commands. Put `--` before a single
word meant for the agent (`aas exec claude -- hello`).

`aas hide <name>` keeps an account out of every automatic pick: `aas exec <provider>` skips it
and `candidates` lists it as ineligible with reason `hidden`, so tools that rank through
`candidates` skip it too. It still runs when named (`aas e <name>`), and `aas list` marks it
`hidden`. `aas unhide <name>` makes it pickable again. Hiding the active account does not change
the active account; `aas switch` to another one to stop using it by default.

`--fallback` must precede `--`; every named account must match the primary's provider
and endpoint. It opts into the local translating proxy, including same-provider
runs, so the proxy's model catalog and protocol support apply. Supported backends
are Claude, Codex, Grok, Z.AI, and Kimi; Z.AI/Kimi require a frontend such as `claude`.
Only upstream HTTP 429 before streaming advances the pool. Each limited account
is retired for that proxy session (including future requests), and exhaustion
returns HTTP 429. Start a new session after quota recovers. Already in-flight
requests may finish; errors inside streams and non-429 failures do not switch
accounts. The CLI and completed tool calls are never restarted or replayed.
No account is automatically added to the explicit fallback pool.

A skill can handle errors from a child CLI, but cannot run when its own model
request is blocked. Start with `--fallback` to handle that case at the proxy layer.

## Commands

| Command | Description |
|---|---|
| `list [provider\|account]` (alias `ls`) `-u`,`-d`, `--sort name\|added\|stored` | List all accounts or filter by provider/account. The default is provider-registry order then account name; `stored` preserves the `accounts.json` array order. `-u` shows live usage; `-d` dumps stored credentials. |
| `usage [provider\|account]` (alias `u`) `--json`, `--fresh`, `--sort name\|added\|stored` | Usage for all accounts or one provider/account (shorthand for `list -u`), using a shared 10-minute success cache, 60-second failure cache, and deterministic order. `--fresh` bypasses both caches but still honors rate-limit backoff. Only a Claude long-lived token is measured again during a backoff: at most once an hour, or once a minute with `--fresh`. `--json` is the integration contract used by aas-bar and BarShelf. |
| `candidates` `--provider <provider>`, `--exclude <name>`, `--json`, `--fresh` | Rank quota candidates with explicit eligibility reasons, excluding attempted accounts. |
| `status [provider]` | Show the active account per provider. |
| `active <provider>` | Print just the active account name on stdout, exiting 1 when none is set — the machine-readable half of `status`, used by the shims. |
| `update [provider…]` `--dry-run`, `--no-prune` | Update the agent CLIs `exec` launches (the shim-pinned CLI, else the first on `PATH`): `npm`/`pnpm`/`bun` global packages, Homebrew formulae and casks, or the CLI's own `update` for Claude native, Codex standalone and Grok installs. Runs with agent home variables such as `CODEX_HOME` cleared, so an update from inside `aas exec` cannot unpack into one profile. Afterwards it removes standalone releases the launcher no longer points to (Codex `releases/`, Claude `versions/`), keeping any a running process still executes from. |
| `shim install\|uninstall [provider…]`, `shim status` | Install wrappers in `<config>/shims` so the bare `claude`/`codex` follows `switch`. Required for Claude long-lived tokens, which cannot be written to the native store. Prepend the printed directory to `PATH`; `status` reports whether it actually precedes the real CLIs. |
| `login [provider] [name]` `--long-lived`, `--device-auth`/`--headless`, `--endpoint <id>`, *share flags* | Login and store a new **isolated** profile. `--long-lived` uses Claude's `setup-token`; `--device-auth` uses a browserless device-code flow; `--endpoint` picks the API host for providers that run several (kimi). |
| `load [provider] [name]` | Snapshot the **currently logged-in** credential as a **system** profile (auto-scans providers if none given). |
| `switch <provider> <name>` or `switch <account>` (alias `s`) | Make a stored account the active credential. The login it replaces is first saved to its own account if that holds an older copy; if aas cannot tell whose it is, nothing is switched. The one-argument form resolves a globally unique stored account name. |
| `exec <name> [target] [args…]` (alias `e`) | Run the native CLI under a profile. `<name>` is a stored account, or a provider to auto-pick from (`aas exec codex`; `--pick active` runs its active account instead, `--pick spread` counts the open sessions of each). If `target` ≠ the profile's provider, requests route through the local **aas proxy** (cross-provider). `-b` full-access bypass; cross-run share flags `-s/-i/--share/--isolate/--keep-context`; `--` passes the rest to the agent. |
| `export [name]` or `export <provider> <name>` `--all`, `--vault`, `-o <file>`, `--shell posix\|fish\|powershell` | Print shell env to use a profile in the current shell (`eval "$(aas export <name>)"`), or `--all` for a portable bundle of **every account + credential**. `--vault` encrypts it with an age/scrypt passphrase. |
| `here [account…]` `--shared <account>`, `--setup`, `--clear`, `--list` | Show or set the accounts that this folder and everything below it may use ([Accounts of a folder](#accounts-of-a-folder)). |
| `owner [account] [owner]` `--clear` | Say whose an account is, so that aas does not go from one owner's to another's by itself ([Whose account it is](#whose-account-it-is)). |
| `sessions [provider]` `--json` | List the open sessions that aas started: account, folder, how long, and the process id ([Several sessions at once](#several-sessions-at-once)). |
| `spread [on\|off]` | Share new sessions out over the accounts by quota and open sessions, or say whether that is on. Off unless you turn it on. |
| `sharing <name>` *share flags* | Show or change which state (sessions/skills/agents/hooks/settings) an isolated profile shares from the provider's home. |
| `rename <from> <to>` | Rename an account, moving its profile home + markers. Codex rollout index paths follow the move; close its sessions and daemon first. |
| `remove [provider] <name>` (alias `rm`) `--yes` | Remove a stored account, after a yes or with `--yes`. The agent's own CLI stays signed in if it was using that account; the command then says how to give that login up. |
| `refresh <provider> <name>` or `refresh <account>` `--no-login` | Request credential renewal (falls back to login when required unless `--no-login`). Codex verifies the resulting token expiration and reports an unchanged credential separately. |
| `proxy <name> <frontend>` | Start a standalone aas proxy for `<name>`'s backend and print env to point a `<frontend>` agent at it. |
| `import <file>` | Restore a bundle from `export --all` on another host (a file, or `-` for stdin). |
| `migrate [--finish]` | Show what is left of the old `asx` state directory after aas moved it to `aas`; `--finish` removes the old path's link and Keychain items once no agent runs from it. |

On macOS, `AAS_NO_KEYCHAIN=1` stores Claude credentials in the profile's owner-only
`.credentials.json` rather than the login Keychain. A non-interactive SSH session cannot reach that
Keychain, so on a Mac you administer over SSH a credential written while it was unlocked reads back
as *missing* once it relocks. Set it in `~/.zshenv` (not `~/.zshrc`, which `ssh host '<cmd>'` never
reads). The trade is Keychain encryption for a 0600 file in a 0700 directory. Claude Code itself still
keeps a Keychain item per profile whenever the Keychain is unlocked; aas updates and deletes that item
with the account but never creates one.

Vault passphrases are read from the terminal without echo. For non-interactive automation, set
`AAS_VAULT_PASSPHRASE` only for the lifetime of the command. Imports merge by provider/account:
existing matching accounts are updated. A name that another provider, or a login with another email or
organization, already has here is skipped, and the command says so.
The bundle contains AAS-managed account metadata and provider credentials, not browser cookies,
agent conversation history, or machine-specific active-account markers.

On Windows x64, the PowerShell installer adds `aas.exe` to your user PATH and creates a
fresh default state directory with access for your Windows account, SYSTEM, and administrators.
Open a new PowerShell window and run `aas import .\backup.age` to restore an encrypted bundle
into `%APPDATA%\aas`. Run `aas list` to check the restored accounts. The native agent CLI is
installed separately. For a restored system profile, run `aas switch <name>` before launching it.

Account names and email addresses are separate metadata. Claude long-lived token credentials
do not expose an email through the OAuth profile API, so newly registered token-only accounts
may show only their name. Previously saved email metadata is retained and included in bundles.

Codex refresh uses the native CLI under the account's profile home. A successful native command
alone does not confirm renewal: a token that remains expired, or whose expiration cannot be
verified, makes `refresh` fail. An unchanged, unexpired token is reported as unchanged; this does
not verify server acceptance or revocation. CLI availability/access errors do not automatically
start a new login. `exec` and `proxy` stop if their pre-launch refresh fails and show the reason.

After a successful Codex refresh, AAS restarts an existing profile daemon using the native
`codex app-server daemon restart` command with that profile's `CODEX_HOME`. This also happens
when the token is unchanged, so an explicit `aas refresh <account> --no-login` can repair a
daemon left with stale credentials by an earlier external token update. Restarting can interrupt
work attached to that daemon. AAS does not signal raw PIDs or start a daemon when its metadata
is absent. If the refreshed credential is also mirrored into the native/system home, its
existing daemon is restarted too; other accounts are left alone. Restart failure makes refresh
fail without rolling back the new credential or requesting a new login.

This is a refresh-time repair, not a background watcher: token writes by processes outside AAS
can still leave an already-running daemon stale until refresh is requested again. Native
`--no-daemon` sessions do not keep a separate daemon's credential cache.

Claude usage displays the windows actually returned by the server. Verified Ultra accounts
may have only a weekly meter; a reported five-hour meter is still shown for temporary or other
plan limits. Legacy Max 20x metadata is displayed as Ultra, without inferring verification from
the plan name. Long-lived tokens do not establish a subscription plan and remain unlabeled.

Codex usage is observational: it never launches `codex doctor` or rotates credentials. Expired
tokens are reported locally with refresh/login instructions; unexpired tokens make one usage
request, without a second native refresh on HTTP 401/403. Failures are reused for 60 seconds
across CLI/UI processes, bypassed by `--fresh`, and invalidated immediately when the credential
changes. Authentication failures do not display quota from an earlier successful observation.

**Share flags** (for `login` / `sharing`, and per-run on cross-provider `exec`): `--shared`
(default), `--isolated`, `--share <a,b,…>`, `--isolate <a,b,…>` over the categories
`sessions, skills, agents, hooks, settings`. On macOS and Linux, reducing sharing removes
the corresponding links from the profile. On Windows it does the same, except that `agy` profiles
keep their own state. A folder is shared as a junction. A file is a symlink where Windows allows one
(developer mode or administrator) and otherwise a hard link: a change that a program saves by
replacing the file reaches the other accounts when they next start or end a session. If both sides
changed, the system home's file is used and the account's is kept beside it as `<name>.aas-kept-…`.

Files and folders that an account already had are never replaced; `aas sharing <account>` lists
them. Windows accounts used with aas 0.2.14 or older usually have some.

**Providers:** `claude`, `codex`, `grok` (alias `xai`), `zai`, `kimi` (alias `moonshot`),
`cursor`, `pi`, `agy` (alias `antigravity`).

**Antigravity CLI (`agy`).** agy keeps everything under `~/.gemini` and has no variable to move
it, so `aas exec` runs it with the account's profile as `$HOME`. The rest of your home
(`.gitconfig`, `.ssh`, `.config`, …) is linked into the profile, so the tools agy starts keep
working; `$AAS_REAL_HOME` names your real home inside the session. Settings, skills and
conversations under `~/.gemini` are shared per the share flags.

- `aas login agy <name>` signs in with agy's URL-and-code flow and stops agy once the token is
  saved. The flow needs no local browser, so it also works over SSH and on headless hosts.
- On a host where agy cannot run interactively, sign in elsewhere and pass the token file:
  `AAS_AGY_TOKEN_JSON="$(cat ~/.gemini/antigravity-cli/antigravity-oauth-token)" aas login agy <name>`.
- `aas usage` reads agy's 5-hour and weekly quota through `agy usage`.
- agy runs only on its own accounts: it cannot be a cross-provider frontend or backend, and
  `aas export` does not apply to it.
- aas starts agy with `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=true`, so each account's credential
  stays in its profile's token file. Left to itself, agy on macOS keeps it in one login-keychain
  item shared by every home. The keychain itself stays available inside an agy session, for
  `gh`, git's `osxkeychain` helper and the like. agy 1.5.26 and later honor the variable.

**Kimi / Moonshot.** Kimi serves an Anthropic-compatible API, so Claude Code runs on it directly:

```bash
aas login kimi work.kimi --endpoint moonshot-ai   # paste the API key; validated before it is stored
aas exec work.kimi claude                         # Claude Code, Kimi backend
```

Kimi runs several platforms whose API keys are **not** interchangeable — a key from one returns
401 on the others — so `--endpoint` picks the one that issued the key and it is recorded on the
account: `moonshot-ai` (platform.kimi.ai, per-token billing, the default), `kimi-code`
(Kimi Code Console, subscription), `moonshot-cn` (mainland China). Only these hosts are accepted,
so a tampered `accounts.json` cannot redirect a credential elsewhere.

Because Kimi speaks the same wire as the agent, these requests are **relayed** rather than
translated: the proxy rewrites only the model id and the credential, leaving `cache_control`,
thinking blocks and image parts intact. Prompt caching therefore keeps working, which matters on a
per-token-billed backend.

Colors respect `NO_COLOR` and only apply on a TTY.

## Menubar

**aas-bar** is a native macOS menubar app that shows every account's remaining quota as a ring
gauge. For now, build it from a clone of this repo (macOS 14+, Swift toolchain):

```bash
cd apps/aas-bar && ./build-app.sh --install && open /Applications/AasBar.app
```

See [`apps/aas-bar/`](apps/aas-bar/) for details.

Already using [BarShelf](https://github.com/Open330/barshelf), a scriptable menubar widget
platform? This repo also ships an `aas usage` widget for it:

<div align="center">
  <img src="widgets/barshelf-aas-usage/assets/screenshot.png" alt="aas Usage widget in the BarShelf popover" width="420" />
</div>

```bash
mbk install https://github.com/Open330/aas
```

See [`widgets/barshelf-aas-usage/`](widgets/barshelf-aas-usage/) for details
(deep link, requirements, permissions).

## Status

The Rust rewrite covers the original `asx` P1–P5 surface plus the current post-v0.3.0 proxy/provider updates:
Pi, GPT-5.6 Sol/Terra/Luna, live Grok/Z.AI/Kimi model discovery, Claude tier aliases,
Anthropic `count_tokens`, strict tool-argument normalization, and Grok OIDC refresh. It includes
storage/keychain/import, provider adapters,
parallel `usage`, account management, same- and cross-provider `exec`, the translating proxy,
and staged static-binary releases. Rust and Swift tests, strict lint/docs checks, installer
parsing, and portable app-bundle verification run in CI. See
[`docs/DESIGN.md`](docs/DESIGN.md) and [`docs/PARITY_SPEC.md`](docs/PARITY_SPEC.md).

## Develop

```bash
cargo build
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets --all-features

# Regenerate the README CLI demo (requires VHS). --mode intro|changes, --channel readme|social|square
docs/demo/render.sh
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for the complete development workflow,
[SECURITY.md](SECURITY.md) for private vulnerability reporting,
[SUPPORT.md](SUPPORT.md) for support channels, [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) for
community expectations, and [CHANGELOG.md](CHANGELOG.md) for release history.

## License

[MIT](LICENSE). Bundled provider logos are trademarks of their respective owners and are used
only for identification.

---
<p align="center"><sub>Part of <a href="https://github.com/Open330">Open330</a> · open source tools for AI-agent workflows · <a href="https://open330.github.io">open330.github.io</a></sub></p>
