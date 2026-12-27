//! Codex adapter. Mirrors asx `providers/codex.ts`.
//!
//! Native credential is `<CODEX_HOME>/auth.json` = `{email?, tokens:{access_token,
//! refresh_token,id_token,account_id}, account_id?}`. Refresh is delegated to the `codex`
//! binary via the `codex doctor --summary` trick (the profile home *is* that account's
//! `CODEX_HOME`, so the tokens refresh in place).

use crate::common::{
    http_client, now_ms, set_active, store_account_secret, usage_base, value_display,
};
use crate::RefreshOutcome;
use aas_core::jwt::decode_jwt_claims;
use aas_core::naming::profile_home;
use aas_core::platform::codex_auth_path;
use aas_core::secure_store::{get_secret, write_restricted_file};
use aas_core::usage::{Meter, Usage};
use serde_json::Value;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const PROVIDER: &str = "codex";

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested).
// ---------------------------------------------------------------------------

/// asx `extractCodexEmail`: `email` else `jwt(id_token).email|email_address`.
pub(crate) fn extract_codex_email(auth_json: &str) -> Option<String> {
    let data: Value = serde_json::from_str(auth_json).ok()?;
    if let Some(e) = data
        .get("email")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return Some(e.to_string());
    }
    let id_token = data
        .get("tokens")
        .and_then(|t| t.get("id_token"))
        .and_then(|v| v.as_str())?;
    let claims = decode_jwt_claims(id_token)?;
    claims
        .get("email")
        .and_then(|v| v.as_str())
        .or_else(|| claims.get("email_address").and_then(|v| v.as_str()))
        .map(String::from)
}

/// asx `extractPlanFromIdToken`: `(plan_type, active_until)` from the OpenAI auth claim.
pub(crate) fn extract_plan_from_id_token(
    id_token: &str,
) -> Option<(Option<String>, Option<String>)> {
    let claims = decode_jwt_claims(id_token)?;
    let auth = claims.get("https://api.openai.com/auth");
    let plan = auth
        .and_then(|a| a.get("chatgpt_plan_type"))
        .and_then(|v| v.as_str())
        .map(String::from);
    let until = auth
        .and_then(|a| a.get("chatgpt_subscription_active_until"))
        .map(value_display)
        .filter(|s| !s.is_empty());
    Some((plan, until))
}

/// asx `codexReset`: `reset_at*1000` or `now + reset_after_seconds*1000` (epoch ms).
pub(crate) fn codex_reset_ms(w: &Value, now: i64) -> Option<i64> {
    if let Some(ra) = numeric_field(w, &["reset_at", "resets_at", "resetAt", "resetsAt"]) {
        if ra != 0.0 {
            return Some((ra * 1000.0) as i64);
        }
    }
    if let Some(ras) = numeric_field(w, &["reset_after_seconds", "resetAfterSeconds"]) {
        if ras != 0.0 {
            return Some(now + (ras * 1000.0) as i64);
        }
    }
    None
}

/// The access/id-token `exp` (epoch ms) if decodable. asx `isExpired` uses this.
pub(crate) fn codex_access_exp_ms(raw: &str) -> Option<i64> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let t = v.get("tokens")?;
    let tok = t
        .get("access_token")
        .and_then(|x| x.as_str())
        .or_else(|| t.get("id_token").and_then(|x| x.as_str()))?;
    let claims = decode_jwt_claims(tok)?;
    let exp = claims.get("exp")?.as_f64()?;
    Some((exp * 1000.0) as i64)
}

pub(crate) fn is_expired_at(raw: &str, now: i64) -> bool {
    codex_access_exp_ms(raw)
        .map(|e| e < now + 60_000)
        .unwrap_or(false)
}

pub(crate) fn codex_account_id(data: &Value) -> Option<String> {
    data.get("tokens")
        .and_then(|t| t.get("account_id"))
        .and_then(|v| v.as_str())
        .or_else(|| data.get("account_id").and_then(|v| v.as_str()))
        .map(String::from)
}

fn numeric_field(value: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_f64))
}

/// Duration carried by current Codex rate-limit windows. Older wham payloads use seconds while
/// newer Codex events expose minutes; accept both snake_case and camelCase variants.
fn codex_window_minutes(window: &Value) -> Option<i64> {
    numeric_field(window, &["window_minutes", "windowMinutes"])
        .map(|minutes| minutes.round() as i64)
        .or_else(|| {
            numeric_field(
                window,
                &[
                    "limit_window_seconds",
                    "window_seconds",
                    "limitWindowSeconds",
                    "windowSeconds",
                ],
            )
            .map(|seconds| (seconds / 60.0).round() as i64)
        })
        .filter(|minutes| *minutes > 0)
}

