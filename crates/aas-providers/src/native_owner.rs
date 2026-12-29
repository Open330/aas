//! Whose login the native store holds, asked just before `aas switch` replaces it.
//!
//! The CLIs renew their login in place, so the native copy can be the only working one. It is
//! saved to the account it provably belongs to. The active marker is no proof: anyone can have
//! signed in with the CLI since. When nothing proves the owner, the switch must not go ahead.

use crate::Provider;
use aas_core::jwt::decode_jwt_claims;
use serde_json::Value;

/// Who Anthropic says a Claude login belongs to. One address can sit in several organizations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Owner {
    pub email: String,
    pub organization: String,
}

impl Owner {
    fn is(&self, other: &Owner) -> bool {
        self.organization == other.organization && self.email.eq_ignore_ascii_case(&other.email)
    }
}

/// A stored account the native login may belong to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub name: String,
    pub secret: String,
    /// Claude only, whose credential does not say who it belongs to.
    pub owner: Option<Owner>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Replacing the native login loses no login.
    Safe,
    /// The native login is a newer copy of this account's.
    SaveTo(String),
    /// Why its owner, or which copy is newer, could not be established.
    Unknown(&'static str),
}

pub(crate) const NO_OWNER: &str = "it matches no stored account";

/// Whether the owner can only be learned by asking Anthropic: no stored copy settles it.
pub(crate) fn needs_lookup(provider: Provider, native: &str, candidates: &[Candidate]) -> bool {
    provider == Provider::Claude
        && decide(provider, native, None, candidates) == Verdict::Unknown(NO_OWNER)
}

/// `looked_up` is the owner of a Claude login; the other providers' credentials name theirs.
pub(crate) fn decide(
    provider: Provider,
    native: &str,
    looked_up: Option<&Owner>,
    candidates: &[Candidate],
) -> Verdict {
    if native.trim().is_empty() || candidates.iter().any(|stored| stored.secret == native) {
        return Verdict::Safe;
    }
    let Ok(mut document) = serde_json::from_str::<Value>(native) else {
        return Verdict::Unknown("it could not be parsed");
    };
    if provider == Provider::Claude {
        crate::claude::keep_account_part(&mut document);
    }
    if !holds_login(provider, &document) {
        return Verdict::Safe;
    }
    let stored: Vec<(&Candidate, Value)> = candidates
        .iter()
        .filter_map(|candidate| Some((candidate, stored_document(provider, &candidate.secret)?)))
        .collect();
    if stored.iter().any(|(_, stored)| *stored == document) {
        return Verdict::Safe;
    }

    let key = login_key(provider, &document);
    let same_login: Vec<_> = stored
        .iter()
        .filter(|(_, stored)| key.is_some() && login_key(provider, stored) == key)
        .collect();
    if let Some((first, _)) = same_login.first() {
        let ours = expiry_ms(provider, &document);
        // One up-to-date copy is enough to lose nothing.
        let kept = same_login
            .iter()
            .any(|(_, stored)| expiry_ms(provider, stored) > ours);
        return if kept {
            Verdict::Safe
        } else {
            Verdict::SaveTo(first.name.clone())
        };
    }

    let owners: Vec<_> = stored
        .iter()
        .filter(|(candidate, stored)| same_owner(provider, &document, looked_up, candidate, stored))
        .collect();
    let [(owner, stored)] = owners.as_slice() else {
        return Verdict::Unknown(if owners.is_empty() {
            NO_OWNER
        } else {
            "it matches more than one stored account"
        });
    };
    match up_to_date(provider, &document, stored) {
        Some(true) => Verdict::SaveTo(owner.name.clone()),
        Some(false) => Verdict::Safe,
        None => Verdict::Unknown("it could not be told whether it is newer than the stored login"),
    }
}

/// Whether the native login is at least as new as the stored one, or `None` if that is unclear.
fn up_to_date(provider: Provider, native: &Value, stored: &Value) -> Option<bool> {
    if provider != Provider::Pi {
        return Some(expiry_ms(provider, native)? >= expiry_ms(provider, stored)?);
    }
    // Pi keeps one login per vendor, and each is renewed on its own.
    let expires = |entry: &Value| entry.get("expires").and_then(Value::as_i64);
    let mut verdict = None;
    for (vendor, entry) in native.as_object()? {
        let stored = stored.get(vendor)?;
        if stored == entry {
            continue;
        }
        let newer = expires(entry)? >= expires(stored)?;
        if verdict.is_some_and(|earlier| earlier != newer) {
            return None;
        }
        verdict = Some(newer);
    }
    verdict
}

