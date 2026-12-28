# aas — Agent Account Switcher (Rust) — Design Document

> Status: **IMPLEMENTED** — Updated for aas v0.1.13. `PARITY_SPEC.md` remains the contract for
> inherited `asx` behavior; aas-only extensions are identified explicitly.

`aas` is a from-scratch Rust rewrite of [`asx`](https://github.com/jiunbae/asx), a
multi-account switcher for LLM coding agents (Claude Code, Codex, Grok/xAI, Z.AI, Cursor, Pi).
It keeps each account's credential in its own `0600` file / OS keychain entry and switches
the active login instantly, runs one-off profile-scoped agent sessions, and proxies one
agent's UI onto another provider's backend.

- **Repo:** `github.com/open330/aas`
- **Binary:** `aas`
- **Source of truth for behavior parity:** `asx` v0.3.0 plus current-main commits `fa24cfa` and
  `0e819cd` (Pi, GPT-5.6/live models, and proxy compatibility).

---

## 1. Goals & Non-Goals

### Goals
1. **Full behavioral parity** with the tracked `asx` baseline — every command, flag, provider, and the
   cross-provider proxy.
2. **Single static binary, zero runtime.** `curl | sh` drops one executable. No Node, no
   nvm bootstrap. This is the primary motivation for the rewrite.
3. **Fast startup** (~2ms vs Node's ~100ms) for a frequently-invoked switcher.
4. **Native async** for parallel usage fetches (`aas list -u` fans out all accounts at once).
5. **Take over existing `asx` state** — move `asx`'s directory, profile homes and keychain
   entries to aas's own location without a re-login (see §4).
6. **A modern, polished CLI** — tables, aligned meters, color, spinners.

### Non-Goals
- No hosted account service or credential broker; credentials remain local to the user's host.
- The optional macOS app and BarShelf widget are presentation layers; the scriptable CLI and its
  JSON contract remain the engine.
- No change to native credential formats or provider wire protocols — aas remains
  byte-compatible with the native CLIs (`claude`/`codex`/`grok`) and with `asx`'s stores.

### Why Rust for *this* tool (honest framing)
The runtime is **I/O-bound** (network for usage, subprocess for login/exec) — raw compute
speed is not the win. The real, structural wins are: **(1)** a dependency-free static binary
(kills the Node-LTS bootstrap in `asx`'s installer), **(2)** near-zero startup latency, and
**(3)** first-class async concurrency for the parallel-usage feature. Choose it for these,
not for "Rust is faster at running the logic."

---

## 2. Crate Stack

| Concern | `asx` (TS) | `aas` (Rust) |
|---|---|---|
| CLI parsing | commander | **clap** (derive) |
| Async runtime | node | **tokio** |
| HTTP client | fetch | **reqwest** (rustls) |
| HTTP server (proxy) | node http | **axum** (hyper/tower) + SSE streaming |
| JSON / schema | zod | **serde** + **serde_json** (typed structs) |
| Tables | cli-table3 | **comfy-table** |
| Colors | chalk | **owo-colors** (+ **anstream** for auto strip on non-TTY) |
| Interactive prompts | @inquirer/prompts | **dialoguer** (or **inquire**) |
| Spinners/progress | — | **indicatif** |
| JWT claim decode | custom base64 | **base64** + serde (no verification) |
| Keychain (macOS) | `security` CLI | **security-framework** (fallback: shell `security`) |
| Keychain (Linux/Win) | `.credentials.json` file | file (same scheme as `asx`) |
| Hashing (keychain svc name) | node:crypto sha256 | **sha2** |
| Time / reset formatting | Date | **time** / **chrono** |
| Error handling | throw | **anyhow** (app) + **thiserror** (libs) |
| Temp dirs (cross-run home) | fs | **tempfile** (or explicit, for `--keep-context`) |

Rationale notes:
- **rustls** (not native-tls) keeps the static-binary promise (no OpenSSL linkage).
- **anstream + owo-colors** give the same "color on TTY, plain when piped" behavior asx got
  from chalk.
- **security-framework** talks to the macOS Keychain directly; if reproducing `asx`'s exact
  service-name scheme via the framework proves fiddly, we fall back to invoking the same
  `/usr/bin/security` argv `asx` uses (documented in §Keychain) for guaranteed compatibility.

---

## 3. Repository Layout

A Cargo **workspace** so the proxy (highest-risk, most code) is an isolable crate with its
own test surface, and the account/provider core can be reused.

```
aas/
├─ Cargo.toml                # workspace
├─ crates/
│  ├─ aas-cli/               # bin: clap commands, output rendering (tables/bars)
│  ├─ aas-core/              # accounts store, profile homes, secure store, platform paths
│  ├─ aas-providers/         # provider adapters (claude/codex/grok/zai/cursor/pi)
│  ├─ aas-proxy/             # cross-provider translating HTTP server (axum) + adapters
│  └─ aas-import/            # portable credential bundles (export --all / import)
├─ apps/aas-bar/             # optional native macOS usage menubar app
├─ widgets/                  # optional BarShelf usage widget
├─ docs/
│  └─ DESIGN.md              # this file
├─ install.sh / install.ps1  # binary-drop installers (no Node)
└─ .github/workflows/        # cross-platform release (static binaries)
```

Module boundaries mirror `asx`'s directories (`providers/`, `storage/`, `proxy/`, `utils/`)
to make the port a near 1:1 translation and keep diffs reviewable against the TS source.

---

## 4. State Directory and the Move from `asx`

aas keeps its state in `<configBase>/aas` (`AAS_CONFIG_DIR` overrides it). Earlier releases
shared `<configBase>/asx` with the TypeScript `asx`; that sharing is gone.

- **Move:** the first aas run that finds `<configBase>/asx` and no `<configBase>/aas` renames
  the directory in one step and leaves `asx` as a relative symlink to `aas`. Agents started
  before the move keep their `CLAUDE_CONFIG_DIR`/`CODEX_HOME` under `asx` and still reach their
  profile through the link. If the rename fails, aas keeps using the old directory.
- **macOS Keychain:** Claude Code names its item `Claude Code-credentials-<sha256(CLAUDE_CONFIG_DIR)[:8]>`,
  so the item name changes with the path. The move copies each Claude profile's old item to the
  new name. While the link exists, reads take whichever of the two holds the later-expiring
  token and copy it to the other, writes update both, and removals remove both, so a token a
  running session rotates under the old name is not lost.
- **Finish:** `aas migrate` lists processes whose profile variable still points under `asx`
  (`PATH` entries alone do not count). `aas migrate --finish` refuses while any remain, then
  deletes the old Keychain items, the Codex hook-trust entries recorded for old profile paths,
  and the link.
- **Startup files:** `aas migrate` and `aas shim status` list lines in the zsh (`ZDOTDIR`-aware)
  and bash startup files that still use the old directory, as `file:line` only, since those files
  can hold secrets. Comments and code that merely matches or rewrites the old path (`*…asx…*`
  patterns, sed scripts) are skipped, and files sourced under other names are not followed. aas
  never edits them.
- **`aas import <file>`** restores a portable credential bundle (plain JSON or age/scrypt).
- **Formats** are unchanged: `accounts.json` `version: 1`, `profiles/<safeProfileDirName>/`.

---

## 5. Command Reference (parity target)

> Filled from the CLI/exec/sharing mapping. Each command below reproduces `asx` semantics
> exactly (positional args, flags, aliases, branch behavior).

Full per-command behavior (args, flags, every branch) is in [`PARITY_SPEC.md`](./PARITY_SPEC.md) §4–§5.
Summary:

| Command | Alias | Purpose |
|---|---|---|
| `list [provider\|account]` `-u -d --sort name\|added\|stored` | `ls` | Filterable account list; `-u` live usage bars (parallel), `-d` check stored credentials. Default account order is case-insensitive name within fixed provider order. |
| `usage [provider\|account]` `--json --fresh --sort name\|added\|stored` | `u` | Usage for all matching accounts through the shared success cache; `--fresh` requests live data while honoring backoff (a Claude long-lived token is still measured once an hour during one, or once a minute with `--fresh`), and `--json` is the stable app/widget integration contract. |
| `load [provider] [name]` | | Snapshot the live system credential as a **system** profile (auto-scans all providers if none given; email-dedup). Rejects share flags. |
| `login [provider] [name]` `--long-lived --replace` +share | | Fresh native login into an **isolated** profile home; `--long-lived` = Claude `setup-token`. A sign-in of another workspace, organization or team than the account has, or one over an API key, is refused; `--replace` stores it. |
| `switch <provider> <name>` or `switch <account>` | `s` | Write a stored profile back to the provider's live store. |
| `status [provider]` | | Show the active account per provider. |
| `active <provider>` | | Active account name on stdout, exit 1 when unset. Script/shim-facing form of `status`. |
| `shim install\|uninstall [provider…]` / `shim status` | | Manage `<config>/shims` wrappers that re-enter through `aas exec <active>`, so the bare agent CLI follows `switch` even for credentials that cannot be written to the provider's native store (Claude long-lived tokens). |
| `rename <from> <to>` | | Move profile home + update metadata + active markers. |
| `remove [provider] <name>` | `rm` | Delete account + its secret/home. |
| `exec <name> [target] [args…]` | `e` | Run the native CLI under a profile. `target`≠provider → cross-provider via proxy. `-b` bypass, `-d` debug, cross opts `-s/-i/--share/--isolate/--keep-context`, `--` passthrough. |
| `sharing <name>` +share | | Show/set which categories an isolated profile shares. |
| `refresh <provider> <name>` or `refresh <account>` `--no-login` | | Rotate credential via refresh token; falls back to login unless `--no-login`. |
| `proxy <name> <frontend>` | | Standalone proxy; prints env/config to point `<frontend>` at the profile's backend. |
| `export [name]` / `export --all [--vault]` | | Print profile environment or export every account and credential as a portable JSON/encrypted bundle. |
| `import <file|->` | | Restore a portable JSON/encrypted bundle (see §4). |
| `migrate [--finish]` | | Show or finish the move from the old `asx` state directory (see §4). |

A bare `asx <account> …` (unknown subcommand that resolves to an account) is shimmed to
`exec` — replicate this default-command behavior.

Two fixes already made in the `asx` TS source that must be carried into `aas`:
- `list` hides providers that have **no** accounts (only shows an empty section when a
  provider is named explicitly, e.g. `aas list zai`).
- Codex login uses `codex login` (not bare `codex`) so OAuth completes and writes `auth.json`.

---

## 6. Data Model

All on-disk formats are **inherited from `asx` unchanged** (see §4). Full field-level and
operation-level detail is in [`PARITY_SPEC.md`](./PARITY_SPEC.md); the essentials:

**`<config>/accounts.json`** (`version: 1`):
```jsonc
{ "version": 1, "accounts": [ {
  "provider": "claude",          // 'claude'|'codex'|'grok'|'zai'|'cursor'|'pi'
  "name": "j-do@example",        // GLOBALLY UNIQUE across providers
  "label": "j-do@example",
  "email": "j-do@example.com",
  "addedAt": "2026-07-06T...Z",
  "profileType": "isolated",     // 'system' | 'isolated' (absent on legacy)
  "share": ["sessions","skills"] // absent = share all, [] = fully isolated
} ] }
```
Written pretty, `0600`, through an fsynced same-directory temp file and atomic replacement while
holding a cross-process lock; malformed/version-incompatible stores fail closed and a last-valid
backup is retained. `add_account` enforces **global name uniqueness** (same name under a
different provider → error) plus unique resolved profile homes. This is exactly the constraint we hit during migration
(`j-do@example` claude vs codex) — keep it, and keep `asx`'s provider-scoped auto-name
`deriveAccountName` = `<email-local>.<providerShort>` (e.g. `j-do.codex`) to avoid collisions.

**Active marker** — a **separate** `<config>/.active.json`: `{ "<provider>": "<name>", "updated": "<iso>" }`
(one key per provider, lowercased provider). Not inside `accounts.json`.

**Profile home** — `<config>/profiles/<safeProfileDirName>` where
`safeProfileDirName(provider,name) = "{normKey}-{name}"` with `[^A-Za-z0-9_.-] → _`
(normKey: contains `claude`→`claude`, `xai`→`grok`). Native cred file inside:
claude `.credentials.json`, codex/grok/pi `auth.json`, else `credential`.
The sanitizer stays byte-compatible with asx, so aas rejects any logical-name pair that maps to
the same result and commits account identity before credential creation.

Rust: model as serde structs; `Store { version, accounts: Vec<AccountRecord> }`,
`AccountRecord { provider, name, label: Option, email: Option, added_at, profile_type:
Option<ProfileType>, share: Option<Vec<Category>>, .. }`. Note `asx` mixes exact-string and
lowercased-provider matching across ops — replicate per-op (documented in PARITY_SPEC §4).

The array order remains meaningful and can be requested with `--sort stored`. Display commands
default to the provider registry order (`claude`, `codex`, `zai`, `grok`, `cursor`, `pi`) and then a
case-insensitive account-name order. `--sort added` uses `addedAt` oldest-first. Sorting never
rewrites `accounts.json`; it only controls the returned/rendered view.

**Portable bundles:** `export --all` serializes account metadata plus aas-managed provider
credentials. `--vault` wraps that JSON in the standard age passphrase format (scrypt recipient +
authenticated encryption). Passphrases are read without echo or from the short-lived
`AAS_VAULT_PASSPHRASE` environment variable. Imports auto-detect encrypted input and do not
include browser cookies, conversation history, or machine-specific active markers.

## 7. Provider Adapters

Trait `ProviderAdapter` mirrors `asx`'s interface: `load_current`, `switch_to`,
`current_email`, `usage`, `clear_current`, `login_command`, `current_credential`,
`is_expired`, `refresh`, `load_long_lived_token`, `login`. Registry keys:
`claude`/`claude-code`(alias)→claude, `codex`, `grok`, `zai`, `cursor`, `pi`.

**Key design change — structured usage.** `asx`'s `getUsage` returns a preformatted,
color-embedded multi-line **string**. `aas` splits this:
```rust
struct Usage { headline: String, plan: Option<String>, meters: Vec<Meter>, notes: Vec<String>, error: Option<String> }
struct Meter { label: String, used_pct: f64, reset: Option<SystemTime> }  // label: "5h" | "7d" | "credits" ...
```
The adapter returns data; the CLI renders bars/tables/colors. This (a) enables the
**parallel-fetch + single-render** goal, and (b) makes the table layout provider-agnostic
(claude/codex → 5h+7d meters; grok → credits meter + rate-limit notes; zai → 5h meter;
cursor → note only).

Exact endpoints/headers/fields per provider are in PARITY_SPEC §2 (reproduce verbatim — the
wire contracts must not drift). Highlights / gotchas to carry over:
- **Claude:** `GET api.anthropic.com/api/oauth/usage` + `/api/oauth/profile`, headers
  `Authorization: Bearer`, `anthropic-version: 2023-06-01`, `anthropic-beta: oauth-2025-04-20`.
  Refresh via `POST console.anthropic.com/v1/oauth/token` (client_id
  `9d1c250a-e61b-44d9-88ed-5944d1962f5e`). On 401/403 usage does **not** fall back to stale data.
- **Codex:** `GET chatgpt.com/backend-api/wham/usage` (headers incl. `ChatGPT-Account-Id`,
  `User-Agent: codex-cli`). Refresh is the **`codex doctor --summary` trick** — shell out with
  `CODEX_HOME=<profile home>` so the native CLI rotates `auth.json` in place (no HTTP refresh).
- **Grok:** JWT-vs-apikey branch → `cli-chat-proxy.grok.com/v1/billing`+`/settings` (subscription)
  or `api.x.ai/v1/api-key` (credits) + rate-limit headers off `/models` (or a probe call). OIDC
  sessions derive expiry from JWT claims and rotate through the issuer's refresh-token grant.
- **Z.AI:** `GET api.z.ai/api/monitor/usage/quota/limit` — **`Authorization: <raw key>` (NO `Bearer`)**,
  unlike the key-test endpoint which uses `Bearer`. Easy to get wrong.
- **Pi:** the complete `PI_CODING_AGENT_DIR/auth.json` is one credential snapshot; native login is
  performed through Pi's interactive `/login` command.
- **Stopping during a renewal:** the server retires the old refresh token as it answers, so SIGINT,
  SIGTERM and SIGHUP wait until a Claude or Grok renewal has stored its result, then take effect
  (`hold_signals.rs`). The wait is the rest of the request (20 s at most) plus the write; once a
  signal waits, no other renewal begins. On Windows, Ctrl+C and Ctrl+Break wait in the same way;
  closing the console waits only as long as Windows allows (a few seconds), and signing out or
  shutting down is not covered.
- **Expiry skew** is `+60s` for Claude, Codex, and refreshable Grok OIDC sessions.

## 8. Keychain & Platform Paths

**macOS Claude Keychain** (the migration-critical part): service name =
`"Claude Code-credentials"` when no config dir, else
`"Claude Code-credentials-" + hex(sha256(configDir))[..8]`. Account = `os user || $USER || "user"`.
Reproduce with `sha2` + hex, first 8 chars. Access via the `security` CLI (identical argv, for
byte-compatibility with existing entries):
```
security find-generic-password   -s <service> -a <user> -w
security add-generic-password    -s <service> -a <user> -w <raw> -U
security delete-generic-password -s <service> -a <user>
```
(We may use `security-framework` later, but the CLI argv is the compatibility contract.)
**Gotcha:** the hash input differs by context — live reads hash `getClaudeConfigDir()`
(`CLAUDE_CONFIG_DIR` or `~/.claude`); the per-account vault hashes `getProfileHome(provider,name)`.
Two different services. PARITY_SPEC §5 has both.

Non-macOS (and keychain-less): `.credentials.json` file — live at `<claudeConfigDir>/.credentials.json`,
per-profile at `<profileHome>/.credentials.json`.

**Path roots & env overrides:**
`<configBase>` = win `%APPDATA%` · macOS `~/Library/Application Support` · linux `$XDG_CONFIG_HOME|~/.config`;
`<config>` = `AAS_CONFIG_DIR` or `<configBase>/aas` (see §4); profiles = `<config>/profiles`. Provider homes honor
`CLAUDE_CONFIG_DIR` / `CODEX_HOME` / `GROK_HOME` / `PI_CODING_AGENT_DIR` (with `~` expansion);
system homes `~/.claude`, `~/.codex`, `~/.grok`, `~/.pi/agent`. `aas` reads these same vars so it
drives the same native CLIs.

## 9. Proxy (cross-provider)

Exhaustive wire-level spec in [`PARITY_SPEC.md`](./PARITY_SPEC.md) §H. Architecture:

A short-lived, loopback-only HTTP server bound per `exec`/`proxy` session, with a
**hub-and-spoke transcoder**:
```
frontend wire ─[agent.parse_request]─▶ COMMON ─[backend.build_request]─▶ upstream HTTP
upstream SSE  ─[backend.parse_chunk]──▶ COMMON events ─[agent.format_chunk]─▶ frontend SSE
```
- **`AgentAdapter`** (frontend = the CLI talking to us): `parse_request`, `stream_headers`,
  `format_stream_chunk`, `format_response`, `format_models`.
- **`BackendAdapter`** (upstream we call, from the profile): `build_request`, `parse_stream_chunk`,
  optional `is_retryable`. Adapters: claude/codex/grok are both frontend+backend; **zai is
  backend-only**.
- **COMMON IR** (`CommonRequest`/`CommonMessage`/`CommonToolCall`/`CommonEvent`/`CommonResponse`)
  — the only thing each adapter needs to know besides its own wire. Tool-call args are kept as
  raw JSON **strings** until final accumulation; whole-number float spellings are normalized before
  strict frontends deserialize tool calls.

Rust mapping: **axum** on hyper/tokio. Server = a `TcpListener` bound to `127.0.0.1:0` (keep it —
avoids `asx`'s free-port TOCTOU race) and requires a random per-run token on every route.
Inference bodies are capped at 16 MiB and at most 32 requests may be in flight. Streaming uses
`reqwest`'s byte stream → an SSE framer
(split on `\n\n` over the accumulated, CRLF-normalized buffer) → `parse_stream_chunk` →
tokio channel → axum `Sse`/`Body` back to the frontend.

**The hard-won robustness that MUST be reproduced 1:1** (these are the PR #3 behaviors —
`aas` ports the exact semantics, with dedicated tests):
1. Buffer `tool_call_delta`s by wire index; flush merged complete `tool_call`s at `done`/EOF
   **before** the terminator.
2. Stream ends without `done` → emit a synthetic warning text + terminator (unless client gone).
3. Mid-stream upstream error (headers already sent) → flush tools, emit error-text chunk +
   terminator, always cancel the upstream body. Never write raw JSON into an open SSE stream.
4. Client disconnect (`res.on('close')` → in Rust, the axum connection-drop / a `CancellationToken`)
   aborts upstream reads; all writers early-return.
5. Upstream failures preserve their non-2xx status with a structured error body until streaming
   has begun. A mid-stream failure must use the already-open SSE response as described above.
6. Retry: ≤5 attempts; retry on network error (except auth/cert/invalid-url), on
   `{408,429,500,502,503,504}`, and on `backend.is_retryable(status, body)` (z.ai overload codes
   `1301/1302/1304/1305` even at HTTP 200). Never retry `{400,401,403,404,405,410,422}` (a 401
   gets the one credential renewal below, not a retry). Backoff
   `min(30s, 500·2^(n-1)) + rand(0..499)ms`. Each attempt has 120 s to connect and receive the
   response headers. The body has no total deadline: a stream may run as long as the upstream
   keeps sending, and is cut off only after 300 s without a byte (`read_timeout` on the client).
   A body the proxy buffers instead of relaying (an error, or a non-event-stream response it
   must inspect) still has a total deadline: 120 s, or 10 s for a status that is never retried.
9. Credential lifetime: the proxy starts with credentials refreshed once at launch, and a
   session can outlive them. When the upstream answers 401, the proxy asks the CLI for the
   credential again (the provider adapter refreshes it if it has expired, under its lifecycle
   lock, then reads the store back, which also catches a token another process rotated). It
   retries that request with the new credential (once per account, with a fresh retry budget) and
   keeps it for later requests. A request waits at most 60 s for a renewal; a provider refresh
   already under way still finishes and stores its result. Renewals
   are serialized, and a request that finds the credential already renewed uses it without
   renewing again. If nothing newer is available, the 401 goes back to the agent unchanged.
7. The `errText` sentinel: a consumed body (error / non-stream) ⇒ treat as failure even at 200;
   an untouched streaming body flows straight through.
8. Anthropic `messages/count_tokens` is estimated locally and never reaches an inference backend;
   empty Claude `end_turn` streams materialize an empty text block and `stop_sequence:null`.

Provider-specific transforms to preserve exactly: **no temperature/top_p/top_k to the Claude
backend** and thinking disabled for non-Fable; Codex namespace/subagent tool flattening
(`ns__name` ↔ `{namespace,name}`) so Codex multi-agent works against any backend; z.ai uses
`thinking:{type:enabled|disabled}` (not `reasoning_effort`); grok drops `reasoning_content`
deltas and forwards live-model `reasoning_effort`, using the installed Grok version in client
headers; Claude-frontend model-id `claude-aas-` wrap/unwrap survives Claude Code's `/model` picker
filter.

**Injection** (`aas-proxy::inject`, per frontend, so the launched binary talks to the proxy and
skips its own auth): codex → write `config.toml` (`model_provider="aas-proxy"`, `base_url=<url>/v1`,
`wire_api="responses"`) + `models.json`, set `CODEX_HOME`/`AAS_PROXY_API_KEY`; claude → env only
(`ANTHROPIC_BASE_URL`, per-run `ANTHROPIC_AUTH_TOKEN`, slot→model remap, drop gateway
discovery); grok → `config.toml` per-model blocks + `GROK_HOME`; Pi → custom-provider
`models.json`/`settings.json` + `PI_CODING_AGENT_DIR`. All frontends use the same
per-run proxy token. Explicit scratch homes override inherited agent-home variables. A
standalone `aas proxy` locks its home (`<profiles>/.agents/<frontend>-<name>`) while it runs, and
takes `.agents/proxy-2/…`, `proxy-3/…` while an earlier one is in use. Grok's
`always-approve` mode is emitted only for an explicit `--bypass`. Model registry
(`aas-proxy::models`) resolves picker `id` → real `{model, effort}`, override precedence
`env(AAS_<PROV>_MODELS) > <config>/models.json > live Grok/Z.AI catalog > defaults`. Codex defaults
cover GPT-5.6 Sol/Terra/Luna with GPT-5.5 fallback, and Claude tier aliases map to safe effort rows.

---

## 10. Usage Concurrency Model (the `list -u` win)

`aas list -u` collects every `(provider, account)` pair, then runs, concurrently via
`tokio::join_all` / `FuturesUnordered`:
1. `ensure_fresh` (auto-refresh an expired credential),
2. the live-system-credential match (mark "current in system"),
3. the provider `usage()` fetch.

Results are collected, then rendered **once** as a table (no interleaved partial output). A
single `indicatif` spinner covers the whole fan-out. A per-request timeout bounds the slowest
provider. This replaces `asx`'s sequential `await`-per-account loop.

---

## 11. Distribution & CI

- **Static binaries** for macOS (arm64 + x86_64, ideally a universal2), Linux
  (x86_64 + aarch64, musl for portability), Windows (x86_64).
- Release via GitHub Actions matrix (or `cargo-dist`) attaching artifacts to a tagged
  release, mirroring `asx`'s "Publish Release" workflow.
- **`install.sh` / `install.ps1`** detect OS/arch and download the matching binary — **no
  Node/nvm bootstrap** (the key simplification over `asx`).
- Optional: publish to Homebrew tap / `cargo install` later.

---

## 12. Testing Strategy

- Port `asx`'s unit tests (~1,894 LOC, 120 tests) into Rust `#[test]`/`#[tokio::test]`,
  preserving the exact assertions (JWT claims, wire transforms, share-flag resolution,
  usage parsing, keychain service-name derivation).
- **Golden/snapshot tests** (via `insta`) for CLI table output and proxy wire translations.
- **Wiremock**-based tests for provider `usage()` and proxy backends (deterministic HTTP).
- The proxy's streaming/retry behavior gets dedicated tests reproducing the scenarios from
  `asx` PR #3 (stream interruption, client disconnect, z.ai overload retry).

---

## 13. Phased Implementation Plan

TS `asx` remains the shipping version until `aas` reaches parity per phase.

- **P0 — Scaffold:** workspace, crates, clap skeleton, CI + release pipeline for static
  binaries, `.gitignore`, licenses.
- **P1 — Core:** `aas-core` (accounts store, profile homes, secure store + keychain),
  platform paths, `aas-import` (adopt asx). Port core tests.
- **P2 — Single-provider CLI:** `list` (+ parallel `-u` + table), `load`, `login`, `switch`,
  `status`, `rename`, `remove`, `sharing`, `refresh`; providers' auth + `usage()`. → daily-
  driver parity.
- **P3 — exec (same-provider):** home/env injection + sharing symlinks.
- **P4 — Proxy (cross-provider):** `aas-proxy` server + adapters + streaming + tool calls +
  sessions; port proxy tests. Highest risk, done last.
- **P5 — Distribution swap:** binary-drop installers; deprecate/wrap the npm package.

Risk note: P1–P3 (~2,900 LOC equivalent) port cleanly and quickly. **P4 (~1,650 LOC, the
streaming proxy) is the one real hazard** — budget the most time there and port its tests
alongside the code.
