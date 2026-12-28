//! Claude Code adapter. Mirrors asx `providers/claude-code.ts`.
//!
//! Credential shapes: OAuth `{claudeAiOauth:{accessToken,refreshToken,subscriptionType,
//! rateLimitTier,expiresAt(ms)}}` or long-lived `{type:"claude-code-oauth-token",token}`.
//! Live credential lives in the macOS Keychain (or `~/.claude/.credentials.json` off mac).

use crate::common::{http_client, now_ms, set_active, store_login, usage_base};
use crate::native_owner::{Owner, Relation};
use crate::RefreshOutcome;
use aas_core::keychain::{
    claude_keychain_service, credential_fits_security_cli, delete_credential, read_credential,
    read_credential_result, write_credential,
};
use aas_core::platform::{claude_credentials_path, claude_scoped_config_dir};
use aas_core::secure_store::{get_secret, set_renewed_secret, write_restricted_file};
use aas_core::store::AccountStore;
use aas_core::usage::{Meter, Usage};
use jiff::Timestamp;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Mutex;

const PROVIDER: &str = "claude";
/// Claude Code's public OAuth client id (used for the refresh_token grant).
const CLAUDE_OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const LONG_LIVED_TOKEN_TYPE: &str = "claude-code-oauth-token";

// ---------------------------------------------------------------------------
// Pure credential/token helpers (unit-tested).
// ---------------------------------------------------------------------------

/// asx `normalizeClaudeCodeOAuthToken`: strip an `export CLAUDE_CODE_OAUTH_TOKEN=` wrapper
/// and matching surrounding quotes.
pub(crate) fn normalize_claude_code_oauth_token(input: &str) -> String {
    let mut token = input.trim().to_string();
    // /^(?:export\s+)?CLAUDE_CODE_OAUTH_TOKEN=(.+)$/s
    {
        let s = token.as_str();
        let after_export = s
            .strip_prefix("export")
            .map(|r| r.trim_start())
            .filter(|r| r.len() < s.len()) // only when `export` was actually present
            .unwrap_or(s);
        if let Some(rest) = after_export.strip_prefix("CLAUDE_CODE_OAUTH_TOKEN=") {
            let rest = rest.trim();
            if !rest.is_empty() {
                token = rest.to_string();
            }
        }
    }
    let bytes = token.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            token = token[1..token.len() - 1].to_string();
        }
    }
    token.trim().to_string()
}

/// asx `isClaudeCodeLongLivedToken`.
pub(crate) fn is_long_lived(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| {
            v.get("type")
                .and_then(|t| t.as_str())
                .map(|s| s == LONG_LIVED_TOKEN_TYPE)
        })
        .unwrap_or(false)
}

/// asx `getClaudeCodeOAuthToken`.
pub(crate) fn get_claude_code_oauth_token(raw: &str) -> Option<String> {
    match serde_json::from_str::<Value>(raw) {
        Ok(parsed) => {
            if parsed.get("type").and_then(|v| v.as_str()) == Some(LONG_LIVED_TOKEN_TYPE) {
                if let Some(t) = parsed.get("token").and_then(|v| v.as_str()) {
                    return Some(normalize_claude_code_oauth_token(t));
                }
            }
            parsed
                .get("claudeAiOauth")
                .and_then(|o| o.get("accessToken"))
                .and_then(|v| v.as_str())
                .or_else(|| parsed.get("accessToken").and_then(|v| v.as_str()))
                .map(String::from)
        }
        Err(_) => {
            if raw.is_empty() {
                None
            } else {
                Some(raw.to_string())
            }
        }
    }
}

fn make_long_lived_token_credential(token: &str) -> String {
    json!({"type": LONG_LIVED_TOKEN_TYPE, "token": normalize_claude_code_oauth_token(token)})
        .to_string()
}

/// The stored `claudeAiOauth.expiresAt` (ms) if present as a number; `None` for long-lived
/// tokens or malformed credentials.
pub(crate) fn claude_expires_at(raw: &str) -> Option<i64> {
    if is_long_lived(raw) {
        return None;
    }
    let v: Value = serde_json::from_str(raw).ok()?;
    let e = v.get("claudeAiOauth")?.get("expiresAt")?;
    e.as_i64().or_else(|| e.as_f64().map(|f| f as i64))
}

/// asx `isExpired`: `expiresAt < now + 60_000`.
pub(crate) fn is_expired_at(raw: &str, now: i64) -> bool {
    claude_expires_at(raw)
        .map(|e| e < now + 60_000)
        .unwrap_or(false)
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Null) | None => false,
        Some(_) => true,
    }
}

/// Current product name, including the documented migration of Max 20x to Ultra.
/// This identifies a plan only; it says nothing about account verification or
/// whether the server still applies a temporary five-hour limit.
fn claude_plan_name(subscription: &str, tier: &str) -> String {
    let subscription = subscription.trim().to_ascii_lowercase();
    let tier = tier.trim().to_ascii_lowercase();
    if subscription == "ultra" || (subscription == "max" && tier == "default_claude_max_20x") {
        "ultra".into()
    } else {
        subscription
    }
}

/// asx claude `baseInfo` line (without the `(name)` suffix, which the CLI already knows).
pub(crate) fn claude_base_info(
    is_long_lived: bool,
    sub_type: &str,
    tier: &str,
    profile: Option<&Value>,
) -> String {
    if is_long_lived {
        return "long-lived token".to_string();
    }
    if let Some(prof) = profile {
        let org = prof.get("organization");
        let acc = prof.get("account");
        let org_type = org
            .and_then(|o| o.get("organization_type"))
            .and_then(|v| v.as_str())
            .or_else(|| {
                org.and_then(|o| o.get("billing_type"))
                    .and_then(|v| v.as_str())
            })
            .unwrap_or("");
        let has_max = if is_truthy(acc.and_then(|a| a.get("has_claude_max")))
            || is_truthy(org.and_then(|o| o.get("has_claude_max")))
        {
            "yes"
        } else {
            "no"
        };
        format!("subscription={sub_type} tier={tier} org={org_type} has_max={has_max}")
    } else {
        format!("subscription={sub_type} tier={tier}")
    }
}

/// Parse a Claude `resets_at`, which may be epoch millis (number/string) or an ISO-8601 string.
pub(crate) fn parse_flexible_reset_ms(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    if let Some(f) = v.as_f64() {
        return Some(f as i64);
    }
    if let Some(s) = v.as_str() {
        if let Ok(dt) = s.parse::<Timestamp>() {
            return Some(dt.as_millisecond());
        }
        if let Ok(n) = s.parse::<f64>() {
            return Some(n as i64);
        }
    }
    None
}

/// asx claude usage windows → meters. `five_hour|fiveHour` → "5h", `seven_day|sevenDay` → "7d".
/// Model used for the quota probe. Deliberately the dateless alias: a pinned snapshot id is
/// retired eventually, and a 404 there would silently cost every long-lived account its usage.
const USAGE_PROBE_MODEL: &str = "claude-haiku-4-5";

/// Read quota from the rate-limit headers Anthropic attaches to an inference response.
///
/// A long-lived `setup-token` credential carries inference scope only — `/api/oauth/usage` and
/// `/api/oauth/profile` both answer 403 `oauth_scope_insufficient` for one — so the usage endpoint
/// simply cannot serve these accounts. The same numbers ride on every `/v1/messages` response,
/// which the token *is* allowed to make, so ask for the smallest possible completion and read the
/// headers off it. The probe costs ~8 input and 1 output token and does not itself move the
/// utilization it reports.
///
/// Returns the HTTP status alongside the meters so the caller can apply the same 401/429 handling
/// it uses for the usage endpoint.
async fn usage_meters_via_probe(token: &str) -> (u16, Vec<Meter>, Option<String>) {
    let client = http_client();
    let body = serde_json::json!({
        "model": USAGE_PROBE_MODEL,
        "max_tokens": 1,
        "messages": [{ "role": "user", "content": "." }],
    });
    let response = client
        .post(format!(
            "{}/v1/messages",
            usage_base("https://api.anthropic.com")
        ))
        .header("Authorization", format!("Bearer {token}"))
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "oauth-2025-04-20")
        .json(&body)
        .send()
        .await;
    let Ok(response) = response else {
        return (0, Vec::new(), None);
    };
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let header = move |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    let retry = header("retry-after");
    (status, meters_from_ratelimit_headers(header), retry)
}

