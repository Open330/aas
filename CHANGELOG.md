# Changelog

All notable user-facing changes are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and releases use semantic versioning.

## [Unreleased]

## [0.3.3] - 2026-12-31

### Changed

- When the account picked is nearly out and one of another email domain is not, `aas exec <provider>` asks with
  `y`, `a` or `n` instead of numbers: this once, always, or keep the domains apart. A `y` from habit decides nothing for
  later. The other two are kept, for all providers, and the command that takes the answer back is named.
- A `claude -p` or `codex exec` that you type yourself asks the same instead of starting nothing. One that a script runs
  is stopped as before, with the command to run, and so is one that gets no answer for two minutes. On Windows all are.
- Whether accounts of different email domains may be mixed is asked again when you store one of another domain, if you have
  not decided it, and also after `aas import`. The question at a start names
  the agents and folders that `a` also counts for. So fewer scripts stop later for want of an answer.
- `aas login` says which email the sign-in is of, if the provider reports it.
- As long as email domains are kept apart, storing an account of a further one says what it shares with the other accounts
  of the provider and how to share nothing. If you have not decided it and there is no terminal to ask in, it also names
  the command to do so.
- `aas switch` says so if the current folder is for other accounts, which `aas exec` goes on picking there.
- Without a terminal the message for such a start is shorter and begins with the command to run.
- A run without a terminal, `claude -p` and `codex exec` end with 1 if they stopped at a usage limit and the agent itself
  ended with 0, so that a script does not take the message for an answer. That is so if aas can tell the conversation of
  the run from others.
- `claude -pc` and `-pr` count as `claude -p`.
- A run with `--fallback` says at its end which account it ended on.
- `aas setup` takes only `1` or `2` where it asks which accounts may be picked, no `y` from habit.
- **`aas owner --together` no longer opens a folder that you gave to one owner's accounts.** With a client's Claude account
  named by `aas here`, `aas exec codex` there picks only that client's Codex accounts and starts nothing if there is none,
  also if you said `--together`, or `--by-email` before 0.3.3. A script in such a folder can stop: name the account
  (`aas exec <account>`, also with `--anyway`), or add it with `aas here --shared <account>`. Other folders stay as they are.
  If you have not said whether domains matter, a start in such a folder does not ask it, and a script stops there only with
  nothing left.

### Fixed

- With nothing left, the message without a terminal no longer names `aas owner --by-email`, which does not let it start.
- `aas sharing --help` explains its options.

## 0.3.2

Not released by itself; 0.3.3 has these changes too.

### Changed

- Two starts by a provider's name (`aas exec claude`) now start nothing where they used to start, unless you have said
  whether email domains matter (`aas owner --together` or `--by-email`). A named account (`aas exec work`) starts as before.
  - **Without a terminal, on a nearly empty account:** if the account picked has a tenth or less left and one of another
    email domain has more than a tenth, aas exits with 1 and prints the command that runs that one. With no such account it starts as before.
  - **In a folder with accounts of its own:** a provider that the folder does not name is kept to the owners of the accounts
    it does name. With a client's Claude account named, your private Codex account is no longer picked there, and the client's is even if yours is the
    default; also by plain `codex` once it starts through aas. A conversation you go on with does not move to it. `aas here` shows it, and `aas here <account>` adds an account.

### Fixed

- `aas switch codex home` no longer suggests a Claude account.
- At a usage limit with no account to go on with, aas names those that are hidden or kept for another folder.
- After `aas owner --together` aas no longer suggests at a usage limit to say whose an account is.

## [0.3.1] - 2026-12-30

### Changed

- When the account picked is nearly out and one of another email domain is not, `aas exec <provider>` asks once whose
  accounts they are, and keeps the answer: start on the other one this once, always pick among all accounts, or keep the
  domains apart and use this one up first. Before, it asked at every start. Enter alone decides nothing, and nothing goes
  to another domain without an answer: a `y` is asked about again. Without a terminal nothing changes.
- `aas setup`, and the first login that brings a second email domain, ask whether any account may be used for any work.
- `aas usage` shows both accounts, the one that starts first, and how to decide where `aas exec <provider>` would ask.
- When `claude -p` ends at a usage limit, aas also names the command that goes on by itself in a script (`--fallback`).

### Fixed

- `aas status` no longer says `the active one` for a provider that has no active account.

## [0.3.0] - 2026-12-30

**Changed default:** if your accounts have several email domains, `aas exec <provider>` picks only among accounts of
the same domain as the default one, and a run that cannot ask (a script, `claude -p`, `codex exec`) can stop when
those have 0% left. To pick among all accounts as before: `aas owner --together`.

Tested with made-up logins only. Not tested yet: signing in and switching with real accounts, a real Keychain,
and Windows beyond the automatic checks.

### Added

- `aas here <account>...` keeps a folder, and everything below it, to the accounts named. `aas exec <provider>`
  then picks only among them, and another account does not start there without `--anyway`. Plain `claude` and
  `codex` do the same after `aas here --setup`, which adds one line to the shell's startup file. Until then no
  rule is made without a yes, `--setup`, or `--exec-only` for `aas exec` alone. An account given to a folder is
  not picked elsewhere, unless named with `--shared`. `aas here` shows the rule, `--list` every folder, `--clear` removes it.
- When a Claude Code or Codex conversation started through aas ends at the usage limit, aas offers to open the
  same conversation on the next account with quota, or without a terminal prints the command. Only accounts
  that may run in the folder and share their conversations are offered. If it is known at the start that the
  account has nothing left, aas asks then whether to use the next one. The question names both logins if their
  emails differ and no owner is set.
- `aas owner <account> <company or client>` says whose an account is. aas then picks only among accounts of the
  same owner as the default one, and at the usage limit moves a conversation to another owner's account only
  after a `y`. Accounts without an owner belong together.
- **Accounts of different email domains are kept apart by default.** As long as you say nothing, an account is of the
  domain of its email. `aas exec claude` then picks only among the accounts of the default one's domain, even if
  another has more quota, and at the usage limit a conversation goes to another domain only after a `y`. Nothing
  changes if all your emails are of one domain or of public mail services such as gmail.com, for a new conversation while no
  account is the default one, or for an account that you name. An account with a public or an unknown email has no owner. aas says
  so once in a terminal. If the account picked is nearly out and another domain's is not, aas asks before it starts;
  where it cannot ask (no terminal, `claude -p`, `codex exec`) it starts nothing on an account with nothing left, and
  names the other. To pick among all as before: `aas owner --together`; back: `aas owner --by-email`.
  An account called `owner` now runs with `aas exec owner` only.
- `aas usage` ends with the open sessions that aas started, by account and folder; `aas sessions` lists each, also as
  `--json`. `aas switch` names those that are open on the account before, and `aas candidates --json` has `openSessions`.
- `aas spread on` shares new sessions out: `aas exec <provider>` then counts the sessions open on each account, also of
  several that start at the same moment. `--pick spread` does it for one start. Without either, the account is picked
  as before; the line of the pick says how many sessions are open on it, and names the command.
  Accounts called `sessions` or `spread` now run with `aas exec <name>` only.
- `aas setup` asks whether plain `claude` and `codex` may start through aas, and shows which accounts are kept apart.
  `aas load` and `aas login` do the same once, in a terminal, when a second account is stored. Enter alone changes nothing. An account called `setup` now runs with `aas exec setup` only.
- The README has the first steps only; the details moved to `docs/guide.md`.
- `aas work switch` and other commands after the account start nothing any more: aas gives the right order. Before, the word
  went to the agent as a prompt. `aas exec work -- <word>` still passes it on. A mistyped account as the first word gets
  a suggestion too.
- `aas shim uninstall` names the folders that plain `claude` or `codex` then no longer keeps to.
- When the account picked is nearly out, `aas exec <provider>` names another owner's account that has quota.
- `aas shim install --setup` puts the wrappers first on `PATH` in new terminals, with one line in the shell's
  startup file. `aas switch` mentions it as long as plain `claude` or `codex` starts without aas.