/// A stored credential in the shape `switch_to` writes to the native store, without what Claude keeps
/// there whoever signs in.
fn stored_document(provider: Provider, raw: &str) -> Option<Value> {
    match provider {
        Provider::Grok => Some(crate::key_adapter::grok_auth_file_from_credential(raw)),
        Provider::Claude => {
            let mut document = serde_json::from_str(raw).ok()?;
            crate::claude::keep_account_part(&mut document);
            Some(document)
        }
        _ => serde_json::from_str(raw).ok(),
    }
}

fn text<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

/// Whether `raw` is what a signed-out CLI leaves behind.
pub(crate) fn is_signed_out(provider: Provider, raw: &str) -> bool {
    !is_key(provider, raw)
        && stored_document(provider, raw).is_some_and(|document| !holds_login(provider, &document))
}

/// Whether a stored Grok file has more than one sign-in.
pub(crate) fn holds_several(provider: Provider, stored: &str) -> bool {
    provider == Provider::Grok
        && stored_document(provider, stored).is_some_and(|document| {
            grok_entry(&document).is_none() && holds_login(provider, &document)
        })
}

/// Whether the document signs anyone in. A signed-out CLI can leave a file without a login.
fn holds_login(provider: Provider, document: &Value) -> bool {
    fn any_text(value: &Value) -> bool {
        match value {
            Value::String(text) => !text.is_empty(),
            Value::Array(items) => items.iter().any(any_text),
            Value::Object(entries) => entries.iter().any(|(key, value)| {
                // The last two only say whose the tokens were.
                !matches!(
                    key.as_str(),
                    "auth_mode" | "last_refresh" | "account_id" | "id_token"
                ) && any_text(value)
            }),
            _ => false,
        }
    }
    match provider {
        // What is left besides these, such as MCP server logins, is not a Claude login.
        Provider::Claude => [
            "/claudeAiOauth/accessToken",
            "/claudeAiOauth/refreshToken",
            "/accessToken",
            "/token",
        ]
        .iter()
        .any(|pointer| text(document, pointer).is_some()),
        Provider::Agy => ["/token/access_token", "/token/refresh_token"]
            .iter()
            .any(|pointer| text(document, pointer).is_some()),
        _ => any_text(document),
    }
}

/// Grok's single sign-in, or `None` when the file holds several and so has no one owner.
fn grok_entry(document: &Value) -> Option<&Value> {
    let entries = document.as_object()?;
    if entries.get("key").is_some_and(Value::is_string) {
        return Some(document);
    }
    let mut entries = entries.values();
    let entry = entries.next()?;
    entries.next().is_none().then_some(entry)
}

/// Whether the one credential holds sign-ins of more than one owner. Two of those can share a
/// sign-in without either being the other, so neither is certainly somebody else's.
pub fn holds_several_logins(provider: &str, credential: &str) -> bool {
    let Ok(document) = serde_json::from_str::<Value>(credential) else {
        return false;
    };
    let entries = document.as_object().map_or(0, |entries| entries.len());
    match provider {
        "grok" => entries > 1 && grok_entry(&document).is_none(),
        "pi" => entries > 1,
        _ => false,
    }
}

/// Whether `stored` is an API key, a long-lived token or the like rather than a login.
pub(crate) fn is_key(provider: Provider, stored: &str) -> bool {
    if provider == Provider::Claude {
        return crate::claude::is_long_lived(stored);
    }
    let Some(document) = stored_document(provider, stored) else {
        return false;
    };
    match provider {
        Provider::Codex => codex_key(&document),
        Provider::Grok => grok_entry(&document).is_some_and(|entry| {
            text(entry, "/refresh_token").is_none()
                && text(entry, "/email").is_none()
                && text(entry, "/key").is_some_and(|key| decode_jwt_claims(key).is_none())
        }),
        _ => false,
    }
}

/// Codex has no sign-in but something else to work with, such as an API key.
fn codex_key(document: &Value) -> bool {
    let signed_in = ["/tokens/access_token", "/tokens/refresh_token"]
        .iter()
        .any(|pointer| text(document, pointer).is_some());
    let mut rest = document.clone();
    if let Some(rest) = rest.as_object_mut() {
        rest.remove("tokens");
    }
    !signed_in && holds_login(Provider::Codex, &rest)
}