/// Turn `anthropic-ratelimit-unified-*` headers into the same meters the usage endpoint yields.
pub(crate) fn meters_from_ratelimit_headers(header: impl Fn(&str) -> Option<String>) -> Vec<Meter> {
    let mut meters = Vec::new();
    for window in ["5h", "7d"] {
        // Headers report a 0..1 fraction; `Meter::used_pct` (like the usage endpoint) is 0..100.
        let Some(fraction) = header(&format!("anthropic-ratelimit-unified-{window}-utilization"))
            .and_then(|raw| raw.trim().parse::<f64>().ok())
            .filter(|fraction| fraction.is_finite())
        else {
            continue;
        };
        let reset_ms = header(&format!("anthropic-ratelimit-unified-{window}-reset"))
            .and_then(|raw| raw.trim().parse::<i64>().ok())
            .map(|seconds| seconds * 1000);
        meters.push(Meter::new(
            window,
            (fraction * 100.0).clamp(0.0, 100.0),
            reset_ms,
        ));
    }
    meters
}

/// How the note on a reading taken off a denied probe starts, in every version of aas that saved one.
pub(crate) const DENIED_PROBE_NOTE_PREFIX: &str = "Inference probe was rate limited (HTTP 429)";
/// Attached to a reading taken off a denied probe while it is current.
const DENIED_PROBE_NOTE: &str = "Inference probe was rate limited (HTTP 429); usage read from response headers. Measured again automatically at most once an hour until Retry-After ends.";

/// What a long-lived account's usage becomes when its probe is denied with these headers.
#[cfg(test)]
pub(crate) fn denied_probe_usage(header: impl Fn(&str) -> Option<String>) -> Usage {
    rate_limited_usage(
        "long-lived token".into(),
        None,
        meters_from_ratelimit_headers(header),
        true,
        60,
    )
}

/// A denied completion can still be a successful quota observation. Keep the inference
/// cooldown, but let snapshot cache the meters instead of replacing them with older data.
fn rate_limited_usage(
    headline: String,
    plan: Option<String>,
    meters: Vec<Meter>,
    long_lived: bool,
    seconds: i64,
) -> Usage {
    if long_lived && !meters.is_empty() {
        Usage {
            headline,
            plan,
            meters,
            notes: vec![DENIED_PROBE_NOTE.into()],
            error: None,
        }
    } else {
        Usage {
            headline,
            plan,
            error: Some(format!(
                "Usage request rate limited (HTTP 429); automatic retry in {seconds}s."
            )),
            ..Default::default()
        }
    }
}

pub(crate) fn build_claude_usage_meters(usage: &Value) -> Vec<Meter> {
    let mut meters = Vec::new();
    for (snake, camel, label) in [
        ("five_hour", "fiveHour", "5h"),
        ("seven_day", "sevenDay", "7d"),
    ] {
        let Some(w) = usage
            .get(snake)
            .filter(|value| value.is_object())
            .or_else(|| usage.get(camel).filter(|value| value.is_object()))
        else {
            continue;
        };
        if let Some(util) = w.get("utilization").and_then(|v| v.as_f64()) {
            let used = util.clamp(0.0, 100.0);
            let reset = w
                .get("resets_at")
                .or_else(|| w.get("resetsAt"))
                .and_then(parse_flexible_reset_ms);
            meters.push(Meter::new(label, used, reset));
        }
    }
    meters
}

// ---------------------------------------------------------------------------
// Live system credential (keychain / file).
// ---------------------------------------------------------------------------

/// Whether Claude's Keychain service is scoped to a config directory.
///
/// `claude_scoped_config_dir` resolves the same way `claude_credentials_path` does, so the two
/// never disagree about which install is being read: a `CLAUDE_CONFIG_DIR` inherited from an
/// agent aas launched names a profile home, and the native install behind it is the unscoped one.
fn scoped_config() -> bool {
    claude_scoped_config_dir().is_some()
}

/// asx `readCurrentCredentials`.
fn read_current_credentials() -> Option<String> {
    let file_path = claude_credentials_path();
    if cfg!(target_os = "macos") {
        if let Some(dir) = claude_scoped_config_dir() {
            let svc = claude_keychain_service(Some(&dir));
            if let Some(s) = read_credential(&svc) {
                return Some(s);
            }
            return std::fs::read_to_string(&file_path).ok();
        }
        let svc0 = claude_keychain_service(None);
        for svc in [
            svc0.as_str(),
            "Claude Code - credentials",
            "claude-code-credentials",
        ] {
            if let Some(s) = read_credential(svc) {
                return Some(s);
            }
        }
        return std::fs::read_to_string(&file_path).ok();
    }
    std::fs::read_to_string(&file_path).ok()
}