- `aas candidates` has the reasons `not_for_this_folder` and `kept_for_another_folder`, and `aas list` shows
  the folder an account is kept for.

### Changed

- An account stored by `aas load` keeps working after `aas switch` to another one: `aas exec` and
  `aas export` now run it under its own home, beside the account in use, instead of asking to switch the
  whole machine back. `aas exec <provider>` can pick it too. If the login in use may be a newer copy of
  the same account, aas still asks to switch, as the stored one can be out of date.
- `aas exec <provider>` always names the account it starts if more than one is stored, also when only one may be
  picked or it falls back to the active one, and `--fallback` says which accounts come next.
- `aas status` shows what runs in the current folder and terminal if that is not the active account, and lists
  providers without an account on one line.
- `aas usage` ends with the account `aas exec <provider>` would start next and why, and says when the active
  one is nearly out, with the command that goes on with the last conversation on the next one. It shows what is left of each window beside what is used. The line of an automatic pick
  shows all windows of the account, not only the tightest.
- `aas exec <account>`, and plain `claude` or `codex` through aas's wrappers, say so if the account was nearly out
  at the last reading of its usage.
- `aas login` says which email the account has before the browser opens, and `aas export -o` says what to do if the
  file exists.
- `aas switch` says so if the terminal stays on another account because of `aas export`.
- `aas candidates` takes the provider without `--provider` too, and `usage`, `list`, `login` and `--fallback`
  suggest a command for a mistyped name or a wrong order, as the other commands do.
- `aas remove <provider> <name>` fails if there is no such account, instead of a warning only.
- `aas remove` asks first, and where nobody can answer, as in a script, it now needs `--yes`.
- `aas switch` says which account was active before, and how to go back.
- `aas login <provider>` without a name stops if other accounts of the provider are stored, instead of adding
  one under a default name.
- `aas exec` takes its options before the account as well (`aas exec -b work`), lists them in `--help`, and
  stops at a mistyped `--pick`, `--fallback` or `--anyway` instead of passing it to the agent.
- Before the first `aas switch`, `aas status` names the stored account the CLI is signed in to, as `aas list`
  does, instead of `(none)`.
- `aas candidates` without `--json` also shows what the ranking is made of: what is left of each window,
  when it resets, and the pace. The new part is a fourth column.
- A single word right after the provider in `aas exec <provider>` or `aas <provider>` now needs `--` before
  it if it is meant for the agent, as in `aas exec claude -- hello`. Options, sentences, paths, `/commands`
  and the agent's own commands such as `mcp` or `resume` are passed on as before.

### Fixed

- `aas import` no longer replaces a stored login by one of the same name with another email, Claude
  organization or ChatGPT workspace. It skips that account and says how to have both.
- `aas exec claude work` no longer runs whichever Claude account aas picks, with `work` as the prompt. If the
  word is an account, may be a mistyped one, or is not known, nothing starts and aas gives the command to use.
- For a mistyped account, `provider/name`, or a name and provider in the wrong order, `switch`, `refresh`,
  `export` and the other account commands name the account that was probably meant. `aas switch` no longer
  suggests `aas load` there, which would have stored the current login under the mistyped name.
- `aas export --all -o <file>` works with a file name without a folder, as in the README, instead of
  failing with `No such file or directory`.

## [0.2.18] - 2026-12-29

Tested with made-up logins only. Not tested yet: signing in and switching with real accounts, and a real
Keychain.

### Fixed

- `aas load <provider>` without a name no longer puts the login into a signed-out account that is of
  another organization or workspace, or while another account has this very login. If aas cannot tell, it
  stops and gives the commands to go on.
- On macOS, `aas switch claude` no longer reports a failure when the Keychain tool failed but the new login
  is in place, and says so if it cannot tell. If the tool fails while aas stores a login that is too long
  for the Keychain, the file with that login stays unless the Keychain still has the earlier one.

## [0.2.17] - 2026-12-28

Tested with made-up logins only, on macOS, Linux and Windows. Not tested yet: signing in and switching with
real accounts, and a real Keychain.

### Added

- `aas login <provider> <account> --replace` puts another login or key of the same email in the place of
  the one the account has. The account's settings and sessions stay.

### Fixed

- `aas login` with an existing account no longer replaces its login if aas can tell that you signed in to
  another Codex workspace, Claude organization or Grok team of the same email. It stops, leaves the
  account as it was and gives the commands to go on. `aas load` already did so. aas cannot tell if one of
  the two logins does not name its workspace or team.
- For Claude, aas now notes the organization when it stores a login, and also reads what Claude wrote down
  in the account's profile, so it can compare them after the login has expired. An account with neither is
  compared from its next sign-in on. What is written down can be out of date, for example if an older aas
  version replaced the login. A sign-in that is refused for that reason can be stored with `--replace`.
- Signing in to an account that has an API key or a long-lived token no longer replaces it. aas says so
  before the browser opens.
- `aas load` no longer stores what a signed-out CLI leaves behind, neither over an account's login nor as
  a new account.
- `aas load` of a Grok login no longer replaces a stored file that holds several sign-ins if one of them
  would be lost.
- `aas refresh` of a Grok API key says that it needs no refresh instead of asking you to sign in.
- `aas switch claude` leaves the logins of MCP servers in place, as Claude Code's own `/login` does. It
  used to put back the ones the account was stored with, and could lose newer ones. A server that you are
  not signed in to gets the login the account has, if any. A stored account keeps its own MCP logins when
  a switch, `aas load` or a new sign-in updates its login, and does not get those that are in use. An
  account with its own profile therefore needs its own sign-in to such a server in `aas exec`.
- On macOS, a Claude login that is too long for the Keychain together with the MCP logins is moved from the
  Keychain to `~/.claude/.credentials.json`, a plain-text file that only you can read. This is not new, but
  it can happen more often now that the MCP logins stay when you switch.
- `aas exec` of a loaded Claude account no longer stops with "not current in system" after you sign in to an
  MCP server in Claude.
- Renewing a stored Claude login also renews the CLI's own copy when only its MCP logins differ.
- On macOS, an `aas switch claude` that fails partway no longer loses what was in Claude's credentials file.
- When the CLI's own Claude login has expired, `aas switch` gives a command that renews that login. Inside
  `aas exec`, or with the `claude` shim, the old advice to start `claude` renewed a stored account instead.

## [0.2.16] - 2026-12-28

Tested with made-up logins only, on macOS, Linux and Windows. Not tested yet: signing in again and
signing out with real accounts, and a real Keychain.

### Changed

- The first `aas switch` no longer leaves new users stuck. If the agent's CLI was already signed in
  to an account that aas does not have, aas still refuses to replace that login, but now names it and
  gives the command that stores it.
- After adding an account, `aas login` says that the agent's own CLI does not use it yet, how to run
  it once or switch to it, and what to store before the first switch. The quick start and `aas --help`
  now begin with `aas load`.
- When a name is already used by another provider's account, the message says that a name can be used
  only once across all providers and suggests one, such as `work.claude`. The README used names that
  could not be created together, or were never created.

### Fixed

- `aas load` no longer replaces a stored account that has the same email but is of another Codex
  workspace, Claude organization or Grok team. Without a name it now stores the login under its own,
  or asks for a new name if that one is taken. If that cannot be told, as for a Claude account whose
  stored login has expired, it stops and gives the command that renews the account by name.
- Signing in again to an account made by `aas load` no longer overwrites the login of another account
  that the agent's CLI is using, which could be its only working copy. The CLI gets the new login only
  if it was using that account or the account is the active one, and then the other login is saved
  first.
- `aas remove` says when the agent's own CLI is still signed in to the removed account and how to give
  that login up, and so do the refusals of `aas switch`. Before, the next switch refused to replace it
  and only told to store it again.
- After signing in again to the active account, `aas login` says that the agent's own CLI gets the
  new login with `aas switch`.