/// Whether each sign-in in the Grok file `stored` may also be in `live`.
fn grok_keeps_all(live: &Value, stored: &Value) -> bool {
    let entries = |document: &Value| -> Vec<Value> {
        match (grok_entry(document), document.as_object()) {
            (Some(entry), _) => vec![entry.clone()],
            (None, Some(entries)) => entries.values().cloned().collect(),
            (None, None) => Vec::new(),
        }
    };
    let live = entries(live);
    entries(stored).iter().all(|stored| {
        live.iter()
            .any(|live| compatible(live, stored, "/email") && grok_same_place(live, stored))
    })
}

/// Whether two Grok logins may be of the same person in the same team.
fn grok_same_place(a: &Value, b: &Value) -> bool {
    let team = |entry: &Value| {
        text(entry, "/team_id").map(String::from).or_else(|| {
            let claims = decode_jwt_claims(text(entry, "/key")?)?;
            text(&claims, "/team_id").map(String::from)
        })
    };
    let same_team = !matches!((team(a), team(b)), (Some(a), Some(b)) if a != b);
    same_team
        && ["/user_id", "/principal_id", "/organization_id"]
            .iter()
            .all(|pointer| compatible(a, b, pointer))
}

/// The secret that stays the same while the CLI only renews its access token.
fn login_key(provider: Provider, document: &Value) -> Option<&str> {
    match provider {
        Provider::Claude => text(document, "/claudeAiOauth/refreshToken"),
        Provider::Codex => {
            text(document, "/tokens/refresh_token").or_else(|| text(document, "/OPENAI_API_KEY"))
        }
        Provider::Grok => text(grok_entry(document)?, "/refresh_token"),
        Provider::Agy => text(document, "/token/refresh_token"),
        _ => None,
    }
}

fn expiry_ms(provider: Provider, document: &Value) -> Option<i64> {
    match provider {
        Provider::Claude => crate::claude::claude_expires_at(&document.to_string()),
        Provider::Codex => crate::codex::codex_access_exp_ms(&document.to_string()),
        Provider::Grok => decode_jwt_claims(text(grok_entry(document)?, "/key")?)?
            .get("exp")?
            .as_i64()?
            .checked_mul(1000),
        Provider::Agy => text(document, "/token/expiry")?
            .parse::<jiff::Timestamp>()
            .ok()
            .map(|expiry| expiry.as_millisecond()),
        _ => None,
    }
}

fn same_email(a: Option<&str>, b: Option<&str>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a.eq_ignore_ascii_case(b))
}

/// Neither side contradicts the other about `pointer`.
fn compatible(a: &Value, b: &Value, pointer: &str) -> bool {
    match (text(a, pointer), text(b, pointer)) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// How a login relates to the one an account has stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relation {
    /// The same login, or another one of the same person in the same place.
    Same,
    /// The same email in another workspace, organization or team, or another kind of credential.
    OtherWorkspace,
    /// Another email.
    OtherPerson,
    /// Whose the stored login is can be told, but not whose the new one is.
    NotTold,
    Unknown,
}

