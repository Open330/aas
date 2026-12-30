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
- **Each project on its own accounts:** `aas here client --setup` in a project folder, and everything started
  there with that provider runs on the client's account, while your other work is not given to it.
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
aas load                      # keep the logins your CLIs use now
aas login claude work         # add another account; a browser opens
aas setup                     # one question, once: see below
aas usage                     # what every account has left, and which one is next
```

Then, for each piece of work:

| You want | Command |
|---|---|
| One session on another account | `aas exec work` |
| One session on the account with most quota for the time left (see below for private and company accounts) | `aas exec claude` |
| That one also from another email domain, from now on | `aas owner --together` |
| Another default for plain `claude` | `aas switch work` |
| This project only on a client's account | `aas here client --setup` |
| Your options passed on | `aas exec work -- --model opus` |

A mistyped account, or a command after the account (`aas work switch`), starts nothing; aas says what to type.

**What `aas setup` asks.** May plain `claude` and `codex` start through aas? Then they offer the next account at a usage
limit too, and keep to the accounts of a folder. And if your emails are of different domains: may any account be used for
any work, or are they kept apart? Enter alone changes nothing. aas asks the same when you store a second account, and one of another domain.

**Company and private accounts stay apart.** If your logins have different email domains, aas picks only among those of
your default account's domain (among all while you have no default), and at a usage limit sends a conversation to another
only after your `y`. When that would start you on a nearly empty account, aas asks:
the other one this once, always the one with most quota, or never without your yes. The last two are kept. A `claude -p` that you type is asked about too; a script is not: until that is
said (`aas setup`, `aas owner --together` or `--by-email`), it starts nothing if the other account has more than a tenth left, and
prints the command to run instead. Addresses of public services such as gmail.com, and accounts without a known email, count as one group. Say it yourself with `aas owner work acme`, or
let aas pick among all: `aas owner --together`. This is about which account runs: all of them share conversations, skills, agents, hooks and
settings, so that one can go on where another stopped. For one that shares nothing: `aas sharing client --isolated`, or, if it came from `aas load`, a login under a new name: `aas login claude client2 --isolated`.

**When an account runs out,** close the agent. aas says which account is next and whose it is, and asks:

```text
aas: claude/work: You've hit your session limit · resets 3pm
     No other claude account of company.example is known to have quota left. home is of home.example.
     Next: claude/home  7d 58% left · resets 3d 23h · 5h 82% left · pace 1.02×
     Send this conversation, which is of company.example, to home of home.example? [y/N]
```

A `y` opens the same conversation there. Without a terminal, as with `claude -p`, aas prints the command instead.

**Why that account:** the *pace* is the quota left for the time until it resets. At 1× it lasts just until then; the
account with the highest pace is next, as its quota would otherwise expire unused.

**A folder for one client:** `aas here client --setup` in it. There aas picks only that account. For providers you
did not name, as Codex, it picks only accounts of the same owner (here by email domain), and starts nothing if there is
none. Any account still runs by its name, for the named provider with `--anyway`. `aas here` shows what holds.

## More

The [guide](docs/guide.md) has the rest:
[several sessions at once](docs/guide.md#several-sessions-at-once),
[folders](docs/guide.md#accounts-of-a-folder),
[owners](docs/guide.md#whose-account-it-is),
[API keys, headless logins and moving accounts to another computer](docs/guide.md#quick-start),
[scripts, fallback and the agent skill](docs/guide.md#agent-skill-and-account-fallback), and
[every command](docs/guide.md#commands).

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