- `aas list` and `aas usage` keep marking the Antigravity account that is current in the system after
  `agy` has renewed its token. The mark used to disappear although it was still the same login.

## [0.2.15] - 2026-12-27

Sharing on Windows was tried with a real Codex on one Windows PC with developer mode on. Not tested
yet with real tools: Claude Code and Grok, a PC without developer mode (aas then uses hard links for
files), and Codex not asking again about trusted hooks.

### Fixed

- `aas usage` asks for the usage again once a limit has been reset. For up to ten minutes it repeated
  the reading from before the reset, which showed `—` and `reset; not measured since`. Antigravity
  is read in the background, so there the first run still shows this and a later one the new usage.
- On Windows, accounts now share settings, sessions, skills, agents and hooks with the normal
  installation, as on macOS and Linux. Until now each account started with none of them, so for
  example Codex ignored `config.toml`. What an account already has of its own stays and is not
  shared: `aas sharing <account>` lists it and says how to share it. `agy` accounts on Windows still
  share nothing.
- On Windows, Codex no longer asks again about hooks that were already trusted.
- On Windows, installing while aas is running no longer ends with `Access denied` before it has
  added aas to the PATH. The running aas keeps its version until it is started again, and the next
  install removes the old file.

## [0.2.14] - 2026-12-27

These fixes were tested with made-up logins and, on macOS, a stand-in for the Keychain. Changes to a
real Keychain and renewals of real logins have not been tested yet.

### Fixed

- On macOS with `AAS_NO_KEYCHAIN=1`, Claude Code still keeps its own Keychain item for each profile
  and reads it before the file aas writes. Signing in to an account again, or giving its name to
  another login, therefore left sessions on the old login, and `aas remove` and `aas login` left a
  usable login in the Keychain. aas now updates, moves and deletes that item with the account, and
  says how to delete it when the Keychain is locked, also when a command such as
  `aas exec` renews the login, even if Ctrl+C ends aas there. It creates none for a profile without
  one.
- When Claude has renewed its own login outside aas, the copy aas stored can no longer be renewed.
  `aas refresh` then opened a new sign-in although a working login was there, and `aas usage` and
  `aas exec` only reported a revoked token. If that login has the account's email, they now give the
  command that stores it (`aas load claude <name>`), and no sign-in is opened.
- `aas usage`, `aas refresh` and `aas exec` end a report about a refused or expired Claude or Codex
  login with the command that signs in again. For Codex a refused login gave no command, and an expired one that
  could not be renewed led to a renewal that failed without a next step. `aas usage` repeats below
  the table any command that the table had to break over several lines.
- Signing in to an account while its usage is being read no longer leaves the old login's usage, or
  its rate limit, on the new one. aas reads the usage of the new login instead.
- On Windows, Ctrl+C while aas renews a Claude or Grok login no longer loses the login: aas stores
  the renewed one first and then stops, as on macOS and Linux. Closing the window should do the
  same, but that is not tested, and Windows ends aas after a few seconds.
- The Windows installer adds its folder to the user PATH without changing the rest of it. It replaced
  entries such as `%USERPROFILE%\bin` with the folder they meant at that moment.
- When the installers stop because the GitHub CLI is missing, too old or not signed in, they say
  why, give the commands of the safest way on, and say what checking only the checksum gives up. A
  missing sign-in used to show only `release attestation verification failed`. If the signature
  itself cannot be confirmed, they do not offer to skip the check.

## [0.2.13] - 2026-12-26

### Added

- `aas migrate` and `aas shim status` list zsh and bash startup-file lines that still name the old
  `asx` state directory, as `file:line` without the line's content. Such a line stops putting the
  shims on `PATH` once the old path is gone, so the bare `claude`/`codex` no longer follows
  `aas switch`, while `aas migrate` used to report that nothing was left. aas does not edit the
  files.
- `aas email <name> [address]` shows, sets or (`--clear`) forgets the email `aas list` shows for an
  account. A Claude long-lived token cannot report its owner, so those accounts stayed blank unless
  `accounts.json` was edited by hand; `aas login` now says so when it ends without an email.

### Changed

- `aas switch` first saves the login it is about to replace. The CLIs renew their login in place, so
  the copy in use was often the only working one, and switching threw it away. It now goes to the
  stored account it provably belongs to, unless that account already holds a newer copy. When aas
  cannot tell whose it is, or cannot read it, nothing is switched and the message says how to go on.
  Claude's owner, organization included, is looked up online with both the login in use and the
  stored one, so a renewed Claude login stops the switch while offline or once either has expired.
- `aas list --debug` says whether each credential is stored and readable. It printed the credential.
- `aas export --all` no longer prints every credential to a terminal. Piping and `-o <file>` work as
  before.
- The usage table shows resets more than a day away in days (`3d 5h` instead of `77h 10m`), as
  `aas exec <provider>` already did.

### Fixed

- A second `aas proxy` for the same account and frontend no longer takes over the first one's
  Codex, Grok or Pi settings. The agent of the first proxy was sent to the second one, which refused
  it. The second proxy now has a home of its own; use the variables it prints.
- Stopping aas while it renews a Claude or Grok login no longer loses the login. The old token stops
  working as soon as the server answers, so Ctrl+C, a closed terminal or the aas-bar time limit at
  that moment meant signing in again. On macOS and Linux aas now stores the renewed login first and
  then stops.
- When the login Claude Code itself uses cannot be given a renewed token, `aas refresh` says so and
  points to `aas switch`. It used to leave the old token there without a word.
- Getting started: `aas login` and `aas exec` name the agent CLI that is not installed, instead of
  `No such file or directory`. With no account stored, `aas list`, `aas usage` and
  `aas exec <provider>` say how to add the first one, and `aas switch <name>` says the account was
  not found.
- Commands that aas suggests quote an account name a shell would split, such as `my work`. Pasted as
  printed, `aas email my work <address>` failed.
- Starting several Codex sessions at once no longer loses hook trust from the shared Codex
  `config.toml`, and an edit made to the file at that moment is kept. Each session rewrote the
  whole file from the copy it had read.
- A login interrupted partway, for example with Ctrl+C, could leave its credential in a temporary
  profile for good. The next isolated login removes leftovers more than a day old (macOS and
  Linux).
- `aas export --shell fish` keeps a backtick in a value. It came out as a backslash and a backtick.
- `aas login` no longer replaces an account with someone else's. A browser signed in as another
  person silently overwrote the named account's credential, and every login without a name
  overwrote the same `personal.<provider>` account. Both are now refused and the stored credential
  is kept; `aas email <name> <address>` hands a name over on purpose.
- `aas export <name>` also unsets the variables another account's export may have set, and a
  home variable left by an earlier export or `aas exec`. After exporting a long-lived Claude
  account, exporting another one left the first token in the shell, and Claude kept using it. A home
  variable you set yourself and other providers' variables stay.
- `aas login grok <name>` with `XAI_API_KEY`, `GROK_API_KEY` or `GROK_KEY` in the shell stores the new
  sign-in. It stored that key instead and dropped the sign-in. `aas load grok` still loads the key,
  but no longer records the email of the separate login in Grok's own file for it.
- `aas load` no longer replaces an account with someone else's. Loading under the name of an account
  that belongs to another person, or without a name when `me@one.example` and `me@two.example` both
  come out as `me.<provider>`, overwrote the stored credential. Both are now refused; load it under
  a new name, or hand the name over with `aas email <name> <address>` first.
  For Claude and Grok it also refuses to replace a different credential of an account with a known
  email when it cannot tell whose the new one is (offline, a long-lived Claude token, or a Grok key in the
  environment).
- `aas login` for a system account no longer signs in over another account. Run from inside an
  `aas exec` session, or with the shim first on `PATH`, the native CLI was pointed at the session's
  or the active account's profile: the sign-in replaced that account's credential, and the old
  system login was stored under the name you gave. A `CODEX_HOME` (or the like) you set yourself is
  still used.
- `aas login claude <name>` run from inside a session aas started with a long-lived token stored
  that session's token under the new name and dropped the actual sign-in.