/// Every credential [`write_active_credentials`] would replace or delete, with the file it is in if
/// it is in one. Claude can leave one login in the Keychain and another in the file. A locked
/// Keychain is an error here: taken for an empty one, it would let a login be overwritten.
pub(crate) fn native_credentials() -> std::io::Result<Vec<(String, Option<PathBuf>)>> {
    let mut found = Vec::new();
    if cfg!(target_os = "macos") {
        let service = claude_keychain_service(claude_scoped_config_dir().as_deref());
        found.extend(read_credential_result(&service)?.map(|raw| (raw, None)));
    }
    let path = claude_credentials_path();
    match std::fs::read_to_string(&path) {
        Ok(raw) => found.push((raw, Some(path))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(found)
}

/// What Claude Code keeps beside its login for the installation and not for the account: its own
/// `/login` leaves the logins of MCP servers and the secrets of plugins in place, whoever signs in.
fn stays_when_switching(key: &str) -> bool {
    key.starts_with("mcp") || key == "pluginSecrets"
}

/// Leave only what belongs to the account in a credential document.
pub(crate) fn keep_account_part(document: &mut Value) {
    if let Some(entries) = document.as_object_mut() {
        entries.retain(|key, _| !stays_when_switching(key));
    }
}

/// Whether two credentials are the same but for what does not belong to the account.
pub(crate) fn same_login(a: &str, b: &str) -> bool {
    let account_part = |raw: &str| {
        let mut document: Value = serde_json::from_str(raw).ok()?;
        keep_account_part(&mut document);
        Some(document)
    };
    a == b || account_part(a).is_some_and(|a| account_part(b) == Some(a))
}

/// `document` with the login of `login`. What does not belong to the account stays.
pub(crate) fn with_login(document: &str, login: &str) -> String {
    let (Ok(Value::Object(kept)), Ok(Value::Object(before))) =
        (serde_json::from_str(document), serde_json::from_str(login))
    else {
        return login.to_string();
    };
    let mut merged = before.clone();
    merged.retain(|key, _| !stays_when_switching(key));
    merged.extend(
        kept.into_iter()
            .filter(|(key, _)| stays_when_switching(key)),
    );
    if merged == before {
        return login.to_string();
    }
    Value::Object(merged).to_string()
}

/// `login` with the MCP server logins and the like of the `current` credentials. Its own are used
/// for the servers that those are not signed in to.
pub(crate) fn with_current_mcp_logins(login: &str, current: &[String]) -> String {
    fn signed_in(entry: &Value) -> bool {
        ["accessToken", "refreshToken"]
            .iter()
            .any(|key| entry[key].as_str().is_some_and(|token| !token.is_empty()))
    }
    let mut merged = serde_json::Map::new();
    for raw in current.iter().map(String::as_str).chain([login]) {
        let Ok(Value::Object(document)) = serde_json::from_str(raw) else {
            continue;
        };
        for (key, value) in document {
            if !stays_when_switching(&key) {
                continue;
            }
            match (merged.get_mut(&key), value) {
                (Some(Value::Object(servers)), Value::Object(more)) => {
                    for (server, entry) in more {
                        let better = servers
                            .get(&server)
                            .is_none_or(|have| !signed_in(have) && signed_in(&entry));
                        if better {
                            servers.insert(server, entry);
                        }
                    }
                }
                (Some(_), _) => {}
                (None, value) => {
                    merged.insert(key, value);
                }
            }
        }
    }
    with_login(&Value::Object(merged).to_string(), login)
}

fn restore_credentials_file(before: Option<&str>) -> std::io::Result<()> {
    let path = claude_credentials_path();
    match before {
        Some(raw) => write_restricted_file(&path, raw),
        None => match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        },
    }
}

/// asx `writeActiveCredentials`.
fn write_active_credentials(raw: &str) -> anyhow::Result<()> {
    if cfg!(target_os = "macos") {
        let svc = claude_keychain_service(claude_scoped_config_dir().as_deref());
        let file = claude_credentials_path();
        let keychain_value = read_credential(&svc);
        if keychain_value.as_deref() == Some(raw) {
            match std::fs::remove_file(&file) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            return Ok(());
        }
        let file_matches = std::fs::read_to_string(&file)
            .map(|current| current == raw)
            .unwrap_or(false);
        if keychain_value.is_none() && file_matches {
            return Ok(());
        }
        if !credential_fits_security_cli(raw) {
            let before = std::fs::read_to_string(&file).ok();
            write_restricted_file(&file, raw)?;
            if let Err(error) = delete_credential(&svc) {
                match read_credential_result(&svc) {
                    // Interrupted, the tool can have deleted it all the same.
                    Ok(None) => return Ok(()),
                    Ok(Some(_)) => {
                        let _ = restore_credentials_file(before.as_deref());
                    }
                    // The file can be the only copy.
                    Err(_) => {}
                }
                return Err(error.into());
            }
            return Ok(());
        }
        if let Err(error) = write_credential(&svc, raw) {
            // Interrupted, the tool can have written it all the same.
            if read_credential(&svc).as_deref() != Some(raw) {
                return Err(error.into());
            }
        }
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        return Ok(());
    }
    write_restricted_file(&claude_credentials_path(), raw)?;
    Ok(())
}

/// Who Claude wrote down in the home it has just signed in to. `None` in the normal installation.
fn scoped_owner() -> Option<Owner> {
    if !scoped_config() {
        return None;
    }
    let config = claude_credentials_path().with_file_name(".claude.json");
    let config = std::fs::read_to_string(config).ok()?;
    let (email, organization) = aas_core::model::claude_config_organization(&config)?;
    Some(Owner {
        email: email?,
        organization,
    })
}

/// The organization `account` is of, as far as this computer knows.
pub(crate) fn noted_organization(account: &str) -> Option<String> {
    let store = AccountStore::open_default();
    store
        .get(PROVIDER, account)
        .ok()
        .flatten()?
        .known_organization()
}

/// How the Claude login `live` relates to the one `account` has, when the credentials alone do not
/// say. `signed_in` means that `live` was just made in the current home.
pub(crate) async fn relation(account: &str, live: &str, stored: &str, signed_in: bool) -> Relation {
    let mut owner = login_owner(live).await;
    if owner.is_none() && signed_in {
        owner = scoped_owner();
    }
    // Only Anthropic knows, and only while the login is valid. Most have expired when one signs in
    // again: then it is what was noted.
    let previous = if owner.is_some() || signed_in {
        login_owner(stored).await
    } else {
        None
    };
    let noted = || noted_organization(account);
    match (owner, previous) {
        (Some(live), Some(stored)) if !stored.email.eq_ignore_ascii_case(&live.email) => {
            Relation::OtherPerson
        }
        (Some(live), Some(stored)) if stored.organization != live.organization => {
            Relation::OtherWorkspace
        }
        (Some(_), Some(_)) => Relation::Same,
        (Some(live), None) => match noted() {
            Some(organization) if organization != live.organization => Relation::OtherWorkspace,
            _ => Relation::Unknown,
        },
        (None, previous) if signed_in && (previous.is_some() || noted().is_some()) => {
            Relation::NotTold
        }
        (None, _) => Relation::Unknown,
    }
}

/// asx `readScopedAccountEmail`: `<credDir>/.claude.json` `oauthAccount.emailAddress|email`.
fn read_scoped_account_email() -> Option<String> {
    if !scoped_config() {
        return None;
    }
    let cred = claude_credentials_path();
    let dir = cred.parent()?;
    let data: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join(".claude.json")).ok()?).ok()?;
    let oa = data.get("oauthAccount")?;
    oa.get("emailAddress")
        .and_then(|v| v.as_str())
        .or_else(|| oa.get("email").and_then(|v| v.as_str()))
        .map(String::from)
}

// ---------------------------------------------------------------------------
// Anthropic HTTP.
// ---------------------------------------------------------------------------

/// `(status, json, retry-after)`. status 0 == network error. Mirrors asx `fetchAnthropicJson`.
async fn fetch_anthropic_json(path: &str, token: &str) -> (u16, Option<Value>, Option<String>) {
    let client = http_client();
    let url = format!("{}{path}", usage_base("https://api.anthropic.com"));
    match client
        .get(&url)
        .header("Authorization", format!("Bearer {token}"))
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "oauth-2025-04-20")
        .send()
        .await
    {
        Ok(res) => {
            let status = res.status().as_u16();
            let retry = res
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            if !(200..300).contains(&status) {
                return (status, None, retry);
            }
            let data = res.json::<Value>().await.ok();
            (status, data, retry)
        }
        Err(_) => (0, None, None),
    }
}

async fn extract_claude_email(cred_json: &str) -> Option<String> {
    // setup-token credentials cannot call the OAuth profile endpoint. Existing account email
    // metadata is retained by the store; a newly registered token may legitimately have none.
    if is_long_lived(cred_json) {
        return None;
    }
    profile_email(&fetch_profile(cred_json).await?)
}

async fn fetch_profile(cred_json: &str) -> Option<Value> {
    let token = get_claude_code_oauth_token(cred_json)?;
    fetch_anthropic_json("/api/oauth/profile", &token).await.1
}

/// Who a login belongs to, organization included. `None` when that cannot be asked: a long-lived
/// token has no profile, and an expired one is refused.
pub(crate) async fn login_owner(raw: &str) -> Option<Owner> {
    if is_long_lived(raw) || is_expired_at(raw, now_ms()) {
        return None;
    }
    let profile = fetch_profile(raw).await?;
    Some(Owner {
        email: profile_email(&profile)?,
        organization: profile_organization(&profile)?.to_string(),
    })
}