fn codex_window_label(minutes: i64) -> String {
    if minutes % (24 * 60) == 0 {
        format!("{}d", minutes / (24 * 60))
    } else if minutes % 60 == 0 {
        format!("{}h", minutes / 60)
    } else {
        format!("{minutes}m")
    }
}

/// asx usage parse: `(headline, plan, meters)` from the wham/usage payload.
pub(crate) fn parse_codex_usage(
    payload: &Value,
    id_token: Option<&str>,
    now: i64,
) -> (String, Option<String>, Vec<Meter>) {
    let rl = payload
        .get("rate_limit")
        .or_else(|| payload.get("rate_limits"));
    let primary = rl.and_then(|r| r.get("primary_window").or_else(|| r.get("primary")));
    let secondary = rl.and_then(|r| r.get("secondary_window").or_else(|| r.get("secondary")));

    let plan_type = payload
        .get("plan_type")
        .and_then(|v| v.as_str())
        .map(String::from)
        .or_else(|| {
            rl.and_then(|r| r.get("plan_type"))
                .and_then(|v| v.as_str())
                .map(String::from)
        })
        .or_else(|| {
            id_token
                .and_then(extract_plan_from_id_token)
                .and_then(|(p, _)| p)
        });

    let headline = match &plan_type {
        Some(p) => format!("plan={p}"),
        None => "subscription-based (5h reasoning windows)".to_string(),
    };

    // `primary` and `secondary` used to mean 5h and 7d respectively, but current Codex can return
    // a weekly (10080-minute) window as the sole `primary`. Prefer the authoritative duration and
    // retain the positional labels only for old payloads which omit duration metadata.
    let mut parsed = [(primary, "5h", 300_i64), (secondary, "7d", 10_080_i64)]
        .into_iter()
        .filter_map(|(window, fallback_label, fallback_minutes)| {
            let window = window?;
            let used = numeric_field(window, &["used_percent", "usedPercent"])?;
            let minutes = codex_window_minutes(window);
            let label = minutes
                .map(codex_window_label)
                .unwrap_or_else(|| fallback_label.to_string());
            Some((
                minutes.unwrap_or(fallback_minutes),
                Meter::new(label, used, codex_reset_ms(window, now)),
            ))
        })
        .collect::<Vec<_>>();
    parsed.sort_by_key(|(minutes, _)| *minutes);
    let meters = parsed.into_iter().map(|(_, meter)| meter).collect();
    (headline, plan_type, meters)
}

// ---------------------------------------------------------------------------
// Native auth.json IO + refresh trick.
// ---------------------------------------------------------------------------

fn read_codex_auth_native() -> Option<String> {
    std::fs::read_to_string(codex_auth_path()).ok()
}

fn write_codex_auth_native(raw: &str) -> std::io::Result<()> {
    let p = codex_auth_path();
    write_restricted_file(&p, raw)
}

/// Run `codex <args>` with `CODEX_HOME` set, killing it after `timeout_secs`. Returns whether
/// it exited successfully within the window.
fn run_codex_command(program: &Path, home: &Path, args: &[&str], timeout_secs: u64) -> bool {
    let mut child = match Command::new(program)
        .args(args)
        .env("CODEX_HOME", home)
        // Maintenance must reach the native CLI, not route back through `aas exec`
        // using an unrelated active account when PATH contains an AAS shim.
        .env("AAS_SHIM", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return false,
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if start.elapsed().as_secs() >= timeout_secs {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => return false,
        }
    }
}

/// Outcome of asking native Codex to refresh and inspecting the resulting credential.
/// A successful command or a rewritten file alone does not prove an expired token was renewed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NativeRefresh {
    /// codex rewrote the credential; the new one is stored.
    Rotated,
    /// codex ran and left the credential as it was.
    Unchanged,
    /// The native command succeeded, but the resulting access token is still expired.
    StillExpired,
    /// No usable credential is stored; native login is required.
    MissingCredential,
    /// The stored OAuth token has no decodable expiry, so renewal cannot be confirmed.
    Unverified,
    /// codex could not run, or its result could not be read back or persisted.
    Failed,
    /// The credential is usable, but a running daemon could not be resynchronized.
    DaemonRestartFailed,
}