- A Claude login whose profile request fails takes the email from Claude's own record of the
  sign-in instead of leaving it blank.
- An account named `shim` or `active` no longer takes over the command of that name.
- `aas update` now updates the CLI sessions run. A direct `aas exec` (not through the shim)
  looked the agent up on `PATH`, while `aas update` updated the shim's pinned binary. With two
  installs, such as Codex standalone in `~/.local/bin` beside an npm copy, sessions kept running
  the standalone Codex while every update went to the npm one and reported it up to date.
  `aas exec` now runs the shim's pinned binary as well, so both commands act on the same CLI.
- The re-login hint for a rejected Claude token names the account and, for a long-lived one, adds
  `--long-lived`. It said `aas login claude`, which signs in to a separate `personal.claude`
  account and leaves the broken one as it was.
- `aas update` no longer runs `codex update` on the Codex desktop app's daemon copy
  (`~/.codex/packages/app-server-daemon`), which fails with "Could not detect the Codex
  installation method". It now says it cannot update that path, so you can pin the standalone
  launcher instead.
- A usage reading that aas could not renew no longer looks current. A 429 can hold off re-checks
  until the quota window resets, days later, and the reading behind it stayed on screen as a plain
  `100% used` although the quota had come back and another machine already showed 1%. A reading
  older than ten minutes is now marked `~100% used` with when it was measured, `aas usage --json`
  and `aas candidates --json` carry `uncertain` (and `worstRemainingUncertain`), and aas-bar shows the same without turning red.
- A Claude long-lived token account that hit a 429 is measured again once an hour instead of only
  when `Retry-After` ends, which can be days after its quota came back. Until then automatic account
  selection skipped it and `aas usage` kept its last reading. Each check is one tiny inference
  request on that account. Other accounts still wait for `Retry-After`. A check that hangs is given up
  after 2.5 seconds, one answered without `Retry-After` does not shorten the wait, and one that finds
  the token rejected says so instead of "rate limited".
- aas-bar shows resets more than a day away in days (`3d 5h` instead of `77h 10m`).
- Automatic account selection and `aas candidates` no longer skip an account as `quota_exhausted`
  because of a cached 100% from a window that has reset since. The `aas exec <provider>` pick line
  no longer quotes that old window's remainder either.
- `aas usage --json` leaves a meter whose window has reset since it was measured out of
  `remainingPct` and `worstRemainingPct`, which reported the old window's remainder, often 0%. They
  are `null` when no current window is left; the raw meters are unchanged.
- The `aas usage` table shows a meter whose window has reset since it was measured as `—` with
  `reset; not measured since`, instead of the old window's `99% used` in red.
- aas-bar no longer counts a window that has reset since it was measured as `worst 0% left`, nor
  sorts that account to the top as exhausted. With no current reading left it says `reset; not measured`, and it now redraws at the reset instead of at the next refresh.
- An aas-bar meter row whose window has reset since it was measured is a neutral `—` instead of the
  old window's percentage and colour.
- The BarShelf usage widget no longer shows a green `100% left` when there is no number to show, and
  a meter whose window has reset since it was measured is a neutral `—` instead of the old value.
  Meter rows change colour at the same point as the card and header; at exactly 90% used the row
  was red under an amber card.
- The BarShelf usage widget marks an uncertain reading with `~` and shows it in amber. The header
  stays red while a confirmed account is under 10% (`worstConfirmedRemainingPct` in
  `aas usage --json`).
- A Z.AI or Kimi key the provider rejects (401 or 403) no longer keeps showing the last cached usage
  behind the error. The error text now names the status as `HTTP 401`, as for other providers.
- A Grok account with a monthly limit of 0 is no longer shown as `100% used`.
- Renewing a Grok account's token no longer signs the native Grok CLI in as that account. After
  `aas switch`, a plain `aas usage` could replace the active login with another account's, and a
  failed native write put the already spent refresh token back in the vault.
- `aas refresh` on a Grok account no longer opens a login because of a network error, a rate limit
  or a server fault.
- Renewing a Claude token keeps the rest of the credential document, such as MCP server logins,
  instead of saving only the sign-in.
- `aas exec` on a system account whose login the CLI has renewed also names `aas load`, which keeps
  the renewed login. It only suggested `aas switch`, which overwrites it with the older one.
- `aas refresh` no longer opens a login for an isolated Claude account that a running session renewed
  at the same moment.
- Starting Claude no longer replaces a profile's `.claude.json` that exists but cannot be read.
- `aas update` no longer hands the shell's tokens and vault passphrase to package managers and
  installers, and agents no longer inherit `AAS_CLAUDE_CODE_OAUTH_TOKEN`, `AAS_AGY_TOKEN_JSON` or
  `GROK_KEY`.
- The temporary copy made while rewriting a Codex `config.toml`, which can hold MCP tokens, is
  private from the start and is removed when the write fails.
- `aas import` no longer quotes a malformed bundle's contents, which can be a credential, in its
  error.

## [0.2.12] - 2026-12-10

### Fixed

- Launching Claude through aas no longer corrupts the profile's `.claude.json`. Every
  `aas exec … claude` rewrote that file to set `hasCompletedOnboarding`, with a plain truncating
  write that could land just after Claude's own; when many Claude panes started at once (a tmux
  restore) it left `{"hasCompletedOnboarding":true}` over the head of the real config. Claude set
  the file aside as corrupted and started fresh, forgetting every trusted folder, so each
  restored pane stopped on the folder-trust prompt. aas now writes only when the flag is missing,
  never replaces a file it cannot parse, and replaces it atomically.

## [0.2.11] - 2026-12-09

### Added

- `aas hide <name>` / `aas unhide <name>` keep an account out of automatic picks. A hidden
  account is skipped by `aas exec <provider>`, reported by `aas candidates` as ineligible with
  reason `hidden`, marked in `aas list`, and still runs when named. Signing in to it again
  keeps it hidden.

### Fixed

- No more macOS keychain prompts around agy. aas now starts agy with
  `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=true`, which keeps each account's credential in its profile's
  token file without reading or writing the shared login-keychain item. The keychain workaround
  from 0.2.9 hid `~/Library/Keychains` from agy profiles, so every token renewal made macOS ask
  for a keychain it could not find; profiles see the keychain again (also for `gh` and git
  inside an agy session).

## [0.2.10] - 2026-12-09

### Fixed

- An agy started by aas (`exec`, `usage`, `login`) is no longer rerouted by an installed `agy`
  shim to the active account, which made `aas usage <account>` report the active account's
  quota and `aas login agy` sign into it. Reinstall the shim (`aas shim install agy`) to pick
  this up.
- `aas update` keeps `HOME` for the installers it runs; it was removed along with the agent
  homes once agy, whose home is `HOME`, joined them.
- `aas exec <account> -- <args>` forwards everything after `--` to the agent. The separator was
  dropped, so `-d`, `-b`, `--fallback` or a provider name were taken by aas instead.
- `aas exec agy` waits for a first live usage read instead of giving up after 4 seconds, and
  runs an account when none is active rather than failing.
- A system-profile agy account stays current after agy renews its token in place.
- Meters of agy's non-Gemini model groups (`claude 5h`) count their reset window when ranking
  accounts and show the share of it left.
- A signed-out agy account no longer keeps showing its last usage; an agy usage failure with no
  output reports the exit status.
- A background refresh of an account named after a provider refreshes that account.
- Inside an agy session, aas resolves its state directory from the real home.

## [0.2.9] - 2026-12-08

### Fixed

- Keep agy accounts apart on macOS. agy files its credential in a single login-keychain item and
  reads it before the profile's token file, so once any agy run outside SSH had written that
  item, every agy profile signed in, and reported usage, as that one account. agy profiles no
  longer see `~/Library/Keychains`; existing profiles drop the link at their next launch.

## [0.2.8] - 2026-12-08

### Changed