/// For Claude, whose credential does not name its owner, this tells only the same login.
pub(crate) fn relation(provider: Provider, live: &str, stored: &str) -> Relation {
    let documents = (
        serde_json::from_str::<Value>(live).ok(),
        stored_document(provider, stored),
    );
    let (Some(mut live), Some(stored)) = documents else {
        return Relation::Unknown;
    };
    if provider == Provider::Claude {
        crate::claude::keep_account_part(&mut live);
    }
    if !holds_login(provider, &stored) {
        return Relation::Same; // nothing to lose
    }
    let key = login_key(provider, &live);
    if live == stored || (key.is_some() && key == login_key(provider, &stored)) {
        return Relation::Same;
    }
    let candidate = Candidate {
        name: String::new(),
        secret: String::new(),
        owner: None,
    };
    if same_owner(provider, &live, None, &candidate, &stored) {
        return Relation::Same;
    }
    let differ = |a: Option<&str>, b: Option<&str>| a.is_some() && b.is_some() && !same_email(a, b);
    match provider {
        Provider::Codex => {
            let email = |document: &Value| crate::codex::extract_codex_email(&document.to_string());
            let workspaces = (
                crate::codex::codex_account_id(&live),
                crate::codex::codex_account_id(&stored),
            );
            let (live_email, stored_email) = (email(&live), email(&stored));
            if codex_key(&live) != codex_key(&stored) {
                Relation::OtherWorkspace
            } else if differ(live_email.as_deref(), stored_email.as_deref()) {
                Relation::OtherPerson
            } else {
                match workspaces {
                    (Some(live), Some(stored)) if live != stored => Relation::OtherWorkspace,
                    (None, None) if live_email.is_some() && stored_email.is_some() => {
                        Relation::Same
                    }
                    _ => Relation::Unknown,
                }
            }
        }
        Provider::Grok => match (grok_entry(&live), grok_entry(&stored)) {
            (Some(live), Some(stored)) => {
                if differ(text(live, "/email"), text(stored, "/email")) {
                    Relation::OtherPerson
                } else if !grok_same_place(live, stored) {
                    Relation::OtherWorkspace
                } else {
                    Relation::Unknown
                }
            }
            _ if !grok_keeps_all(&live, &stored) => Relation::OtherWorkspace,
            _ => Relation::Unknown,
        },
        _ => Relation::Unknown,
    }
}

fn same_owner(
    provider: Provider,
    native: &Value,
    looked_up: Option<&Owner>,
    candidate: &Candidate,
    stored: &Value,
) -> bool {
    match provider {
        // A long-lived token is a different kind of credential and is not replaced by a login.
        Provider::Claude => {
            stored.get("claudeAiOauth").is_some()
                && matches!((looked_up, &candidate.owner), (Some(a), Some(b)) if a.is(b))
        }
        // Workspaces share an address, so the workspace has to match as well.
        Provider::Codex => {
            let email = |document: &Value| crate::codex::extract_codex_email(&document.to_string());
            same_email(email(native).as_deref(), email(stored).as_deref())
                && crate::codex::codex_account_id(native)
                    .is_some_and(|id| crate::codex::codex_account_id(stored) == Some(id))
        }
        Provider::Grok => match (grok_entry(native), grok_entry(stored)) {
            (Some(native), Some(stored)) => {
                same_email(text(native, "/email"), text(stored, "/email"))
                    && grok_same_place(native, stored)
            }
            _ => false,
        },
        Provider::Agy => same_email(
            text(native, "/id_token_email"),
            text(stored, "/id_token_email"),
        ),
        Provider::Pi => pi_same_owner(native, stored),
        _ => false,
    }
}