impl NativeRefresh {
    fn outcome(self) -> RefreshOutcome {
        match self {
            NativeRefresh::Rotated => RefreshOutcome {
                ok: true,
                message: "refreshed via native codex".into(),
                needs_relogin: false,
            },
            NativeRefresh::Unchanged => RefreshOutcome {
                ok: true,
                message: "credential unchanged; no rotation performed (server validity not checked)".into(),
                needs_relogin: false,
            },
            NativeRefresh::StillExpired => RefreshOutcome {
                ok: false,
                message: "access token is still expired after native Codex refresh".into(),
                needs_relogin: false,
            },
            NativeRefresh::MissingCredential => RefreshOutcome {
                ok: false,
                message: "no usable Codex credential".into(),
                needs_relogin: true,
            },
            NativeRefresh::Unverified => RefreshOutcome {
                ok: false,
                message: "could not verify the stored Codex access token's expiration after refresh".into(),
                needs_relogin: false,
            },
            NativeRefresh::Failed => RefreshOutcome {
                ok: false,
                message: "native Codex refresh failed; check CLI availability and profile access".into(),
                needs_relogin: false,
            },
            NativeRefresh::DaemonRestartFailed => RefreshOutcome {
                ok: false,
                message: "credential is valid, but its Codex daemon could not be restarted; retry refresh or restart that profile's daemon before resuming".into(),
                needs_relogin: false,
            },
        }
    }
}

fn classify_native_refresh(raw: &str, changed: bool, now: i64) -> NativeRefresh {
    let Ok(data) = serde_json::from_str::<Value>(raw) else {
        return NativeRefresh::Unverified;
    };
    let api_key = data
        .get("OPENAI_API_KEY")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if !api_key {
        if !data
            .get("tokens")
            .and_then(|t| t.get("access_token"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            return NativeRefresh::MissingCredential;
        }
        match codex_access_exp_ms(raw) {
            Some(exp) if exp < now + 60_000 => return NativeRefresh::StillExpired,
            None => return NativeRefresh::Unverified,
            _ => {}
        }
    }
    if changed {
        NativeRefresh::Rotated
    } else {
        NativeRefresh::Unchanged
    }
}

/// Let Codex manage its own process identity and sockets. Never signal an unverified
/// PID or start a daemon for a profile without daemon metadata.
fn restart_profile_daemon(program: &Path, home: &Path) -> std::io::Result<bool> {
    let pid = match std::fs::read_to_string(home.join("app-server-daemon/daemon.pid")) {
        Ok(pid) => pid,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    // Current Codex stores a JSON process-identity record here; older builds
    // used a plain PID. The native restart command validates process identity.
    let pid_number = serde_json::from_str::<Value>(&pid)
        .ok()
        .and_then(|record| record.get("pid").and_then(Value::as_u64))
        .or_else(|| pid.trim().parse::<u64>().ok());
    if !pid_number.is_some_and(|pid| pid > 1 && pid <= i32::MAX as u64) {
        return Err(std::io::Error::other("invalid Codex daemon PID file"));
    }
    #[cfg(unix)]
    {
        // Signal 0 only probes existence; it never terminates the process. Leave
        // full identity/ownership validation to the native management command.
        let result = unsafe { libc::kill(pid_number.unwrap() as libc::pid_t, 0) };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(false);
            }
            return Err(error);
        }
    }
    if !run_codex_command(program, home, &["app-server", "daemon", "restart"], 15) {
        return Err(std::io::Error::other("Codex daemon restart failed"));
    }
    Ok(true)
}