- `aas usage` no longer waits about 5 seconds for agy. Once agy's snapshot is older than 10
  minutes (up to a day), the last reading is shown at once, marked with its age, and a background
  `aas usage <account> --fresh` refreshes it for the next call. Auto-pick (`aas exec agy`) gets
  the same reading instead of timing out to the active account.

## [0.2.7] - 2026-12-08

### Added

- Support the Antigravity CLI (`agy`, alias `antigravity`): `aas login agy` (headless-friendly
  URL-and-code sign-in, or a token passed in `AAS_AGY_TOKEN_JSON`), `aas exec`, `aas usage`
  (5-hour and weekly quota), `aas switch`, `aas shim` and `aas update`. Each account runs with
  its own profile as `$HOME`, with the rest of the real home linked in.

### Security

- Update `serde_json` to 1.0.157 (RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659).

## [0.2.6] - 2026-12-07

### Changed

- Update `age` to the latest patch release in the 0.11 series.

### Fixed

- Keep long streamed responses alive through the proxy. Only the wait for response headers is
  limited to 120 seconds; a stream now ends only after 5 minutes without data, instead of being
  cut off 120 seconds after the request started.
- Renew a cross-provider session's backend credential when the upstream rejects it with 401,
  and retry the request, instead of failing every request until the session restarts.
- Resolve the Rust forward-compatibility warning in the build-time macro used by `age`.
- Let `aas exec` exit after an automatic account-pick timeout even while another process
  holds a usage fetch lock.
- Restrict access to the default credential store when the Windows installer creates it.
- Resolve npm's Windows `.cmd` launchers when running or signing into an agent and when
  refreshing Codex credentials.

## [0.2.5] - 2026-11-23

### Fixed

- Keep explicitly isolated profiles in their own homes after switching accounts. Require
  system profiles to have the selected credential active before launching from the native home.
- Remove shared-state links when profiles opt out of sharing, keeping profile files and Codex's
  local `skills/.system` directory.
- Report interrupted proxy responses as errors and discard buffered tool calls when upstream
  fails before completion.
- Let the BarShelf alerts widget recover when successful quota readings return above the
  threshold, including when Pi or another account reports without a percentage.

### Changed

- Update the `url` dependency to 2.5.9 and replace `chrono` with Jiff.

## [0.2.4] - 2026-11-16

### Fixed

- Codex profiles no longer share `skills/.system`. Codex rewrites that directory on start
  whenever it holds another build's bundled skills, so the desktop app, its daemon and CLI
  sessions of different versions kept deleting each other's copy and invalidating every
  session's skills cache. A profile's `skills` is now a directory of links to the user's skills
  with a `.system` of its own; a skill installed from inside a profile still moves to the
  provider home and reaches every profile. `aas migrate` converts existing profiles at once.

## [0.2.3] - 2026-11-13

### Fixed

- A Codex profile with its own `config.toml` also takes hook trust the user granted in
  `~/.codex/config.toml`, when the hash matches the hook the profile declares. Such a profile
  previously asked again after its hooks were rewritten, even though the same hooks were
  trusted for every linked profile.

## [0.2.2] - 2026-11-13

### Fixed

- A Codex profile with its own `config.toml` (not linked to `~/.codex/config.toml`) keeps the
  hook trust it recorded under the profile's earlier path. Such entries are keyed by path, so
  after the move to `…/aas` (or an account rename) Codex asked to review every hook again.

## [0.2.1] - 2026-11-13

### Fixed

- On macOS hosts with `AAS_NO_KEYCHAIN=1`, the move to `…/aas` now also carries Claude Code's
  own Keychain item to the new profile path and keeps the two in step until
  `aas migrate --finish`. aas keeps its copy in the profile file there, but Claude Code still
  writes its item whenever the Keychain is unlocked and reads it first, so a session started
  from the new path could fall back to an older token.

## [0.2.0] - 2026-11-13

### Added

- `aas migrate` shows what is left of the old `asx` state directory, and `aas migrate --finish`
  removes the old path's link, its macOS Keychain items and the Codex hook trust recorded for
  old profile paths once no running agent still uses them.

### Changed

- **State moves from `…/asx` to `…/aas`.** The first run of this version renames the directory
  (`~/Library/Application Support/asx` on macOS, `~/.config/asx` on Linux, `%APPDATA%\asx` on
  Windows) and leaves `asx` as a link to `aas`, so agents already running keep their profile.
  Each macOS Claude profile's Keychain item is copied to the name for its new path, and until
  `aas migrate --finish` the two items are kept in step so a token rotated by a running
  session is not lost. Shims now live in `…/aas/shims`; update `PATH` entries that name
  `…/asx/shims`.
- Environment variables use the `AAS_` prefix: `AAS_<PROVIDER>_MODELS`, `AAS_MODELS_CONFIG`,
  `AAS_CLAUDE_CODE_OAUTH_TOKEN`, `AAS_<PROVIDER>_API_KEY` for `aas login`, `AAS_KEEP_CONTEXT`
  and `AAS_DEBUG`. The `ASX_` names are no longer read.
- The cross-provider proxy identifies itself as `aas-proxy` (provider id, model owner, response
  ids, `claude-aas-` model prefix, `[aas-proxy]` messages).

### Removed

- `aas import` without a file, which only reported the shared `asx` state. `aas import` now
  requires a bundle file (or `-` for stdin).

### Fixed

- `aas exec` carries Codex hook trust to a profile from wherever the user granted it. Codex
  hashes a hook by what it does, not where it is declared, so aas now recomputes each hook's
  hash and copies a grant made in any profile (not only `~/.codex/config.toml`) onto the
  profile being launched. It also refreshes a profile entry left stale after a hook is
  rewritten, for example by `tend init`. A hook the user has trusted nowhere is left for Codex
  to ask about.
- The CLI's end-to-end tests run with a private `HOME`, so they no longer add hook trust
  entries for temporary profiles to the developer's real `~/.codex/config.toml`.

## [0.1.16] - 2026-11-12

### Security

- Proxy runs (`aas exec <kimi> claude`, `aas proxy <kimi> …`) refuse a stored Kimi endpoint
  that is not one of the known Kimi hosts before the API key is sent anywhere. A hand-edited
  store or an imported bundle could previously point the key at any host; `aas login` already
  enforced the host table.
- Grok frontend `config.toml` values (model ids from remote catalogs, the default model, base URL
  and token) are written as quoted TOML strings, so a hostile model id cannot add tables such as
  `[ui] permission_mode = "always-approve"` or a second `[model.*]` with another `base_url`.
- Bundled SQLite 3.54 (`rusqlite` 0.41) clears RUSTSEC-2026-0459.

### Added

- `aas update [provider…]` updates every agent CLI `aas exec` launches in one step, using the
  shim-pinned CLI when one is installed. npm/pnpm/bun globals and Homebrew installs go through
  their package manager; Claude native, Codex standalone and Grok installs run their own `update`.
  Agent home variables are cleared first, so an update started inside `aas exec` cannot install
  into one account's profile. Superseded standalone releases (about 300 MB each) are removed unless
  `--no-prune` is given; a release a running process still executes from is kept. `--dry-run`
  shows the commands and what would be removed.
- BarShelf: an opt-in aas Alerts widget notifies once when the worst remaining quota drops to a
  threshold and once when every account has reset; a failed or partial reading never counts as
  a reset or re-arms the low alert.

### Changed

- `aas exec <provider>` (and the bare `aas <provider>`) now auto-picks the account with the most
  quota left relative to the time left in its window, instead of the active account. The tightest
  window binds each account, nearly exhausted accounts sink, and the pick and its reason are printed
  to stderr. When usage is unavailable within 4 seconds or no account qualifies, the active account
  runs as before; `--pick active` always runs it. Accounts given as `--fallback` are not picked.
  A provider with accounts but no active one now runs instead of failing. Naming an account is
  unchanged.
- `aas candidates` ranks eligible accounts by the same pace score and reports it as `paceScore`.
- `aas shim status` and `aas shim install` list other installations on stderr next to their
  warning, so the two cannot be reordered.