/// Every vendor login in the one document has to be the same person's.
fn pi_same_owner(native: &Value, stored: &Value) -> bool {
    // An OpenAI login carries its address in the access token only.
    let email = |entry: &Value| {
        text(entry, "/email").map(String::from).or_else(|| {
            let claims = decode_jwt_claims(text(entry, "/access")?)?;
            Some(
                claims["https://api.openai.com/profile"]["email"]
                    .as_str()?
                    .to_string(),
            )
        })
    };
    let (Some(native), Some(stored)) = (native.as_object(), stored.as_object()) else {
        return false;
    };
    native.len() == stored.len()
        && native.iter().all(|(vendor, entry)| {
            stored.get(vendor).is_some_and(|stored| {
                stored == entry
                    || (text(entry, "/refresh").is_some()
                        && text(entry, "/refresh") == text(stored, "/refresh"))
                    || (same_email(email(entry).as_deref(), email(stored).as_deref())
                        && compatible(entry, stored, "/accountId"))
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use serde_json::json;

    fn jwt(claims: Value) -> String {
        let body = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        format!("e30.{body}.sig")
    }

    fn codex(email: &str, workspace: &str, refresh: &str, exp: i64) -> String {
        json!({"tokens": {
            "id_token": jwt(json!({"email": email})),
            "access_token": jwt(json!({"exp": exp})),
            "refresh_token": refresh,
            "account_id": workspace,
        }})
        .to_string()
    }

    fn claude(refresh: &str, plan: &str, exp: i64) -> String {
        json!({"claudeAiOauth": {"accessToken": format!("a-{refresh}"), "refreshToken": refresh,
            "subscriptionType": plan, "expiresAt": exp}})
        .to_string()
    }

    fn owner(email: &str, organization: &str) -> Owner {
        Owner {
            email: email.into(),
            organization: organization.into(),
        }
    }

    fn account(name: &str, owner: Option<Owner>, secret: String) -> Candidate {
        Candidate {
            name: name.into(),
            owner,
            secret,
        }
    }

    fn save(name: &str) -> Verdict {
        Verdict::SaveTo(name.into())
    }

    #[test]
    fn a_renewed_codex_login_goes_to_its_own_account() {
        let stored = [
            account("a", None, codex("a@example.com", "w1", "r1", 100)),
            account("b", None, codex("b@example.com", "w1", "r2", 100)),
        ];
        let decide = |native: String| decide(Provider::Codex, &native, None, &stored);
        assert_eq!(decide(codex("A@example.com", "w1", "r9", 200)), save("a"));
        // The stored copy is the newer one, or the very same.
        assert_eq!(
            decide(codex("a@example.com", "w1", "r0", 50)),
            Verdict::Safe
        );
        assert_eq!(decide(stored[1].secret.clone()), Verdict::Safe);
        // Same person in another workspace, and somebody not stored at all.
        for (email, workspace) in [("a@example.com", "w2"), ("c@example.com", "w1")] {
            assert_eq!(
                decide(codex(email, workspace, "r9", 200)),
                Verdict::Unknown(NO_OWNER)
            );
        }
    }

    #[test]
    fn an_api_key_names_nobody() {
        let key = |key: &str| json!({"OPENAI_API_KEY": key}).to_string();
        let stored = [account("a", None, key("one"))];
        assert_eq!(
            decide(Provider::Codex, &key("one"), None, &stored),
            Verdict::Safe
        );
        assert_eq!(
            decide(Provider::Codex, &key("two"), None, &stored),
            Verdict::Unknown(NO_OWNER)
        );
    }

    #[test]
    fn mcp_logins_do_not_make_it_another_claude_login() {
        let stored =
            r#"{"claudeAiOauth":{"accessToken":"a"},"mcpOAuth":{"s":{"accessToken":"1"}}}"#;
        let live = r#"{"claudeAiOauth":{"accessToken":"a"},"mcpOAuth":{"s":{"accessToken":"2"}}}"#;
        assert_eq!(relation(Provider::Claude, live, stored), Relation::Same);
        let stored = [account("a", None, stored.to_string())];
        assert_eq!(decide(Provider::Claude, live, None, &stored), Verdict::Safe);
    }

    #[test]
    fn a_claude_login_needs_its_reported_owner() {
        let ours = owner("a@example.com", "org1");
        let stored = [
            account("a", Some(ours.clone()), claude("r1", "max", 100)),
            account(
                "token",
                Some(owner("b@example.com", "org1")),
                json!({"type": "claude-code-oauth-token", "token": "t"}).to_string(),
            ),
        ];
        // A plan change does not make it someone else's.
        let native = claude("r9", "team", 200);
        let decide = |native: &str, owner: Option<Owner>| {
            decide(Provider::Claude, native, owner.as_ref(), &stored)
        };
        assert!(needs_lookup(Provider::Claude, &native, &stored));
        assert_eq!(decide(&native, Some(ours.clone())), save("a"));
        assert_eq!(decide(&claude("r0", "max", 50), Some(ours)), Verdict::Safe);
        // Unknown, the same person in another organization, and a login for a token account.
        for owner in [
            None,
            Some(owner("a@example.com", "org2")),
            Some(owner("b@example.com", "org1")),
        ] {
            assert_eq!(decide(&native, owner), Verdict::Unknown(NO_OWNER));
        }
        // The refresh token alone identifies the login.
        let renewed = claude("r1", "max", 200);
        assert!(!needs_lookup(Provider::Claude, &renewed, &stored));
        assert_eq!(decide(&renewed, None), save("a"));
    }

    #[test]
    fn an_owner_that_was_not_reported_for_the_stored_login_proves_nothing() {
        let stored = [account("a", None, claude("r1", "max", 100))];
        assert_eq!(
            decide(
                Provider::Claude,
                &claude("r9", "max", 200),
                Some(&owner("a@example.com", "org1")),
                &stored
            ),
            Verdict::Unknown(NO_OWNER)
        );
    }

    #[test]
    fn two_possible_owners_are_not_guessed_between() {
        let owner = owner("a@example.com", "org1");
        let stored = ["a", "b"].map(|name| {
            account(
                name,
                Some(owner.clone()),
                claude(&format!("r-{name}"), "max", 100),
            )
        });
        assert_eq!(
            decide(
                Provider::Claude,
                &claude("r9", "max", 200),
                Some(&owner),
                &stored
            ),
            Verdict::Unknown("it matches more than one stored account")
        );
    }

    #[test]
    fn a_grok_login_is_compared_in_the_shape_it_is_written() {
        let entry = |refresh: &str, exp: i64| {
            json!({"key": jwt(json!({"exp": exp})), "refresh_token": refresh,
                "email": "a@example.com"})
        };
        let stored = [account("a", None, entry("r1", 100).to_string())];
        let decide = |native: Value| decide(Provider::Grok, &native.to_string(), None, &stored);
        assert_eq!(decide(json!({"aas": entry("r1", 100)})), Verdict::Safe);
        assert_eq!(decide(json!({"aas": entry("r9", 200)})), save("a"));
        // The file holds another sign-in too, which saving under one account would misfile.
        assert_eq!(
            decide(json!({"aas": entry("r9", 200), "other": {"key": "k"}})),
            Verdict::Unknown(NO_OWNER)
        );
    }

    #[test]
    fn agy_and_pi_logins_are_matched_by_what_they_carry() {
        let agy = |email: &str, refresh: &str, expiry: &str| {
            json!({"token": {"access_token": expiry, "refresh_token": refresh, "expiry": expiry},
                "id_token_email": email})
            .to_string()
        };
        let old = "2026-01-01T09:00:00+09:00";
        let new = "2026-01-01T01:00:00Z";
        let stored = [account("a", None, agy("a@example.com", "r1", old))];
        let with = |native: String| decide(Provider::Agy, &native, None, &stored);
        assert_eq!(with(agy("a@example.com", "r9", new)), save("a"));
        assert_eq!(
            with(agy("b@example.com", "r9", new)),
            Verdict::Unknown(NO_OWNER)
        );

        let pi = |refresh: &str, access: &str, expires: i64| {
            json!({"anthropic": {"refresh": refresh, "access": access, "expires": expires}})
                .to_string()
        };
        let stored = [account("a", None, pi("r1", "x", 100))];
        let with = |native: String| decide(Provider::Pi, &native, None, &stored);
        assert_eq!(with(pi("r1", "y", 200)), save("a"));
        assert_eq!(with(pi("r9", "y", 200)), Verdict::Unknown(NO_OWNER));

        let openai = |refresh: &str, expires: i64| {
            json!({"refresh": refresh, "expires": expires, "accountId": "w1", "access":
                jwt(json!({"https://api.openai.com/profile": {"email": "a@example.com"}}))})
        };
        let pair = |first: Value, second: Value| json!({"one": first, "two": second}).to_string();
        let stored = [account(
            "a",
            None,
            pair(openai("r1", 100), openai("s1", 100)),
        )];
        let with = |native: String| decide(Provider::Pi, &native, None, &stored);
        assert_eq!(with(pair(openai("r2", 200), openai("s1", 100))), save("a"));
        assert_eq!(
            with(pair(openai("r0", 50), openai("s1", 100))),
            Verdict::Safe
        );
        // Each copy holds the newer login of one vendor, so neither may replace the other.
        assert!(matches!(
            with(pair(openai("r2", 200), openai("s0", 50))),
            Verdict::Unknown(_)
        ));
    }

    #[test]
    fn a_signed_out_store_has_nothing_to_lose() {
        for (provider, native) in [
            (Provider::Codex, ""),
            (Provider::Pi, "{}"),
            (
                Provider::Codex,
                r#"{"auth_mode":"chatgpt","OPENAI_API_KEY":null,"tokens":null}"#,
            ),
            (Provider::Agy, r#"{"auth_method":"consumer"}"#),
            (
                Provider::Claude,
                r#"{"claudeAiOauth":{"scopes":["s"]},"mcpOAuth":{"s":{"accessToken":"t"}}}"#,
            ),
        ] {
            assert_eq!(decide(provider, native, None, &[]), Verdict::Safe);
        }
        assert!(matches!(
            decide(Provider::Codex, "{broken", None, &[]),
            Verdict::Unknown(_)
        ));
    }
}