fn profile_organization(profile: &Value) -> Option<&str> {
    profile
        .pointer("/organization/uuid")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

fn profile_email(d: &Value) -> Option<String> {
    d.get("email_address")
        .and_then(|v| v.as_str())
        .or_else(|| d.get("email").and_then(|v| v.as_str()))
        .or_else(|| {
            d.get("account")
                .and_then(|a| a.get("email_address"))
                .and_then(|v| v.as_str())
        })
        .or_else(|| {
            d.get("account")
                .and_then(|a| a.get("email"))
                .and_then(|v| v.as_str())
        })
        .map(String::from)
}

// ---------------------------------------------------------------------------
// Adapter methods.
// ---------------------------------------------------------------------------

/// Names the account, since a login without one signs in to a different, default account, and the
/// token kind, since a plain login would turn a long-lived account into a browser one.
fn rejected_message(status: u16, account: &str, long_lived: bool) -> String {
    let flag = if long_lived { " --long-lived" } else { "" };
    format!(
        "token expired or invalid (HTTP {status}). Sign in again: aas login claude {}{flag}",
        aas_core::naming::shell_arg(account)
    )
}

pub(crate) async fn usage(account: &str) -> Usage {
    usage_inner(account, false).await
}

/// How long a 429 holds the account, in ms. One without a usable `Retry-After` says nothing about
/// a wait already in force, so a recheck that gets one must not cut that wait to the floor.
fn wait_after_429(retry_after: Option<&str>, standing_until: Option<i64>, now: i64) -> i64 {
    retry_after
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .filter(|&seconds| seconds > 0)
        .map(|seconds| seconds.saturating_mul(1000))
        .or_else(|| standing_until.map(|until| until.saturating_sub(now)))
        .unwrap_or(0)
}

/// Called only under snapshot's fetch lock after the recheck throttle is recorded.
pub(crate) async fn usage_recheck(account: &str) -> Usage {
    usage_inner(account, true).await
}

async fn usage_inner(account: &str, recheck: bool) -> Usage {
    let Some(raw) = get_secret(PROVIDER, account) else {
        return Usage::error("claude", "No stored credential for this account.");
    };
    let data: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let long_lived = data.get("type").and_then(|v| v.as_str()) == Some(LONG_LIVED_TOKEN_TYPE);
    let oauth = data.get("claudeAiOauth");
    let tier = oauth
        .and_then(|o| o.get("rateLimitTier"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let sub_type = oauth
        .and_then(|o| o.get("subscriptionType"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let sub_type = claude_plan_name(&sub_type, &tier);

    let token = get_claude_code_oauth_token(&raw);

    // Honor a prior 429's Retry-After without touching the network (see aas_core::backoff),
    // so we stop hammering (and re-extending) a rate-limited account. The headline is rebuilt
    // from stored fields only (profile=None), so org/has_max detail is intentionally omitted
    // while backing off — the point is to make zero API calls.
    let backoff_key = format!("claude/{account}");
    if let Some(until) =
        aas_core::backoff::rate_limited_until(&backoff_key).filter(|_| !(recheck && long_lived))
    {
        return Usage {
            headline: claude_base_info(long_lived, &sub_type, &tier, None),
            plan: if long_lived {
                None
            } else {
                Some(sub_type.clone())
            },
            error: Some(format!(
                "Usage refresh deferred after HTTP 429; retry in {} (stored backoff, not a live check).",
                aas_core::usage::retry_wait(until - now_ms())
            )),
            ..Default::default()
        };
    }

    let mut profile: Option<Value> = None;
    if let Some(tok) = token.as_ref().filter(|_| !long_lived) {
        let (status, prof, _) = fetch_anthropic_json("/api/oauth/profile", tok).await;
        if (200..300).contains(&status) {
            profile = prof;
        }
    }
    let headline = claude_base_info(long_lived, &sub_type, &tier, profile.as_ref());
    let plan = if long_lived { None } else { Some(sub_type) };

    let Some(token) = token else {
        return Usage {
            headline,
            plan,
            error: Some("Unable to fetch usage — no access token stored.".into()),
            ..Default::default()
        };
    };

    // A long-lived token cannot read the usage endpoint (inference scope only), so take the
    // numbers off an inference response's rate-limit headers instead.
    let (status, meters, retry) = if long_lived {
        usage_meters_via_probe(&token).await
    } else {
        let (status, usage_data, retry) = fetch_anthropic_json("/api/oauth/usage", &token).await;
        let meters = usage_data
            .as_ref()
            .map(build_claude_usage_meters)
            .unwrap_or_default();
        (status, meters, retry)
    };
    if status == 401 || status == 403 {
        // The rejection replaces the wait: left standing, the gate would hide it as "rate limited".
        aas_core::backoff::clear(&backoff_key);
        return Usage {
            headline,
            plan,
            error: Some(rejected_message(status, account, long_lived)),
            ..Default::default()
        };
    }
    if status == 429 {
        // Persist Anthropic's Retry-After so all local callers honor the same provider-supplied
        // gate. If it is absent/an HTTP-date we can't parse, let the safety floor apply.
        let standing = aas_core::backoff::rate_limited_until(&backoff_key);
        let hint_ms = wait_after_429(retry.as_deref(), standing, now_ms());
        let until = aas_core::backoff::record_rate_limit(&backoff_key, hint_ms);
        // A long-lived account is measured again well before a long wait ends.
        let retry_at = if long_lived {
            aas_core::backoff::next_automatic_recheck(&backoff_key).unwrap_or(until)
        } else {
            until
        };
        let secs = ((retry_at - now_ms()) / 1000).max(0);
        return rate_limited_usage(headline, plan, meters, long_lived, secs);
    }
    if meters.is_empty() {
        let why = match status {
            0 => "network error".to_string(),
            200 => "no quota data returned".to_string(),
            other => format!("HTTP {other}"),
        };
        return Usage {
            headline,
            plan,
            error: Some(format!("Unable to fetch usage ({why}).")),
            ..Default::default()
        };
    }
    aas_core::backoff::clear(&backoff_key); // recovered — drop any stale backoff
    Usage {
        headline,
        plan,
        meters,
        ..Default::default()
    }
}

pub(crate) async fn current_credential() -> Option<String> {
    if let Ok(tok) = std::env::var("CLAUDE_CODE_OAUTH_TOKEN") {
        if !tok.is_empty() {
            return Some(make_long_lived_token_credential(&tok));
        }
    }
    read_current_credentials()
}

/// The credential in Claude's native store, ignoring `CLAUDE_CODE_OAUTH_TOKEN`.
pub(crate) fn native_credential() -> Option<String> {
    read_current_credentials()
}

pub(crate) async fn current_email() -> Option<String> {
    if let Ok(tok) = std::env::var("CLAUDE_CODE_OAUTH_TOKEN") {
        if !tok.is_empty() {
            return extract_claude_email(&make_long_lived_token_credential(&tok)).await;
        }
    }
    let current = read_current_credentials()?;
    extract_claude_email(&current)
        .await
        .or_else(read_scoped_account_email)
}

pub(crate) async fn load_current(account: &str, label: Option<&str>) -> anyhow::Result<()> {
    if let Ok(tok) = std::env::var("CLAUDE_CODE_OAUTH_TOKEN") {
        if !tok.is_empty() {
            return load_long_lived_token(account, &tok).await;
        }
    }
    let current = read_current_credentials().ok_or_else(|| {
        anyhow::anyhow!(
            "No active Claude Code credentials found. Login with `claude` (or `claude auth login`) first, then run `aas load claude <name>`."
        )
    })?;
    let profile = if is_long_lived(&current) {
        None
    } else {
        fetch_profile(&current).await
    };
    let email = profile.as_ref().and_then(profile_email);
    let scoped_email = read_scoped_account_email();
    if let (Some(email), Some(scoped)) = (&email, &scoped_email) {
        if email.to_lowercase() != scoped.to_lowercase() {
            anyhow::bail!(
                "Claude scoped login mismatch: profile home says {scoped}, but credential token belongs to {email}. Refusing to save stale credentials."
            );
        }
    }
    // Claude records who signed in beside the credential, so a failed profile request does not
    // have to leave the account without an email.
    let organization = match &profile {
        Some(profile) => profile_organization(profile).map(String::from),
        None if is_long_lived(&current) => None,
        None => scoped_owner().map(|owner| owner.organization),
    };
    // An account that is loaded again keeps the MCP logins of its own profile: those in use can have
    // been made with other accounts.
    let current = match get_secret(PROVIDER, account) {
        Some(stored) => with_login(&stored, &current),
        None => current,
    };
    store_login(
        PROVIDER,
        account,
        label,
        email.or(scoped_email),
        organization.as_deref(),
        &current,
    )?;
    Ok(())
}

pub(crate) async fn switch_to(account: &str) -> anyhow::Result<()> {
    let stored = get_secret(PROVIDER, account).ok_or_else(|| {
        anyhow::anyhow!("No credentials stored for {PROVIDER}/{account}. Use 'aas load' first.")
    })?;
    let store = AccountStore::open_default();
    let before = store.get_active(PROVIDER)?;
    // First, as it is the easier one to undo: the native copies may not fit back where they were.
    set_active(PROVIDER, account)?;
    if is_long_lived(&stored) {
        return Ok(());
    }
    let written = native_credentials()
        .map_err(anyhow::Error::from)
        .and_then(|current| {
            let current: Vec<_> = current.into_iter().map(|(raw, _)| raw).collect();
            write_active_credentials(&with_current_mcp_logins(&stored, &current)).or_else(|error| {
                match native_credentials() {
                    // Only a step after the write failed: this is the login Claude uses now.
                    Ok(now) if now.first().is_some_and(|(raw, _)| same_login(raw, &stored)) => {
                        Ok(())
                    }
                    Ok(_) => Err(error),
                    Err(_) => Err(anyhow::anyhow!(
                        "{error}. The login Claude uses now could not be read back: it can be the \
                         one of {account} already. Once the Keychain is unlocked, run: aas switch \
                         {PROVIDER} {}",
                        aas_core::naming::shell_arg(account)
                    )),
                }
            })
        });
    if let Err(error) = &written {
        if let Err(marker) = store.restore_active(PROVIDER, before.as_deref()) {
            anyhow::bail!("{error}; {account} is still marked as active: {marker}");
        }
    }
    written
}

pub(crate) async fn clear_current() -> anyhow::Result<()> {
    if cfg!(target_os = "macos") {
        let services: Vec<String> = if let Some(dir) = claude_scoped_config_dir() {
            vec![claude_keychain_service(Some(&dir))]
        } else {
            vec![
                claude_keychain_service(None),
                "Claude Code - credentials".to_string(),
                "claude-code-credentials".to_string(),
            ]
        };
        for svc in services {
            delete_credential(&svc)?;
        }
        return Ok(());
    }
    match std::fs::remove_file(claude_credentials_path()) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

pub(crate) async fn is_expired(account: &str) -> bool {
    let Some(raw) = get_secret(PROVIDER, account) else {
        return false;
    };
    is_expired_at(&raw, now_ms())
}

/// Whether the stored credential moved on while `used` was being refused. A running Claude session
/// renews the same credential without aas's lock, and then only `used` is dead, not the account.
fn renewed_elsewhere(current: Option<&str>, used: &str, now: i64) -> bool {
    // A credential that could not be read says nothing.
    let Some(current) = current else {
        return false;
    };
    let renewed = serde_json::from_str::<Value>(current).is_ok_and(|document| {
        document["claudeAiOauth"]["refreshToken"]
            .as_str()
            .is_some_and(|token| token != used)
    });
    renewed && !is_expired_at(current, now)
}

/// Whether Claude's own login can be a renewed copy of the one just refused: a different refresh
/// token that no stored account holds.
fn may_be_renewed_copy(native: &str, used: &str, stored: &[String]) -> bool {
    let refresh_token = |raw: &str| {
        serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|document| {
                document["claudeAiOauth"]["refreshToken"]
                    .as_str()
                    .filter(|token| !token.is_empty())
                    .map(String::from)
            })
    };
    refresh_token(native).is_some_and(|token| {
        token != used
            && !stored
                .iter()
                .any(|raw| refresh_token(raw).as_ref() == Some(&token))
    })
}

/// Whether Claude's own login should be offered in place of a new sign-in. A session outside aas
/// renews only that login, which leaves the stored copy with a dead refresh token.
///
/// aas does not take it over by itself: the refused copy can no longer say which organization it
/// was for, and one email can have several.
async fn own_login_matches(account: &str, used: &str) -> bool {
    // `aas load` would store this token instead of the login.
    if std::env::var("CLAUDE_CODE_OAUTH_TOKEN").is_ok_and(|token| !token.is_empty()) {
        return false;
    }
    let Some(native) = read_current_credentials() else {
        return false;
    };
    let Ok(accounts) = AccountStore::open_default().list(Some(PROVIDER)) else {
        return false;
    };
    let stored: Vec<String> = accounts
        .iter()
        .filter_map(|other| get_secret(PROVIDER, &other.name))
        .collect();
    let Some(email) = accounts
        .into_iter()
        .find(|other| other.name == account)
        .and_then(|own| own.email)
    else {
        return false;
    };
    may_be_renewed_copy(&native, used, &stored)
        && current_email()
            .await
            .is_some_and(|native| native.eq_ignore_ascii_case(&email))
        // `aas load` would refuse it.
        && !crate::Provider::Claude.is_someone_elses(account, &native).await
}

fn own_login_message(account: &str) -> String {
    let account = aas_core::naming::shell_arg(account);
    format!(
        "refresh token invalid/revoked, as happens when Claude renews its own login. That login has \
         the same email. To use it: aas load claude {account}. To sign in again instead: aas login \
         claude {account}"
    )
}

/// The credential document with its sign-in replaced. Everything else in it, such as MCP server
/// logins, belongs to Claude Code and is kept.
fn with_oauth(document: &Value, oauth: &Value) -> String {
    let mut document = document.clone();
    document["claudeAiOauth"] = oauth.clone();
    document.to_string()
}

/// Give the native Claude login the renewed credential, but only while it holds the one just used.
/// `read` gives every native copy, the one Claude uses first. `write` is told whether the file holds
/// another login, which must stay.
///
/// Tried twice, since Ctrl+C also stops the system tool that reads and writes the Keychain. Each
/// try looks again at whose login is there: Claude does not take aas's lock, so another account may
/// have signed in meanwhile. The first try may also have written `renewed` before it failed.
fn sync_native(
    used: &str,
    renewed: &str,
    read: impl Fn() -> std::io::Result<Vec<String>>,
    write: impl Fn(&str, bool) -> anyhow::Result<()>,
) -> anyhow::Result<bool> {
    let ours = |raw: &String| same_login(raw, used) || same_login(raw, renewed);
    let attempt = || {
        let mut native = read()?;
        if !native.first().is_some_and(ours) {
            return Ok(false);
        }
        let copies = native.len();
        native.retain(|raw| {
            ours(raw) || crate::native_owner::is_signed_out(crate::Provider::Claude, raw)
        });
        // The MCP logins of the account's own profile stay there.
        let renewed = with_login("{}", renewed);
        write(
            &with_current_mcp_logins(&renewed, &native),
            native.len() < copies,
        )
        .map(|()| true)
    };
    attempt().or_else(|_| attempt())
}

pub(crate) async fn refresh(account: &str) -> RefreshOutcome {
    let fail = |m: String| RefreshOutcome {
        ok: false,
        message: m,
        needs_relogin: false,
    };
    let done = |m: String| RefreshOutcome {
        ok: true,
        message: m,
        needs_relogin: false,
    };

    let Some(raw) = get_secret(PROVIDER, account) else {
        return fail("no stored credential".into());
    };
    if is_long_lived(&raw) {
        return done("long-lived token does not need refresh".into());
    }
    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return fail("stored credential is not valid JSON".into());
    };
    let Some(o) = parsed.get("claudeAiOauth").cloned() else {
        return fail("stored credential is not valid JSON".into());
    };
    let Some(refresh_token) = o
        .get("refreshToken")
        .and_then(|v| v.as_str())
        .map(String::from)
    else {
        return RefreshOutcome {
            ok: false,
            message: "no refresh token stored".into(),
            needs_relogin: true,
        };
    };

    let client = http_client();
    let body = json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "client_id": CLAUDE_OAUTH_CLIENT_ID,
    });
    let _hold = crate::hold_signals::hold().await;
    let res = match client
        .post(token_url())
        .header("content-type", "application/json")
        .json(&body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return fail(format!("network error: {e}")),
    };
    let status = res.status();
    if !status.is_success() {
        let j = res.json::<Value>().await.unwrap_or_else(|_| json!({}));
        if j.get("error").and_then(|v| v.as_str()) == Some("invalid_grant") {
            let current = get_secret(PROVIDER, account);
            if renewed_elsewhere(current.as_deref(), &refresh_token, now_ms()) {
                return done("already refreshed by a running session".into());
            }
            if own_login_matches(account, &refresh_token).await {
                return fail(own_login_message(account));
            }
            return RefreshOutcome {
                ok: false,
                message: "refresh token invalid/revoked".into(),
                needs_relogin: true,
            };
        }
        let err = j.get("error").and_then(|v| v.as_str()).unwrap_or("");
        return fail(format!("refresh failed (HTTP {}: {err})", status.as_u16()));
    }
    let j = match res.json::<Value>().await {
        Ok(v) => v,
        Err(e) => return fail(format!("invalid refresh response: {e}")),
    };
    let Some(access_token) = j
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|token| !token.is_empty())
        .map(String::from)
    else {
        return fail("refresh response did not contain access_token".into());
    };
    let new_refresh = j
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or(refresh_token);
    let expires_in = j.get("expires_in").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let expires_at = now_ms() + (expires_in * 1000.0) as i64;

    let mut oauth_obj = o.as_object().cloned().unwrap_or_default();
    oauth_obj.insert("accessToken".into(), json!(access_token));
    oauth_obj.insert("refreshToken".into(), json!(new_refresh));
    oauth_obj.insert("expiresAt".into(), json!(expires_at));
    let oauth = Value::Object(oauth_obj);
    let mut new_raw = with_oauth(&parsed, &oauth);
    // Tried twice: Ctrl+C also stops the system tool that writes the Keychain.
    if set_renewed_secret(PROVIDER, account, &raw, &new_raw).is_err()
        && set_renewed_secret(PROVIDER, account, &raw, &new_raw).is_err()
    {
        // A document too long for the Keychain takes a path with more ways to fail. The old refresh
        // token is already spent, so keep at least the sign-in.
        new_raw = json!({ "claudeAiOauth": oauth }).to_string();
        if let Err(e) = set_renewed_secret(PROVIDER, account, &raw, &new_raw) {
            return fail(format!("failed to store refreshed credential: {e}"));
        }
    }

    note_renewal(account);

    let native = sync_native(
        &raw,
        &new_raw,
        || {
            Ok(native_credentials()?
                .into_iter()
                .map(|(raw, _)| raw)
                .collect())
        },
        |raw, file_is_anothers| {
            if !file_is_anothers {
                return write_active_credentials(raw);
            }
            if !credential_fits_security_cli(raw) {
                anyhow::bail!("its file holds another login");
            }
            let service = claude_keychain_service(claude_scoped_config_dir().as_deref());
            Ok(write_credential(&service, raw)?)
        },
    );
    let native = match native {
        Ok(true) => " [native synced]".to_string(),
        Ok(false) => String::new(),
        Err(error) => format!(
            "; the native Claude login still has the old token ({error}). Run: aas switch {}",
            aas_core::naming::shell_arg(account)
        ),
    };
    let iso = Timestamp::from_millisecond(expires_at)
        .map(|timestamp| format!("{timestamp:.3}"))
        .unwrap_or_default();
    done(format!("refreshed (expires {iso}){native}"))
}

/// Debug builds let a test answer on this computer instead; a release has no way to redirect logins.
fn token_url() -> String {
    #[cfg(debug_assertions)]
    if let Some(url) = std::env::var("AAS_TEST_CLAUDE_TOKEN_URL")
        .ok()
        .filter(|url| {
            reqwest::Url::parse(url)
                .is_ok_and(|url| url.scheme() == "http" && url.host_str() == Some("127.0.0.1"))
        })
    {
        return url;
    }
    "https://console.anthropic.com/v1/oauth/token".into()
}

/// For an aas about to end by a signal, where nobody else gets to say it.
pub(crate) fn warn_of_misses_before_stopping() {
    use std::io::Write;
    for name in take_renewals_claude_misses() {
        // Not `eprintln!`: the terminal may be the thing that was closed.
        let _ = writeln!(std::io::stderr(), "! {}", older_claude_item_warning(&name));
    }
}

/// What to say when a login stored for `name` may not have reached Claude Code's own Keychain item.
pub fn older_claude_item_warning(name: &str) -> String {
    format!(
        "Claude Code's own login for {name} in the Keychain could not be opened to update it. It \
         may be older than the one stored here, and sessions that can open it use it. If it is, \
         delete it in a terminal on that Mac: {}",
        delete_claude_item_command(name)
    )
}

pub fn delete_claude_item_command(name: &str) -> String {
    let home = aas_core::naming::profile_home(PROVIDER, name);
    format!(
        "security delete-generic-password -s \"{}\"",
        aas_core::keychain::claude_keychain_service(Some(&home))
    )
}

/// Accounts whose renewed login did not reach Claude Code's own Keychain item.
static MISSED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Looked up at once: by the time anyone can be told, the Keychain may be open again and the item
/// still old.
fn note_renewal(account: &str) {
    let unreadable = || aas_core::secure_store::claude_own_item_is_unreadable(PROVIDER, account);
    // Asked twice: Ctrl+C also stops the system tool that looks.
    if unreadable() && unreadable() {
        MISSED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(account.to_owned());
    }
}

/// The accounts renewed since the last call whose own Keychain item could not be opened, so that
/// Claude Code may go on with the login that was replaced.
pub fn take_renewals_claude_misses() -> BTreeSet<String> {
    std::mem::take(
        &mut *MISSED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    )
}

pub(crate) fn login_command() -> Option<Vec<String>> {
    Some(vec!["claude".into(), "auth".into(), "login".into()])
}

pub(crate) async fn load_long_lived_token(account: &str, token: &str) -> anyhow::Result<()> {
    let raw = make_long_lived_token_credential(token);
    let email = extract_claude_email(&raw).await;
    store_login(PROVIDER, account, Some(account), email, None, &raw)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn a_renewal_claudes_own_item_misses_is_remembered_once() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = crate::common::tests::ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let dir = std::env::temp_dir().join(format!("aas-missed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Stands in for the Keychain, locked (36) or without the item (44).
        let security = dir.join("security");
        let answer = |code: i32| {
            std::fs::write(&security, format!("#!/bin/sh\nexit {code}\n")).unwrap();
            std::fs::set_permissions(&security, std::fs::Permissions::from_mode(0o700)).unwrap();
            crate::test_program::settle(&security);
        };
        let path = std::env::var("PATH").unwrap();
        std::env::set_var("PATH", format!("{}:{path}", dir.display()));
        std::env::set_var("AAS_CONFIG_DIR", &dir);
        std::env::set_var("AAS_NO_KEYCHAIN", "1");
        answer(44);
        note_renewal("open");
        answer(36);
        note_renewal("locked");
        // Opened again before anyone was told: the item is still the old one.
        answer(44);
        let (missed, again) = (take_renewals_claude_misses(), take_renewals_claude_misses());
        std::env::remove_var("AAS_NO_KEYCHAIN");
        std::env::remove_var("AAS_CONFIG_DIR");
        std::env::set_var("PATH", path);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(missed.into_iter().collect::<Vec<_>>(), ["locked"]);
        assert!(again.is_empty());
    }

    #[test]
    fn a_429_without_retry_after_keeps_the_wait_already_in_force() {
        const DAY: i64 = 86_400_000;
        let standing = Some(3 * DAY + 5);
        for unusable in [None, Some("0"), Some("Thu, 01 Jan 2026 00:00:00 GMT")] {
            assert_eq!(wait_after_429(unusable, standing, 5), 3 * DAY);
            assert_eq!(wait_after_429(unusable, None, 5), 0);
        }
        // A new answer from the provider wins, also when it is shorter.
        assert_eq!(wait_after_429(Some(" 90 "), standing, 5), 90_000);
    }

    #[test]
    fn a_refused_refresh_token_is_fine_once_another_process_has_renewed_it() {
        let stored = |refresh: &str, expires_at: i64| {
            json!({ "claudeAiOauth": {
                "accessToken": "a", "refreshToken": refresh, "expiresAt": expires_at
            } })
            .to_string()
        };
        let now = 1_700_000_000_000;
        let later = now + 3_600_000;
        assert!(renewed_elsewhere(Some(&stored("new", later)), "old", now));
        assert!(!renewed_elsewhere(Some(&stored("old", later)), "old", now));
        assert!(!renewed_elsewhere(Some(&stored("new", now)), "old", now));
        assert!(!renewed_elsewhere(None, "old", now));
    }

    #[test]
    fn claudes_own_login_is_offered_only_when_it_can_be_a_renewed_copy() {
        let login = |refresh: &str| {
            json!({ "claudeAiOauth": { "accessToken": "a", "refreshToken": refresh } }).to_string()
        };
        let stored = [login("used"), login("other")];
        assert!(may_be_renewed_copy(&login("renewed"), "used", &stored));
        // Just as dead, another account's, or no login that could be renewed.
        assert!(!may_be_renewed_copy(&login("used"), "used", &stored));
        assert!(!may_be_renewed_copy(&login("other"), "used", &stored));
        assert!(!may_be_renewed_copy(&login(""), "used", &stored));
        assert!(!may_be_renewed_copy("not json", "used", &stored));

        let message = own_login_message("my work");
        let account = aas_core::naming::shell_arg("my work");
        assert!(
            message.contains(&format!(": aas load claude {account}. ")),
            "{message}"
        );
        assert!(
            message.ends_with(&format!(": aas login claude {account}")),
            "{message}"
        );
    }

    #[test]
    fn an_interrupted_sync_is_tried_again_but_never_replaces_another_login() {
        use std::cell::{Cell, RefCell};
        // What is in the native place, and which calls fail, by position.
        let run = |fail_read: Option<u32>, fail_write: Option<u32>, meanwhile: Option<&str>| {
            let native = RefCell::new("used".to_string());
            let (reads, writes) = (Cell::new(0), Cell::new(0));
            let next = |count: &Cell<u32>| {
                count.set(count.get() + 1);
                Some(count.get())
            };
            let result = sync_native(
                "used",
                "renewed",
                || {
                    if next(&reads) == fail_read {
                        return Err(std::io::Error::other("interrupted"));
                    }
                    Ok(vec![native.borrow().clone()])
                },
                |raw, _| {
                    if next(&writes) == fail_write {
                        if let Some(other) = meanwhile {
                            *native.borrow_mut() = other.to_string();
                        }
                        anyhow::bail!("interrupted");
                    }
                    *native.borrow_mut() = raw.to_string();
                    Ok(())
                },
            );
            (result.unwrap(), native.into_inner())
        };
        let synced = (true, "renewed".to_string());
        assert_eq!(run(None, None, None), synced);
        assert_eq!(run(Some(1), None, None), synced);
        assert_eq!(run(None, Some(1), None), synced);
        assert_eq!(run(None, Some(1), Some("renewed")), synced);
        assert_eq!(
            run(None, Some(1), Some("someone else")),
            (false, "someone else".to_string())
        );
    }

    #[test]
    fn a_renewal_reaches_a_native_login_with_other_mcp_logins() {
        let document = |token: &str, server: &str| {
            json!({"claudeAiOauth":{"accessToken":token},"mcpOAuth":{server:{"accessToken":"m"}}})
                .to_string()
        };
        let written = std::cell::RefCell::new((String::new(), false));
        let sync = |native: &[String]| {
            sync_native(
                &document("used", "profile"),
                &document("renewed", "profile"),
                || Ok(native.to_vec()),
                |raw, file_is_anothers| {
                    *written.borrow_mut() = (raw.to_string(), file_is_anothers);
                    Ok(())
                },
            )
            .unwrap()
        };
        let native = document("used", "native");
        let renewed = document("renewed", "native");
        assert!(sync(std::slice::from_ref(&native)));
        assert_eq!(*written.borrow(), (renewed.clone(), false));
        // macOS can have a second copy in the file. Another login in it stays there.
        assert!(sync(&[native.clone(), document("another", "file")]));
        assert_eq!(*written.borrow(), (renewed, true));
        let signed_out = json!({"mcpOAuth":{"file":{"accessToken":"m"}}}).to_string();
        for file in [document("used", "file"), signed_out] {
            assert!(sync(&[native.clone(), file]));
            let both = json!({"claudeAiOauth":{"accessToken":"renewed"},"mcpOAuth":{
                "file":{"accessToken":"m"},"native":{"accessToken":"m"}}});
            assert_eq!(*written.borrow(), (both.to_string(), false));
        }
        assert!(!sync(&[document("another", "profile"), native]));
        assert!(!sync(&[]));
    }

    #[test]
    fn mcp_logins_in_use_win_and_the_accounts_own_fill_the_gaps() {
        let stored = json!({"claudeAiOauth":{"accessToken":"b"},"mcpOAuth":{
            "both":{"accessToken":"old"}, "ended":{"accessToken":"own"},
            "own":{"accessToken":"own"}}});
        let current = json!({"claudeAiOauth":{"accessToken":"a"},"organization":"a","mcpOAuth":{
            "both":{"accessToken":"live"}, "ended":{"accessToken":""},
            "live":{"accessToken":"live"}},"mcpOAuthClientConfig":{"live":{"clientSecret":"s"}}});
        let switched = with_current_mcp_logins(&stored.to_string(), &[current.to_string()]);
        assert_eq!(
            serde_json::from_str::<Value>(&switched).unwrap(),
            json!({"claudeAiOauth":{"accessToken":"b"},"mcpOAuth":{
                "both":{"accessToken":"live"}, "ended":{"accessToken":"own"},
                "own":{"accessToken":"own"}, "live":{"accessToken":"live"}},
                "mcpOAuthClientConfig":{"live":{"clientSecret":"s"}}})
        );
        // With nothing to add it is written as it was stored.
        let plain = r#"{"z":1, "claudeAiOauth":{}}"#;
        for current in [vec![], vec!["{broken".to_string()], vec!["{}".to_string()]] {
            assert_eq!(with_current_mcp_logins(plain, &current), plain);
        }
    }

    #[test]
    fn a_refresh_keeps_the_rest_of_the_credential_document() {
        let document = json!({
            "claudeAiOauth": { "accessToken": "old" },
            "mcpOAuth": { "server": { "accessToken": "mcp" } },
            "unknown": 1,
        });
        let renewed: Value =
            serde_json::from_str(&with_oauth(&document, &json!({ "accessToken": "new" }))).unwrap();
        assert_eq!(renewed["claudeAiOauth"]["accessToken"], "new");
        assert_eq!(renewed["mcpOAuth"], document["mcpOAuth"]);
        assert_eq!(renewed["unknown"], 1);
    }

    #[test]
    fn long_lived_email_lookup_completes_without_a_network_runtime() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        let credential = make_long_lived_token_credential("synthetic-long-lived-token");
        let mut lookup = std::pin::pin!(extract_claude_email(&credential));
        // A network request would require a Tokio reactor. Token registration must be able to
        // complete immediately without one, rather than waiting on an unsupported API call.
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(
            lookup.as_mut().poll(&mut context),
            Poll::Ready(None)
        ));
    }

    #[test]
    fn a_rejected_token_says_how_to_renew_that_very_account() {
        assert!(rejected_message(401, "work", true)
            .ends_with("(HTTP 401). Sign in again: aas login claude work --long-lived"));
        assert!(rejected_message(403, "work", false).ends_with("aas login claude work"));
        assert!(!rejected_message(401, "my work", true).contains("claude my work"));
    }

    #[test]
    fn denied_probe_preserves_current_quota_as_cacheable_usage() {
        let meters = vec![
            Meter::new("5h", 100.0, Some(1234)),
            Meter::new("7d", 42.0, None),
        ];
        let usage = rate_limited_usage("long-lived token".into(), None, meters.clone(), true, 600);
        assert_eq!(usage.meters, meters);
        assert!(usage.error.is_none());
        assert!(usage.notes[0].contains("Inference probe was rate limited"));
        assert!(rate_limited_usage("claude".into(), None, vec![], true, 600)
            .error
            .is_some());
        assert!(
            rate_limited_usage("claude".into(), None, meters, false, 600)
                .error
                .is_some()
        );
    }

    #[test]
    fn nonfinite_headers_are_not_successful_quota_observations() {
        for invalid in ["NaN", "inf", "-inf"] {
            assert!(meters_from_ratelimit_headers(|_| Some(invalid.into())).is_empty());
        }
    }

    #[test]
    fn ratelimit_headers_become_usage_meters() {
        let fake = |name: &str| -> Option<String> {
            match name {
                "anthropic-ratelimit-unified-5h-utilization" => Some("0.38".into()),
                "anthropic-ratelimit-unified-5h-reset" => Some("1788781200".into()),
                "anthropic-ratelimit-unified-7d-utilization" => Some("0.13".into()),
                "anthropic-ratelimit-unified-7d-reset" => Some("1789246800".into()),
                _ => None,
            }
        };
        let meters = meters_from_ratelimit_headers(fake);
        assert_eq!(meters.len(), 2);
        // The header is a fraction; the meter (like the usage endpoint) is a percentage.
        assert_eq!(meters[0].label, "5h");
        assert!((meters[0].used_pct - 38.0).abs() < 1e-9);
        assert_eq!(meters[0].reset_ms, Some(1_788_781_200_000));
        assert_eq!(meters[1].label, "7d");
        assert!((meters[1].used_pct - 13.0).abs() < 1e-9);
    }

    #[test]
    fn ratelimit_headers_skip_windows_that_are_absent_or_unparsable() {
        let only_7d = |name: &str| -> Option<String> {
            match name {
                "anthropic-ratelimit-unified-5h-utilization" => Some("not-a-number".into()),
                "anthropic-ratelimit-unified-7d-utilization" => Some("1.5".into()),
                _ => None,
            }
        };
        let meters = meters_from_ratelimit_headers(only_7d);
        assert_eq!(meters.len(), 1);
        assert_eq!(meters[0].label, "7d");
        assert!((meters[0].used_pct - 100.0).abs() < 1e-9, "clamped to 100");
        assert_eq!(meters[0].reset_ms, None);
        assert!(meters_from_ratelimit_headers(|_| None).is_empty());
    }

    #[test]
    fn oauth_token_extraction() {
        let oauth = r#"{"claudeAiOauth":{"accessToken":"acc-123","refreshToken":"ref","subscriptionType":"max","rateLimitTier":"default","expiresAt":1750000000000}}"#;
        assert_eq!(
            get_claude_code_oauth_token(oauth).as_deref(),
            Some("acc-123")
        );

        let ll = r#"{"type":"claude-code-oauth-token","token":"sk-ll-token"}"#;
        assert_eq!(
            get_claude_code_oauth_token(ll).as_deref(),
            Some("sk-ll-token")
        );
        assert!(is_long_lived(ll));
        assert!(!is_long_lived(oauth));

        // bare `accessToken`
        let bare = r#"{"accessToken":"top-level"}"#;
        assert_eq!(
            get_claude_code_oauth_token(bare).as_deref(),
            Some("top-level")
        );

        // non-JSON → returned verbatim
        assert_eq!(
            get_claude_code_oauth_token("raw-token").as_deref(),
            Some("raw-token")
        );
        assert_eq!(get_claude_code_oauth_token(""), None);
    }

    #[test]
    fn token_normalization() {
        assert_eq!(normalize_claude_code_oauth_token("  sk-abc  "), "sk-abc");
        assert_eq!(
            normalize_claude_code_oauth_token("export CLAUDE_CODE_OAUTH_TOKEN=sk-xyz"),
            "sk-xyz"
        );
        assert_eq!(
            normalize_claude_code_oauth_token("CLAUDE_CODE_OAUTH_TOKEN=\"sk-quoted\""),
            "sk-quoted"
        );
        assert_eq!(
            normalize_claude_code_oauth_token("'sk-single'"),
            "sk-single"
        );
    }

    #[test]
    fn expiry_skew() {
        let now = 1_000_000_000_000i64;
        // expiresAt within 60s → expired
        let raw = format!(r#"{{"claudeAiOauth":{{"expiresAt":{}}}}}"#, now + 30_000);
        assert!(is_expired_at(&raw, now));
        // comfortably in the future → not expired
        let raw2 = format!(r#"{{"claudeAiOauth":{{"expiresAt":{}}}}}"#, now + 120_000);
        assert!(!is_expired_at(&raw2, now));
        // long-lived → never expired
        assert!(!is_expired_at(
            r#"{"type":"claude-code-oauth-token","token":"x"}"#,
            now
        ));
        // no expiresAt → not expired
        assert!(!is_expired_at(r#"{"claudeAiOauth":{}}"#, now));
    }

    #[test]
    fn current_plan_names_do_not_infer_verification_or_unknown_tiers() {
        assert_eq!(claude_plan_name("ultra", "unknown"), "ultra");
        assert_eq!(claude_plan_name(" Max ", "default_claude_max_20x"), "ultra");
        assert_eq!(claude_plan_name("max", "default_claude_max_5x"), "max");
        assert_eq!(claude_plan_name("max", "unknown"), "max");
        assert_eq!(claude_plan_name("team", "default_claude_max_20x"), "team");
        assert_eq!(
            claude_plan_name("unknown", "default_claude_max_20x"),
            "unknown"
        );
    }

    #[test]
    fn weekly_only_responses_do_not_create_a_five_hour_limit() {
        for payload in [
            json!({"seven_day":{"utilization":32,"resets_at":"2026-11-08T00:00:00Z"}}),
            json!({"five_hour":null,"seven_day":{"utilization":32,"resets_at":"2026-11-08T00:00:00Z"}}),
            json!({"fiveHour":null,"sevenDay":{"utilization":32,"resetsAt":"2026-11-08T00:00:00Z"}}),
        ] {
            let meters = build_claude_usage_meters(&payload);
            assert_eq!(meters.len(), 1);
            assert_eq!(meters[0].label, "7d");
            assert_eq!(meters[0].used_pct, 32.0);
            assert!(meters[0].reset_ms.is_some());
        }
        let meters = meters_from_ratelimit_headers(|name| match name {
            "anthropic-ratelimit-unified-7d-utilization" => Some("0.32".into()),
            "anthropic-ratelimit-unified-7d-reset" => Some("1794096000".into()),
            _ => None,
        });
        assert_eq!(meters.len(), 1);
        assert_eq!(meters[0].label, "7d");
        assert!(build_claude_usage_meters(&json!({})).is_empty());
    }

    #[test]
    fn usage_meters_snake_and_camel() {
        let snake = json!({
            "five_hour": {"utilization": 42.5, "resets_at": 1750000000000i64},
            "seven_day": {"utilization": 150.0}
        });
        let m = build_claude_usage_meters(&snake);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].label, "5h");
        assert!((m[0].used_pct - 42.5).abs() < 1e-9);
        assert_eq!(m[0].reset_ms, Some(1750000000000));
        // over-100 utilization is clamped
        assert!((m[1].used_pct - 100.0).abs() < 1e-9);
        assert_eq!(m[1].reset_ms, None);

        let camel = json!({"fiveHour": {"utilization": 10}, "sevenDay": {"utilization": 20}});
        let m2 = build_claude_usage_meters(&camel);
        assert_eq!(m2.len(), 2);
        assert_eq!(m2[1].label, "7d");
    }

    #[test]
    fn reset_iso_and_ms() {
        assert_eq!(
            parse_flexible_reset_ms(&json!(1750000000000i64)),
            Some(1750000000000)
        );
        let iso = parse_flexible_reset_ms(&json!("2026-07-06T00:00:00.125Z"));
        assert_eq!(iso, Some(1_783_296_000_125));
        assert_eq!(
            parse_flexible_reset_ms(&json!("2026-07-06T09:00:00.125+09:00")),
            iso
        );
        assert!(parse_flexible_reset_ms(&json!(true)).is_none());
    }

    #[test]
    fn base_info_with_and_without_profile() {
        assert_eq!(
            claude_base_info(false, "max", "default", None),
            "subscription=max tier=default"
        );
        let prof = json!({
            "organization": {"organization_type": "business", "has_claude_max": true},
            "account": {"has_claude_max": false}
        });
        assert_eq!(
            claude_base_info(false, "max", "default", Some(&prof)),
            "subscription=max tier=default org=business has_max=yes"
        );
        assert_eq!(
            claude_base_info(true, "max", "default", None),
            "long-lived token"
        );
    }
}