### Fixed

- `aas update` and `aas shim status` read the CLI path from the earliest shims, which name it
  only in `exec '<path>' "$@"` lines.

## [0.1.15] - 2026-11-05

### Fixed

- Claude Ultra is recognized directly and from legacy Max 20x subscription metadata, including
  cached table/menu-bar labels. Plan migration does not imply verification: server-reported 5h
  meters remain visible, while missing/null windows are omitted. Weekly-only responses and
  camelCase reset timestamps are supported. Long-lived token plans remain unknown.

## [0.1.14] - 2026-10-25

### Added

- `aas shim install <provider> --bin <path>` selects a specific CLI installation when multiple
  copies exist. Install and status warn about alternatives on PATH, so updating an unused npm
  copy while a standalone copy is pinned is visible.
- `aas exec <provider>` (and the bare `aas <provider>`, and `aas proxy <provider> <frontend>`) runs
  that provider's active account, so `aas exec codex` no longer answers `Account not found: codex`
  for a name the rest of the CLI already understands. A stored account whose name happens to match
  a provider still wins, so an account called `codex` keeps addressing that account; a provider
  with no active account says so rather than guessing at one.

### Fixed

- Codex refresh restarts an existing daemon for the affected profile, including unchanged-token
  refreshes that repair authentication made stale by an external token update. Matching native
  credentials are synchronized before restart; failures preserve rotated tokens and report an
  error without forcing login. Maintenance commands bypass account-routing shims.
- TLS certificate verification uses patched rustls-webpki 0.103.16 and webpki-roots 1.0.10.
- Tokio is updated to 1.53.3 to address its AsyncFd I/O safety advisory.

- Windows Codex profile renames release the native lock probes before moving the directory,
  avoiding an access-denied error after sessions have already exited. Unused SQLite statement
  cache/WebAssembly dependencies are disabled, and rustls is updated to its patched release.
- `aas usage` no longer launches the full `codex doctor` diagnostic before usage or again after
  HTTP 401/403. Expired Codex tokens return immediately with refresh/login instructions. A separate
  60-second failure cache suppresses repeated errors without replacing successful quota snapshots;
  `--fresh` bypasses it and native credential changes invalidate it immediately. Authentication
  failures discard earlier quota observations instead of presenting them as usable current data.
- `aas shim status` reports the executable recorded in the installed wrapper, rather than a new
  PATH lookup that could disagree with the executable actually launched. Missing targets are flagged.
- Registering a Claude long-lived token no longer calls the unsupported OAuth profile endpoint
  to discover an email. Existing email metadata is preserved; new token-only accounts may have
  no email to display.
- Renaming an idle Codex account updates profile-local SQLite rollout paths so saved conversations
  can still be resumed. Native session/maintenance locks prevent renaming a live profile. History
  path changes are rolled back with the profile if the account/active-marker transaction fails.
- Codex refresh inspects the resulting access-token expiration instead of treating a successful
  native command or file rewrite as proof of renewal. Expired or unverifiable tokens return a
  failure; a native CLI/access failure no longer automatically starts login. `exec` and `proxy`
  stop when automatic credential refresh fails instead of silently launching with stale auth.

- Codex launches with a home too long for its Unix daemon control socket automatically use
  `--no-daemon` when the installed CLI supports it. This prevents `path must be shorter than
  SUN_LEN` startup failures with isolated macOS profiles while retaining profile data and
  resume/fork arguments. Explicit remote connections and older CLIs are left alone.

- Claude long-lived usage probes retain quota headers from HTTP 429 responses instead of
  discarding them. Cached quota remains visible while automatic refresh honors Retry-After;
  deferred refresh is distinguished from a live failure. `aas usage --fresh` can explicitly
  recheck a long-lived probe once per minute, including gates saved by older versions.
  Long-lived probes also skip the unsupported OAuth profile request.

- A shim's re-entry guard no longer reaches the agent it launched. The shim exports `AAS_SHIM` so
  `aas exec` cannot resolve its way back into the shim through PATH, but the variable then stayed
  set for the agent and everything the agent started — a shell, or a tmux server that holds it for
  every shell it will ever spawn afterwards. Each of those took the shim's guard branch on the
  first line and ran the bare CLI unrouted, so `claude` and `codex` quietly stopped following
  `aas switch` for the rest of that server's life. `aas exec` now drops the guard alongside the
  binary hand-off it already dropped, and the shim unsets it before handing over to the real CLI —
  the two paths by which the agent can be reached.

## [0.1.13] - 2026-09-22

### Fixed

- `codex update` run from inside `aas exec` no longer installs into the one account's profile.
  Codex derives its package root from `CODEX_HOME` (`$CODEX_HOME/packages/standalone`) but always
  writes the launcher to `~/.local/bin/codex`, so an in-session update unpacked the release into
  that profile and repointed the launcher every other account shares into it — each profile
  drifting to whichever version it last happened to update itself to, and the shared launcher
  dangling if that account was ever renamed or removed. A profile home is now linked to the
  package root of the native install, so one install sits behind every profile and an in-session
  update moves them all together. Unlike the shared-state categories the link is not opt-in: a
  profile that shares nothing still has to update the runtime it is running, not a private copy.

## [0.1.12] - 2026-09-22

### Added

- `aas shim install` puts a small wrapper for each agent CLI in `<config>/shims`, so a bare
  `claude` or `codex` runs under whichever account `aas` has active. `switch` already writes the
  credential to the provider's native store, but that is impossible for a Claude **long-lived**
  token: Claude Code accepts one only through `CLAUDE_CODE_OAUTH_TOKEN` and reports "Not logged in"
  when the same credential is placed in its Keychain item or `.credentials.json`. After migrating
  an account to a long-lived token, `switch` therefore stopped affecting the bare CLI. The wrapper
  re-enters through `aas exec <active>`, the one path that knows how to hand every credential shape
  to the agent, and resolves the account per invocation so it cannot drift from a written-once
  file. Arguments are forwarded after `--` so agent flags that `aas exec` also defines (`--debug`,
  `-b`) still reach the agent, and a missing active account or unavailable `aas` falls through to
  the real CLI rather than failing the command.
- `aas active <provider>` prints the active account name on stdout and exits 1 when none is set —
  the machine-readable counterpart to `status`, used by the shims.

### Added

- `AAS_NO_KEYCHAIN=1` keeps Claude credentials out of the macOS Keychain, storing them in the
  profile's owner-only `.credentials.json` instead. A non-interactive SSH session cannot reach the
  login Keychain — a GUI login does not unlock it for that session, and securityd will not prompt
  where there is no UI — so on a Mac administered over SSH the Keychain silently stops being a
  dependable store: a credential written while it happened to be unlocked reads back as *missing*
  once it relocks, because `get_secret` cannot tell "locked" from "absent". Opting such a host out
  gives it the same file store every non-macOS host already uses. Set it in `~/.zshenv`, not
  `~/.zshrc`, since `ssh host '<cmd>'` is non-interactive and never reads the latter. This governs
  the aas-managed profile store only; where the *native* Claude credential lives stays Claude
  Code's decision.

### Fixed

- `aas export <claude-account>` now names the profile home alongside a long-lived token instead of
  only the token. Claude Code accepts such a token only through `CLAUDE_CODE_OAUTH_TOKEN` and
  prefers it over whatever the config dir holds, so the two belong together — as `aas exec` has
  always installed them. Exporting the token alone left the shell authenticated as the account
  while the agent wrote its history, settings and todos into `~/.claude`, silently losing the
  profile isolation for exactly the accounts that use a long-lived token. `grok` already exported
  its home and its key together.