fn refresh_profile(
    program: &Path,
    home: &Path,
    native_home: &Path,
    stored: &str,
    now: i64,
) -> NativeRefresh {
    let command_succeeded = run_codex_command(program, home, &["doctor", "--summary"], 20)
        || run_codex_command(program, home, &["login", "status"], 8);
    if !command_succeeded {
        return NativeRefresh::Failed;
    }

    let Some(fresh) = std::fs::read_to_string(home.join("auth.json")).ok() else {
        return NativeRefresh::Failed;
    };
    let outcome = classify_native_refresh(&fresh, fresh != stored, now);
    if !matches!(outcome, NativeRefresh::Rotated | NativeRefresh::Unchanged) {
        return outcome;
    }
    let native_auth = native_home.join("auth.json");
    let native_before = std::fs::read_to_string(&native_auth).ok();
    let mirror_native = outcome == NativeRefresh::Rotated
        && native_home != home
        && native_before.as_deref() == Some(stored);
    if mirror_native {
        // Persist the rotated credential before attempting either restart. A restart
        // failure must never roll back a refresh token that the server already consumed.
        if write_restricted_file(&native_auth, &fresh).is_err() {
            return NativeRefresh::Failed;
        }
    }
    // Explicit refresh also repairs a daemon left stale by an earlier external
    // credential rewrite, even when this invocation didn't rotate the file.
    let profile_failed = restart_profile_daemon(program, home).is_err();
    let sync_native =
        native_home != home && (mirror_native || native_before.as_deref() == Some(fresh.as_str()));
    let native_failed = sync_native && restart_profile_daemon(program, native_home).is_err();
    if profile_failed || native_failed {
        NativeRefresh::DaemonRestartFailed
    } else {
        outcome
    }
}

/// asx `attemptCodexNativeRefresh` — the doctor trick (blocking; call via spawn_blocking).
fn codex_native_refresh_blocking(account: &str) -> NativeRefresh {
    let stored = match aas_core::secure_store::get_secret_result(PROVIDER, account) {
        Ok(Some(stored)) => stored,
        Ok(None) => return NativeRefresh::MissingCredential,
        Err(_) => return NativeRefresh::Failed,
    };
    refresh_profile(
        &aas_core::platform::native_agent_program("codex"),
        &profile_home(PROVIDER, account),
        &aas_core::platform::codex_home(),
        &stored,
        now_ms(),
    )
}

async fn attempt_codex_native_refresh(account: &str) -> NativeRefresh {
    let account = account.to_string();
    tokio::task::spawn_blocking(move || codex_native_refresh_blocking(&account))
        .await
        .unwrap_or(NativeRefresh::Failed)
}

/// One usage fetch. Returns `(Usage, auth_fail)`; `auth_fail` triggers the refresh+retry path.
async fn fetch_codex_usage(token: &str, account_id: Option<&str>, data: &Value) -> (Usage, bool) {
    let client = http_client();
    let mut req = client
        .get(format!(
            "{}/backend-api/wham/usage",
            usage_base("https://chatgpt.com")
        ))
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json")
        .header("User-Agent", "codex-cli");
    if let Some(aid) = account_id {
        req = req.header("ChatGPT-Account-Id", aid);
    }
    match req.send().await {
        Ok(res) => {
            let status = res.status().as_u16();
            if !(200..300).contains(&status) {
                let auth_fail = status == 401 || status == 403;
                return (
                    Usage::error("codex", format!("live usage fetch failed: HTTP {status}")),
                    auth_fail,
                );
            }
            let payload = res.json::<Value>().await.unwrap_or(Value::Null);
            let id_token = data
                .get("tokens")
                .and_then(|t| t.get("id_token"))
                .and_then(|v| v.as_str());
            let (headline, plan, meters) = parse_codex_usage(&payload, id_token, now_ms());
            (
                Usage {
                    headline,
                    plan,
                    meters,
                    ..Default::default()
                },
                false,
            )
        }
        Err(_) => (
            Usage::error("codex", "live usage fetch failed: network error"),
            false,
        ),
    }
}

// ---------------------------------------------------------------------------
// Adapter methods.
// ---------------------------------------------------------------------------