- `aas exec <account>` no longer drops the profile home when the caller's shell already points at
  that same profile. `exec` exports `CLAUDE_CONFIG_DIR` (and `CODEX_HOME`, `GROK_HOME`,
  `PI_CODING_AGENT_DIR`) to scope the agent, so every shell opened inside an agent inherits it —
  and a tmux server started in one copies it into the global environment of every shell it will
  ever spawn afterwards. On the next run the account's *own* value came back in, aas read the
  profile's credential as the live system credential, concluded the account was already the system
  profile, and launched the agent with no home at all. Claude then read `~/.claude`, where the
  session was not, and answered `No conversation found`. A provider home that points inside aas's
  own profiles root is now understood as one aas handed out, never as the user's install, so the
  same account exec'd from inside itself gets its profile back. This also stops `aas list` from
  marking such an account "current in system", `aas switch`/`aas load` from reading and writing the
  profile's Keychain item instead of the system one, and — the sharpest of them — `aas exec`
  against a *different* account from re-pointing that account's shared-state symlinks
  (`projects/`, `todos/`, `settings.json`, …) at the inherited profile rather than `~/.claude`.
- A system-profile launch keeps a provider home the caller exported themselves. `exec` clears
  every inherited agent home so a parent's profile cannot leak into the child, then installs the
  one it chose; a system profile installs none, which silently erased a custom install path too.
- An account whose credential is only live through an ambient `CLAUDE_CODE_OAUTH_TOKEN` is no
  longer mistaken for the system profile. `exec` injects that variable itself, so a shell opened
  inside an aas-launched agent carries the very token the next launch compares against. Whether an
  account has been materialized into the provider's native store is now answered by that store
  alone.
- `aas refresh <codex-account>` no longer reports `native refresh failed` for a healthy account.
  Codex refreshes lazily, so the CLI often runs and deliberately leaves `auth.json` alone; that was
  collapsed into the same answer as "codex could not run at all". Accounts that `codex login status`
  reports as `Logged in using ChatGPT` were being described as failing to refresh. The three
  outcomes are now distinct — rotated, left unchanged, and genuinely failed — and only a rotated
  credential is worth retrying a 401'd usage fetch with, since retrying an unchanged one just
  repeats the same 401.

- Shims no longer hijack a call that already chose its own backend. Wrappers that point Claude Code
  at a third-party Anthropic-compatible endpoint (Kimi, GLM, an internal proxy) export their own
  base URL and token and then invoke `claude` by name — which finds the shim. Re-entering through
  `aas exec` stripped those credentials and substituted the active account's, leaving the call
  aimed at the third-party endpoint while authenticating as Anthropic. The wrapper now defers to
  the real CLI whenever the environment already carries an endpoint or credential for that provider
  (`ANTHROPIC_BASE_URL`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CONFIG_DIR`, and the codex/grok/pi
  equivalents). An empty value does not count as a choice, so the `CLAUDE_CODE_OAUTH_TOKEN=""` such
  wrappers set to clear Anthropic auth still routes normally.

- `aas usage` works again for Claude accounts holding a long-lived `setup-token` credential. Such
  a token carries inference scope only, so `/api/oauth/usage` answers 403
  `oauth_scope_insufficient` and those accounts reported no quota at all — the cost of migrating an
  account to the long-lived token that multiple machines can share. Anthropic returns the same
  numbers as `anthropic-ratelimit-unified-*` headers on every `/v1/messages` response, which the
  token *is* allowed to make, so quota for these accounts now comes from a minimal completion
  request (~8 input and 1 output token, measured not to move the utilization it reports). Accounts
  on a normal OAuth credential keep using the usage endpoint.

- A recorded rate-limit backoff no longer outlives the credential it was recorded for. Every path
  that replaces or removes a credential cleared the usage snapshot but left the 429 backoff in
  place, so an account whose token had just been re-imported or re-logged-in kept being reported as
  rate limited until the window happened to expire, and a removed account left its entry behind
  forever. Clearing the snapshot and the backoff is now a single operation used by import, login,
  the Grok refresh, rename and remove.

## [0.1.11] - 2026-09-05

### Fixed

- `aas exec <codex-account>` no longer stops at Codex's "Hooks need review" prompt on a profile's
  first run. Codex records hook trust against the *absolute path of the config file* that declared
  the hook, and `aas` symlinks the shared `config.toml` into each profile home — so every profile,
  and every profile again after an account rename, looked like a brand-new source of untrusted
  hooks. The trust already granted to the Codex system config is now copied onto the profile's
  config path before launch, and entries left behind by renamed or removed profiles are pruned.
  Nothing is trusted that the user had not already trusted in `~/.codex/config.toml`, and a profile
  with an isolated (non-shared) `config.toml` is left untouched.

## [0.1.10] - 2026-08-24

### Fixed

- `aas usage` no longer fails with a bare 404 for Kimi accounts on the subscription console. Quota
  reporting is now chosen per API host rather than per provider: Kimi's per-token platform serves a
  balance, while the subscription console publishes no quota endpoint at all and answers only
  `/v1/me`. The console now reports the account's plan tier and states that the host publishes no
  quota, and a failed identity lookup degrades to the same note instead of masquerading as a quota
  error.
- `aas export` emits `KIMI_API_KEY` and `MOONSHOT_API_KEY` for Kimi accounts, instead of reporting
  "Nothing to export".
- The proxy's fallback model catalog follows the account's host. Kimi's subscription console serves
  `kimi-for-coding`, not the `kimi-k2-*` line, so the built-in fallback previously offered models
  that host does not have. Live discovery is unchanged and remains authoritative.

## [0.1.9] - 2026-08-24

### Added

- Added Kimi (alias `moonshot`) as a provider, so `aas exec <kimi-account> claude` runs Claude Code
  against a Kimi backend. `aas login kimi --endpoint <moonshot-ai|kimi-code|moonshot-cn>` selects
  the platform that issued the key, validates the key against it, and records it on the account —
  Kimi's platforms issue keys that are not interchangeable. Only hosts known to the provider table
  are accepted, so a tampered store cannot redirect a credential elsewhere.
- Added live Kimi model discovery against the account's own endpoint, with built-in choices as the
  fallback.
- Release installers now verify the archive's GitHub build-provenance attestation against this
  repository's release workflow. Constrained or offline hosts can set `AAS_SKIP_ATTESTATION=1`,
  which gives up publisher authentication and keeps checksum-only integrity verification.

### Changed

- API-key providers (Grok, Z.AI, Kimi) are now driven by one provider table covering env var names,
  API hosts, auth style, key validation, quota strategy, and login method, replacing per-provider
  branches in every adapter function.
- Backends that already speak the agent's wire protocol are relayed instead of translated: the
  proxy rewrites only the model id and credential and streams the reply back byte for byte. Routing
  an Anthropic request through the COMMON intermediate dropped `cache_control`, thinking blocks, and
  image parts, which silently disabled prompt caching on a per-token-billed backend.
- Rust CI and the release quality gates run on Linux, macOS, and Windows; release smoke tests drive
  both installers against the release candidate, including a rejected checksum.

### Fixed

- A backend error mid-stream now flushes buffered tool calls and terminates the stream once, instead
  of appending a synthetic "ended unexpectedly" terminator after a real error. Non-streaming
  requests answer 502 rather than returning a truncated success body.
- `aas status <provider>` and `aas remove <provider> <name>` now normalize the provider name, so
  aliases resolve the same way they do everywhere else.
- `aas import` exits non-zero when the bundle produced conflicts or failures.
- `install.ps1` compares normalized PATH entries, so a prefix collision no longer skips the PATH
  update.
- The aas-bar usage cache reports a failed write instead of dropping it silently, and
  `build-app.sh` keeps the previous known-good bundle until the staged replacement is signed and
  verified.

### Security

- Keychain reads distinguish an absent item from a locked or unavailable Keychain, so rename and
  import can no longer orphan or overwrite a live credential when the Keychain is unreachable.
- Account removal quarantines the profile home and cleans it up only after metadata commits;
  account and active-marker writes roll back together, so a failed removal cannot leave a
  half-deleted profile.
- Credential mutations run under a provider-wide lifecycle lock, so concurrent commits can no longer
  publish metadata from one login with the secret from another.
- Grok token refresh rejects any stored OIDC issuer other than `https://auth.x.ai` and no longer
  follows redirects.
- `aas login` for an isolated profile authenticates into a throwaway staging home and commits over
  the existing profile only after the provider validates the new credential, so a failed re-login
  leaves the previous session intact.
- `aas exec` scrubs inherited provider credentials and home overrides before injecting the selected
  profile, so an ambient key cannot reach the launched agent.
- `aas export --out` creates its destination `O_EXCL` at mode 0600 and refuses plaintext file export
  on Windows, where owner-only ACLs cannot be guaranteed.
- Account storage rejects names that collide only by case (they break once a bundle reaches a
  case-insensitive filesystem) and terminal control characters in account fields.

## [0.1.8] - 2026-07-15

### Added

- Added Pi as a first-class provider, including native `auth.json` load/switch, isolated profile
  execution, shared state, shell export, and Pi as a cross-provider proxy frontend.
- Added GPT-5.6 Sol/Terra/Luna choices while retaining GPT-5.5 compatibility, plus live per-session
  model discovery from Grok and Z.AI.
- Added Grok OIDC expiry detection and refresh-token rotation, including native auth synchronization
  for system profiles.

### Changed

- Claude Opus/Sonnet/Haiku/Fable aliases now resolve to safe backend effort tiers, including
  low-effort Sol for Haiku instead of preview-gated models.
- Grok model choices now forward their advertised `reasoning_effort`; Codex catalogs expose the
  complete low/medium/high/xhigh/max/ultra effort ladder.
- The BarShelf widget now owns its renderer as a declarative workflow: 5h/7d progress bars show
  quota used, while quota left and time until reset are presented as separate text.

### Fixed

- Handled Anthropic `/v1/messages/count_tokens` locally instead of misrouting it to inference.
- Normalized whole-number float spellings in streamed tool arguments and materialized empty Claude
  `end_turn` responses with `stop_sequence: null`, preventing Codex multi-agent and Claude Task
  subagent deserialization failures.
- Labeled and ordered Codex usage windows from their reported duration instead of assuming
  `primary` always means 5h and `secondary` always means 7d. A weekly-only primary window now
  appears correctly as `7d`, while duration-less legacy responses retain the old fallback.

## [0.1.7] - 2026-07-12

### Added

- Added a shared 10-minute last-known-good usage cache, additive `cached`/`fetchedAtMs` JSON
  provenance, and `aas usage --fresh` for explicit live requests.
- Added per-account cross-process locks that coalesce simultaneous credential refreshes and usage
  fetches from terminals, BarShelf, and editor integrations.

### Changed

- Rate-limit backoff is now checked before OAuth refresh, guaranteeing that a backed-off usage
  request performs no provider calls. Transient failures retain cached meters; authentication
  failures remain explicit and never fall back to stale usage.
- The BarShelf usage widget now declares the `popupOnly` policy and disables interval,
  background, file-watch, deadline/wake, and event-triggered execution.

### Fixed

- Removed synthetic exponential growth from persisted usage backoff. `aas` now honors the
  provider's `Retry-After` (with a 60-second fallback only when absent), preventing one machine
  from showing an hour-long local rate limit after the provider has already recovered.
- Automatic refresh failures are surfaced in usage output instead of being silently discarded.

## [0.1.6] - 2026-07-12

### Fixed

- Prevented macOS `security -i` from silently truncating large Claude OAuth credentials after
  hex encoding. Credentials beyond the safe parser limit now use Claude's owner-only
  `.credentials.json` fallback instead of writing a corrupt Keychain item.
- Preserved credentials created by native Claude login without rewriting an identical scoped
  Keychain item or profile file, avoiding false login failures and Keychain ACL changes.
- Applied the same safe large-credential fallback when switching or refreshing the active Claude
  profile on macOS.

## [0.1.5] - 2026-07-11

### Added

- Deterministic account ordering for `list`, `usage`, JSON integrations, and debug output.
- `--sort name|added|stored`, with case-insensitive account-name order as the default.
- Passphrase-encrypted portable credential bundles via `export --all --vault` and automatic
  encrypted import detection.
- Security reporting, support, contribution, and conduct documentation.

### Changed

- README and design documentation now match the complete CLI surface and clarify the distinction
  between the latest release installer and source builds.
- macOS app and BarShelf widget versions advance with the workspace release version.

### Security

- Documented the narrow `RUSTSEC-2026-0173` policy exception. It is an unmaintained build-time
  proc-macro pulled by the latest `age` release, with no patched version; all other advisories
  remain denied.

## [0.1.4] - 2026-07-10

### Added

- CI and staged five-target release workflows with checksums and attestations.
- BarShelf usage widget and native macOS usage app verification.
- MIT license and dependency policy checks.

### Changed

- Hardened account storage, provider adapters, proxy authentication, retries, installers, and
  portable app packaging.

[Unreleased]: https://github.com/Open330/aas/compare/v0.3.3...HEAD
[0.3.3]: https://github.com/Open330/aas/compare/v0.3.1...v0.3.3
[0.3.1]: https://github.com/Open330/aas/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/Open330/aas/compare/v0.2.18...v0.3.0
[0.2.18]: https://github.com/Open330/aas/compare/v0.2.17...v0.2.18
[0.2.17]: https://github.com/Open330/aas/compare/v0.2.16...v0.2.17
[0.2.16]: https://github.com/Open330/aas/compare/v0.2.15...v0.2.16
[0.2.15]: https://github.com/Open330/aas/compare/v0.2.14...v0.2.15
[0.2.14]: https://github.com/Open330/aas/compare/v0.2.13...v0.2.14
[0.2.13]: https://github.com/Open330/aas/compare/v0.2.12...v0.2.13
[0.2.12]: https://github.com/Open330/aas/compare/v0.2.11...v0.2.12
[0.2.11]: https://github.com/Open330/aas/compare/v0.2.10...v0.2.11
[0.2.10]: https://github.com/Open330/aas/compare/v0.2.9...v0.2.10
[0.2.9]: https://github.com/Open330/aas/compare/v0.2.8...v0.2.9
[0.2.8]: https://github.com/Open330/aas/compare/v0.2.7...v0.2.8
[0.2.7]: https://github.com/Open330/aas/compare/v0.2.6...v0.2.7
[0.2.6]: https://github.com/Open330/aas/compare/v0.2.5...v0.2.6
[0.2.5]: https://github.com/Open330/aas/compare/v0.2.4...v0.2.5
[0.2.4]: https://github.com/Open330/aas/compare/v0.2.3...v0.2.4
[0.2.3]: https://github.com/Open330/aas/compare/v0.2.2...v0.2.3
[0.2.2]: https://github.com/Open330/aas/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/Open330/aas/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/Open330/aas/compare/v0.1.16...v0.2.0
[0.1.16]: https://github.com/Open330/aas/compare/v0.1.15...v0.1.16
[0.1.15]: https://github.com/Open330/aas/compare/v0.1.14...v0.1.15
[0.1.14]: https://github.com/Open330/aas/compare/v0.1.13...v0.1.14
[0.1.13]: https://github.com/Open330/aas/compare/v0.1.12...v0.1.13
[0.1.12]: https://github.com/Open330/aas/compare/v0.1.11...v0.1.12
[0.1.11]: https://github.com/Open330/aas/compare/v0.1.10...v0.1.11
[0.1.10]: https://github.com/Open330/aas/compare/v0.1.9...v0.1.10
[0.1.9]: https://github.com/Open330/aas/compare/v0.1.8...v0.1.9
[0.1.8]: https://github.com/Open330/aas/compare/v0.1.7...v0.1.8
[0.1.7]: https://github.com/Open330/aas/compare/v0.1.6...v0.1.7
[0.1.6]: https://github.com/Open330/aas/compare/v0.1.5...v0.1.6
[0.1.5]: https://github.com/Open330/aas/compare/v0.1.4...v0.1.5
[0.1.4]: https://github.com/Open330/aas/releases/tag/v0.1.4