pub(crate) async fn usage(account: &str) -> Usage {
    let Some(raw) = get_secret(PROVIDER, account) else {
        return Usage::error("codex", "No stored credential for this account.");
    };
    let data: Value = match serde_json::from_str(&raw) {
        Ok(d) => d,
        Err(_) => return Usage::error("codex", "stored credential is not valid JSON"),
    };

    let token = data
        .get("tokens")
        .and_then(|t| t.get("access_token"))
        .and_then(|v| v.as_str())
        .map(String::from);

    let Some(token) = token else {
        // No access token → best-effort plan info from the id_token.
        let id_token = data
            .get("tokens")
            .and_then(|t| t.get("id_token"))
            .and_then(|v| v.as_str());
        if let Some(idt) = id_token {
            if let Some((plan, until)) = extract_plan_from_id_token(idt) {
                let p = plan.clone().unwrap_or_else(|| "unknown".into());
                let u = until.unwrap_or_else(|| "unknown".into());
                return Usage {
                    headline: format!("plan={p} active_until={u}"),
                    plan,
                    ..Default::default()
                };
            }
        }
        return Usage {
            headline: "subscription-based (5h reasoning windows)".into(),
            ..Default::default()
        };
    };

    // Usage is observational: explicit refresh and native interactive sessions own renewal.
    // Never run doctor here or repeat native refresh after an HTTP authentication failure.
    if is_expired_at(&raw, now_ms()) {
        let name = aas_core::naming::shell_arg(account);
        return Usage::error("codex", format!(
            "access token expired. Renew it with `aas refresh {name}`; if that fails, sign in again \
             (over SSH with --headless): aas login codex {name}"
        ));
    }
    let account_id = codex_account_id(&data);
    let (mut usage, _) = fetch_codex_usage(&token, account_id.as_deref(), &data).await;
    // The token has not expired, so there is nothing to renew. A 403 can have other causes.
    if let Some(error) = usage.error.as_mut().filter(|e| e.ends_with("HTTP 401")) {
        error.push_str(&format!(
            ". Sign in again (over SSH with --headless): aas login codex {}",
            aas_core::naming::shell_arg(account)
        ));
    }
    usage
}

pub(crate) async fn current_credential() -> Option<String> {
    read_codex_auth_native()
}

pub(crate) async fn current_email() -> Option<String> {
    read_codex_auth_native().and_then(|c| extract_codex_email(&c))
}

pub(crate) async fn load_current(account: &str, label: Option<&str>) -> anyhow::Result<()> {
    let cur = read_codex_auth_native()
        .ok_or_else(|| anyhow::anyhow!("No ~/.codex/auth.json found. Login with `codex` first."))?;
    let email = extract_codex_email(&cur);
    store_account_secret(PROVIDER, account, label, email, &cur)?;
    Ok(())
}

pub(crate) async fn switch_to(account: &str) -> anyhow::Result<()> {
    let s = get_secret(PROVIDER, account).ok_or_else(|| anyhow::anyhow!("Account not found"))?;
    let previous = read_codex_auth_native();
    write_codex_auth_native(&s)?;
    if let Err(error) = set_active(PROVIDER, account) {
        let rollback = match previous {
            Some(previous) => write_codex_auth_native(&previous),
            None => match std::fs::remove_file(codex_auth_path()) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            },
        };
        anyhow::bail!(
            "could not update active Codex marker: {error}; native rollback={rollback:?}"
        );
    }
    Ok(())
}

pub(crate) async fn clear_current() -> anyhow::Result<()> {
    match std::fs::remove_file(codex_auth_path()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(crate) async fn is_expired(account: &str) -> bool {
    let Some(raw) = get_secret(PROVIDER, account) else {
        return false;
    };
    is_expired_at(&raw, now_ms())
}

pub(crate) async fn refresh(account: &str) -> RefreshOutcome {
    let result = attempt_codex_native_refresh(account).await;
    let offline = result == NativeRefresh::StillExpired;
    let mut outcome = result.outcome();
    if offline {
        // Codex does not say why, so aas must not start a sign-in by itself.
        outcome.message.push_str(&format!(
            ". If this computer is online, sign in again (over SSH with --headless): aas login \
             codex {}",
            aas_core::naming::shell_arg(account)
        ));
    }
    outcome
}

pub(crate) fn login_command() -> Option<Vec<String>> {
    Some(vec!["codex".into(), "login".into()])
}

#[cfg(test)]
mod tests {
    use super::NativeRefresh;

    #[test]
    fn a_credential_codex_left_alone_is_not_a_refresh_failure() {
        // codex refreshes lazily; "it did not rewrite auth.json" means the credential is still
        // good, not that the rotation broke.
        let unchanged = NativeRefresh::Unchanged.outcome();
        assert!(unchanged.ok);
        assert!(!unchanged.needs_relogin);

        let rotated = NativeRefresh::Rotated.outcome();
        assert!(rotated.ok);
        assert!(!rotated.needs_relogin);

        let failed = NativeRefresh::Failed.outcome();
        assert!(!failed.ok);
        assert!(
            !failed.needs_relogin,
            "a CLI failure does not prove login is invalid"
        );
        assert!(NativeRefresh::MissingCredential.outcome().needs_relogin);
    }

    use super::*;

    #[test]
    fn refresh_checks_expiration_even_when_the_native_command_succeeds_or_rewrites_auth() {
        let now = 1_000_000;
        let auth = |expiry| {
            use base64::Engine;
            let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(serde_json::json!({"exp": expiry}).to_string());
            serde_json::json!({"tokens":{"access_token":format!("e30.{payload}.sig"),"refresh_token":"synthetic"}}).to_string()
        };
        for changed in [false, true] {
            assert_eq!(
                classify_native_refresh(&auth(1), changed, now),
                NativeRefresh::StillExpired
            );
            assert!(!classify_native_refresh(&auth(1), changed, now).outcome().ok);
            assert_eq!(
                classify_native_refresh(r#"{"tokens":{"access_token":"opaque"}}"#, changed, now),
                NativeRefresh::Unverified
            );
        }
        assert_eq!(
            classify_native_refresh(&auth(10_000), false, now),
            NativeRefresh::Unchanged
        );
        assert_eq!(
            classify_native_refresh(&auth(10_000), true, now),
            NativeRefresh::Rotated
        );
        assert_eq!(
            classify_native_refresh(r#"{"OPENAI_API_KEY":"synthetic"}"#, false, now),
            NativeRefresh::Unchanged
        );
        assert_eq!(
            classify_native_refresh("{}", false, now),
            NativeRefresh::MissingCredential
        );
    }

    use base64::Engine;
    use serde_json::json;

    #[cfg(unix)]
    mod daemon_refresh {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::path::PathBuf;

        struct Fixture {
            dir: PathBuf,
            program: PathBuf,
            home: PathBuf,
            native: PathBuf,
        }

        impl Fixture {
            fn new() -> Self {
                let dir =
                    std::env::temp_dir().join(format!("aas-refresh-{}", uuid::Uuid::new_v4()));
                let home = dir.join("profile with spaces");
                let native = dir.join("native");
                for home in [&home, &native] {
                    std::fs::create_dir_all(home.join("app-server-daemon")).unwrap();
                    std::fs::write(
                        home.join("app-server-daemon/daemon.pid"),
                        json!({"pid":std::process::id(),"processIdentity":{"synthetic":true}})
                            .to_string(),
                    )
                    .unwrap();
                }
                let program = dir.join("codex");
                std::fs::write(
                    &program,
                    r#"#!/bin/sh
[ "$AAS_SHIM" = 1 ] || exit 90
case "$*" in
  'doctor --summary')
    if [ -f "$CODEX_HOME/next-auth" ]; then
      cp "$CODEX_HOME/next-auth" "$CODEX_HOME/auth.json"
    fi
    ;;
  'app-server daemon restart')
    printf 'restart\n' >> "$CODEX_HOME/restarts"
    [ ! -f "$CODEX_HOME/fail-restart" ] || exit 1
    cp "$CODEX_HOME/auth.json" "$CODEX_HOME/daemon-seen-auth"
    ;;
  *) exit 91 ;;
esac
"#,
                )
                .unwrap();
                std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
                // Linux refuses to run a file somebody holds open for writing, and a process another
                // test started meanwhile holds this one until it runs its own program.
                while std::process::Command::new(&program)
                    .status()
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::ExecutableFileBusy)
                {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Self {
                    dir,
                    program,
                    home,
                    native,
                }
            }

            fn refresh(&self, stored: &str) -> NativeRefresh {
                refresh_profile(&self.program, &self.home, &self.native, stored, 1_000_000)
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        fn auth(key: &str) -> String {
            json!({"OPENAI_API_KEY":key}).to_string()
        }

        #[test]
        fn rotation_restarts_only_the_affected_profile_with_its_new_credential() {
            let f = Fixture::new();
            let old = auth("old");
            let fresh = auth("fresh");
            let other = auth("other-account");
            std::fs::write(f.home.join("auth.json"), &old).unwrap();
            std::fs::write(f.home.join("next-auth"), &fresh).unwrap();
            std::fs::write(f.native.join("auth.json"), &other).unwrap();
            assert_eq!(f.refresh(&old), NativeRefresh::Rotated);
            assert_eq!(
                std::fs::read_to_string(f.home.join("daemon-seen-auth")).unwrap(),
                fresh
            );
            assert_eq!(
                std::fs::read_to_string(f.native.join("auth.json")).unwrap(),
                other
            );
            assert!(!f.native.join("restarts").exists());
        }

        #[test]
        fn unchanged_refresh_repairs_an_existing_daemon_but_does_not_create_one() {
            let f = Fixture::new();
            let stored = auth("already-refreshed-externally");
            std::fs::write(f.home.join("auth.json"), &stored).unwrap();
            assert_eq!(f.refresh(&stored), NativeRefresh::Unchanged);
            assert_eq!(
                std::fs::read_to_string(f.home.join("daemon-seen-auth")).unwrap(),
                stored
            );
            std::fs::remove_file(f.home.join("app-server-daemon/daemon.pid")).unwrap();
            std::fs::remove_file(f.home.join("restarts")).unwrap();
            assert_eq!(f.refresh(&stored), NativeRefresh::Unchanged);
            assert!(!f.home.join("restarts").exists());
            // Codex leaves PID records behind after --no-daemon/socket failures.
            std::fs::write(f.home.join("app-server-daemon/daemon.pid"), "2147483647").unwrap();
            assert_eq!(f.refresh(&stored), NativeRefresh::Unchanged);
            assert!(!f.home.join("restarts").exists());
        }

        #[test]
        fn mirror_is_saved_before_restarts_and_restart_failure_does_not_undo_rotation() {
            let f = Fixture::new();
            let old = auth("old");
            let fresh = auth("rotated");
            for home in [&f.home, &f.native] {
                std::fs::write(home.join("auth.json"), &old).unwrap();
            }
            std::fs::write(f.home.join("next-auth"), &fresh).unwrap();
            std::fs::write(f.home.join("fail-restart"), "").unwrap();
            let result = f.refresh(&old);
            assert_eq!(result, NativeRefresh::DaemonRestartFailed);
            let result = result.outcome();
            assert!(!result.ok);
            assert!(!result.needs_relogin);
            for home in [&f.home, &f.native] {
                assert_eq!(
                    std::fs::read_to_string(home.join("auth.json")).unwrap(),
                    fresh
                );
                assert_eq!(
                    std::fs::read_to_string(home.join("restarts")).unwrap(),
                    "restart\n"
                );
            }
            assert_eq!(
                std::fs::read_to_string(f.native.join("daemon-seen-auth")).unwrap(),
                fresh
            );
            // Retrying must repair both homes even though the token is now unchanged.
            std::fs::remove_file(f.home.join("fail-restart")).unwrap();
            assert_eq!(f.refresh(&fresh), NativeRefresh::Unchanged);
            for home in [&f.home, &f.native] {
                assert_eq!(
                    std::fs::read_to_string(home.join("restarts")).unwrap(),
                    "restart\nrestart\n"
                );
            }
        }

        #[test]
        fn invalid_pid_and_expired_credential_never_trigger_a_restart() {
            let f = Fixture::new();
            let valid = auth("valid");
            std::fs::write(f.home.join("auth.json"), &valid).unwrap();
            std::fs::write(f.home.join("app-server-daemon/daemon.pid"), "-1").unwrap();
            assert_eq!(f.refresh(&valid), NativeRefresh::DaemonRestartFailed);
            assert!(!f.home.join("restarts").exists());
            let token = format!(
                "e30.{}.sig",
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"exp":1}"#)
            );
            let expired = json!({"tokens":{"access_token":token}}).to_string();
            std::fs::write(f.home.join("auth.json"), &expired).unwrap();
            assert_eq!(f.refresh(&expired), NativeRefresh::StillExpired);
            assert!(!f.home.join("restarts").exists());
        }
    }

    fn make_jwt(payload: &Value) -> String {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{\"alg\":\"none\"}");
        let body = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(payload).unwrap());
        format!("{header}.{body}.sig")
    }

    #[test]
    fn email_from_field_and_id_token() {
        let direct = r#"{"email":"a@b.com","tokens":{}}"#;
        assert_eq!(extract_codex_email(direct).as_deref(), Some("a@b.com"));

        let id = make_jwt(&json!({"email_address": "jwt@x.com"}));
        let auth = json!({"tokens": {"id_token": id}}).to_string();
        assert_eq!(extract_codex_email(&auth).as_deref(), Some("jwt@x.com"));

        assert_eq!(extract_codex_email("{}"), None);
    }

    #[test]
    fn plan_from_id_token() {
        let id = make_jwt(&json!({
            "https://api.openai.com/auth": {
                "chatgpt_plan_type": "plus",
                "chatgpt_subscription_active_until": 1750000000i64
            }
        }));
        let (plan, until) = extract_plan_from_id_token(&id).unwrap();
        assert_eq!(plan.as_deref(), Some("plus"));
        assert_eq!(until.as_deref(), Some("1750000000"));
    }

    #[test]
    fn reset_absolute_and_relative() {
        let now = 1_000_000_000_000i64;
        assert_eq!(
            codex_reset_ms(&json!({"reset_at": 1700}), now),
            Some(1_700_000)
        );
        assert_eq!(
            codex_reset_ms(&json!({"reset_after_seconds": 3600}), now),
            Some(now + 3_600_000)
        );
        assert_eq!(codex_reset_ms(&json!({}), now), None);
    }

    #[test]
    fn expiry_from_access_token() {
        let now = 1_000_000_000_000i64; // ms
        let exp_soon = (now / 1000) + 30; // seconds, 30s out
        let tok = make_jwt(&json!({"exp": exp_soon}));
        let raw = json!({"tokens": {"access_token": tok}}).to_string();
        assert!(is_expired_at(&raw, now));

        let exp_far = (now / 1000) + 3600;
        let tok2 = make_jwt(&json!({"exp": exp_far}));
        let raw2 = json!({"tokens": {"access_token": tok2}}).to_string();
        assert!(!is_expired_at(&raw2, now));
    }

    #[test]
    fn usage_parse_snake_and_camel_windows() {
        let now = 1_000_000_000_000i64;
        let payload = json!({
            "plan_type": "pro",
            "rate_limit": {
                "primary_window": {"used_percent": 30.0, "reset_at": 1700},
                "secondary_window": {"used_percent": 5.0, "reset_after_seconds": 3600}
            }
        });
        let (headline, plan, meters) = parse_codex_usage(&payload, None, now);
        assert_eq!(headline, "plan=pro");
        assert_eq!(plan.as_deref(), Some("pro"));
        assert_eq!(meters.len(), 2);
        assert_eq!(meters[0].label, "5h");
        assert!((meters[0].used_pct - 30.0).abs() < 1e-9);
        assert_eq!(meters[0].reset_ms, Some(1_700_000));
        assert_eq!(meters[1].reset_ms, Some(now + 3_600_000));

        // alternate keys `rate_limits` / `primary` / `secondary`, no plan
        let alt = json!({
            "rate_limits": {"primary": {"used_percent": 12.0}, "secondary": {"used_percent": 3.0}}
        });
        let (h2, p2, m2) = parse_codex_usage(&alt, None, now);
        assert_eq!(h2, "subscription-based (5h reasoning windows)");
        assert!(p2.is_none());
        assert_eq!(m2.len(), 2);
        assert_eq!(m2[0].label, "5h");
        assert_eq!(m2[1].label, "7d");
    }

    #[test]
    fn usage_labels_a_lone_primary_window_from_its_duration() {
        let payload = json!({
            "rate_limits": {
                "plan_type": "pro",
                "primary": {
                    "used_percent": 14.0,
                    "window_minutes": 10080,
                    "resets_at": 1_784_509_561
                },
                "secondary": null
            }
        });
        let (_, plan, meters) = parse_codex_usage(&payload, None, 0);
        assert_eq!(plan.as_deref(), Some("pro"));
        assert_eq!(meters.len(), 1);
        assert_eq!(meters[0].label, "7d");
        assert_eq!(meters[0].used_pct, 14.0);
        assert_eq!(meters[0].reset_ms, Some(1_784_509_561_000));
    }

    #[test]
    fn usage_sorts_windows_by_duration_instead_of_position() {
        let payload = json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 40.0,
                    "limit_window_seconds": 604800
                },
                "secondary_window": {
                    "usedPercent": 10.0,
                    "limitWindowSeconds": 18000
                }
            }
        });
        let (_, _, meters) = parse_codex_usage(&payload, None, 0);
        assert_eq!(meters.len(), 2);
        assert_eq!(meters[0].label, "5h");
        assert_eq!(meters[0].used_pct, 10.0);
        assert_eq!(meters[1].label, "7d");
        assert_eq!(meters[1].used_pct, 40.0);
    }

    #[test]
    fn plan_falls_back_to_id_token() {
        let now = 0;
        let id = make_jwt(&json!({
            "https://api.openai.com/auth": {"chatgpt_plan_type": "team"}
        }));
        let payload = json!({"rate_limit": {}});
        let (headline, plan, _) = parse_codex_usage(&payload, Some(&id), now);
        assert_eq!(headline, "plan=team");
        assert_eq!(plan.as_deref(), Some("team"));
    }
}
