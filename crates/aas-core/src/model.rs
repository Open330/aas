//! On-disk data model for `accounts.json` (`version: 1`).

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProfileType {
    System,
    Isolated,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AccountRecord {
    pub provider: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub email: Option<String>,
    pub added_at: String,
    /// Shared state categories. Absent = share all; `[]` = fully isolated; subset = those.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub share: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub profile_type: Option<ProfileType>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub meta: Option<serde_json::Value>,
    /// Kept out of automatic selection (`aas exec <provider>`, `aas candidates`): the account
    /// only runs when it is named explicitly.
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub hidden: bool,
    /// The domain of the email, where [`keep_apart`] says that it tells whose this is. Never stored.
    #[serde(skip)]
    pub of_domain: Option<String>,
}

/// Display order for accounts within a provider. Provider grouping/order is owned by the
/// provider registry; this only controls the accounts inside each group.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AccountSort {
    /// Case-insensitive account-name order. This is the stable default for every UI.
    #[default]
    Name,
    /// Oldest account first, using the persisted ISO-8601 `addedAt` value.
    Added,
    /// Preserve the account array order from `accounts.json`.
    Stored,
}

/// Sort one provider's accounts without changing the persisted store.
pub fn sort_accounts(accounts: &mut [AccountRecord], order: AccountSort) {
    match order {
        AccountSort::Name => accounts.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.added_at.cmp(&b.added_at))
        }),
        AccountSort::Added => accounts.sort_by(|a, b| {
            a.added_at
                .cmp(&b.added_at)
                .then_with(|| {
                    a.name
                        .to_ascii_lowercase()
                        .cmp(&b.name.to_ascii_lowercase())
                })
                .then_with(|| a.name.cmp(&b.name))
        }),
        AccountSort::Stored => {}
    }
}

impl AccountRecord {
    /// Per-account provider endpoint. Third-party providers run several independent platforms
    /// (Kimi: `api.moonshot.ai` token billing, `api.kimi.com/coding` subscription, `api.moonshot.cn`
    /// for mainland China) whose API keys are NOT interchangeable — using a key against the wrong
    /// one returns 401. The endpoint a key belongs to is therefore part of the account, not a
    /// global constant.
    pub fn endpoint(&self) -> Option<&str> {
        self.meta
            .as_ref()?
            .get("endpoint")?
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    /// Record (or clear) this account's endpoint without disturbing the rest of `meta`.
    pub fn set_endpoint(&mut self, endpoint: Option<&str>) {
        let endpoint = endpoint.map(str::trim).filter(|value| !value.is_empty());
        match (endpoint, self.meta.as_mut().and_then(|m| m.as_object_mut())) {
            (Some(value), Some(meta)) => {
                meta.insert("endpoint".into(), serde_json::Value::String(value.into()));
            }
            (Some(value), None) => {
                self.meta = Some(serde_json::json!({ "endpoint": value }));
            }
            (None, Some(meta)) => {
                meta.remove("endpoint");
                if meta.is_empty() {
                    self.meta = None;
                }
            }
            (None, None) => {}
        }
    }

    /// Whose account it is: what the person has said, or else the domain of its email.
    pub fn owner(&self) -> Option<&str> {
        self.said_owner().or(self.of_domain.as_deref())
    }

    /// Whose account it is, if the person has said so (`aas owner`): a company, a client.
    pub fn said_owner(&self) -> Option<&str> {
        self.meta.as_ref()?.get("owner")?.as_str()
    }

    pub fn set_owner(&mut self, owner: Option<&str>) {
        if let Some(owner) = owner {
            let meta = self.meta.get_or_insert_with(|| serde_json::json!({}));
            if let Some(meta) = meta.as_object_mut() {
                meta.insert("owner".into(), serde_json::json!(owner));
            }
        } else if let Some(meta) = self.meta.as_mut().and_then(|m| m.as_object_mut()) {
            meta.remove("owner");
            if meta.is_empty() {
                self.meta = None;
            }
        }
    }

    /// Those without an owner belong together, as all accounts do as long as none has one.
    pub fn has_owner_of(&self, other: &Self) -> bool {
        same_owner(self.owner(), other.owner())
    }

    /// The Claude organization the stored login was made in. Its credential does not say, and
    /// Anthropic tells only while it is valid.
    pub fn organization(&self) -> Option<&str> {
        self.meta.as_ref()?.get("organization")?.as_str()
    }

    /// `None` is written down as well: a missing entry would leave the earlier one in place when
    /// this record is stored over it. `in_profile` is what [`profile_organization`] says now, which
    /// tells later whether Claude has signed in there since.
    pub fn set_organization(&mut self, organization: Option<&str>, in_profile: Option<&str>) {
        let meta = self.meta.get_or_insert_with(|| serde_json::json!({}));
        if let Some(meta) = meta.as_object_mut() {
            meta.insert("organization".into(), serde_json::json!(organization));
            meta.insert("profileOrganization".into(), serde_json::json!(in_profile));
        }
    }

    /// The login is someone else's from now on.
    pub fn clear_organization(&mut self) {
        if let Some(noted) = self.meta.as_mut().and_then(|m| m.get_mut("organization")) {
            *noted = serde_json::Value::Null;
        }
    }

    /// Leave out what is noted, so that storing this record keeps what the account has.
    pub fn omit_organization(&mut self) {
        if let Some(meta) = self.meta.as_mut().and_then(|m| m.as_object_mut()) {
            meta.remove("organization");
            meta.remove("profileOrganization");
            if meta.is_empty() {
                self.meta = None;
            }
        }
    }

    /// The Claude organization the stored login is of, as far as this computer knows. A `/login`
    /// inside `aas exec` changes the login without aas, so a profile that says something else than
    /// when the note was made is right.
    pub fn known_organization(&self) -> Option<String> {
        let in_profile = profile_organization(&self.name);
        let current = in_profile.filter(|(email, _)| match (email, &self.email) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            _ => true,
        });
        let meta = self.meta.as_ref();
        let noted = meta.is_some_and(|meta| meta.get("organization").is_some());
        let seen = meta.and_then(|meta| meta.get("profileOrganization")?.as_str());
        match current {
            Some((_, current)) if !noted || seen != Some(&current) => Some(current),
            _ => self.organization().map(String::from),
        }
    }

    pub fn new(provider: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            name: name.into(),
            label: None,
            email: None,
            added_at: now_iso(),
            share: None,
            profile_type: None,
            meta: None,
            hidden: false,
            of_domain: None,
        }
    }
}

/// The email and organization Claude wrote down in the profile of the Claude account `name`.
pub fn profile_organization(name: &str) -> Option<(Option<String>, String)> {
    let path = crate::naming::profile_home("claude", name).join(".claude.json");
    // A link leads to another installation's login.
    if !std::fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    claude_config_organization(&std::fs::read_to_string(path).ok()?)
}

/// Mail services that anybody can have an address of. It tells nothing about whose an account is, so
/// these accounts belong together.
const PUBLIC_MAIL: &[&str] = &[
    "126.com",
    "163.com",
    "aol.com",
    "daum.net",
    "duck.com",
    "fastmail.com",
    "fastmail.fm",
    "foxmail.com",
    "gmail.com",
    "googlemail.com",
    "hanmail.net",
    "hey.com",
    "icloud.com",
    "kakao.com",
    "mac.com",
    "mail.com",
    "mail.ru",
    "me.com",
    "msn.com",
    "nate.com",
    "naver.com",
    "pm.me",
    "privaterelay.appleid.com",
    "proton.me",
    "protonmail.com",
    "qq.com",
    "rocketmail.com",
    "sina.com",
    "t-online.de",
    "tuta.com",
    "tuta.io",
    "tutanota.com",
    "users.noreply.github.com",
    "web.de",
    "ymail.com",
];
/// The same for those that have a domain in each country.
const PUBLIC_MAIL_NAMES: &[&str] = &[
    "gmx", "hotmail", "live", "outlook", "yahoo", "yandex", "zoho",
];

/// The domain of `email`, and whether it is one of its own rather than of a public mail service.
fn mail_domain(email: &str) -> Option<(String, bool)> {
    let domain = email.rsplit_once('@')?.1.trim().to_lowercase();
    if domain.is_empty() {
        return None;
    }
    let (name, ending) = domain.split_once('.').unwrap_or((&domain, ""));
    // `yahoo.co.uk`, but not `live.company.example`.
    let country = ending.split('.').all(|part| part.len() <= 3);
    let public =
        PUBLIC_MAIL.contains(&domain.as_str()) || (country && PUBLIC_MAIL_NAMES.contains(&name));
    Some((domain, !public))
}

/// Accounts with emails of different companies are not of one owner, whether that was said or not.
/// An account with an address of a public mail service, or with no known email, gets no owner.
pub fn keep_apart(accounts: &mut [AccountRecord]) {
    let domain = |account: &AccountRecord| account.email.as_deref().and_then(mail_domain);
    let groups: std::collections::HashSet<_> = accounts
        .iter()
        .filter_map(domain)
        .map(|(domain, own)| own.then_some(domain))
        .collect();
    let several = groups.len() > 1;
    for account in accounts {
        account.of_domain = domain(account)
            .filter(|(_, own)| several && *own)
            .map(|(domain, _)| domain);
    }
}

pub fn same_owner(a: Option<&str>, b: Option<&str>) -> bool {
    a.map(str::to_lowercase) == b.map(str::to_lowercase)
}

/// The email and organization in a `.claude.json`.
pub fn claude_config_organization(config: &str) -> Option<(Option<String>, String)> {
    let config: serde_json::Value = serde_json::from_str(config).ok()?;
    let text = |key: &str| {
        let text = config.get("oauthAccount")?.get(key)?.as_str()?;
        (!text.is_empty()).then(|| text.to_string())
    };
    Some((
        text("emailAddress").or_else(|| text("email")),
        text("organizationUuid")?,
    ))
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Store {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub accounts: Vec<AccountRecord>,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            version: 1,
            accounts: Vec::new(),
        }
    }
}

fn default_version() -> u32 {
    1
}

/// asx `new Date().toISOString()` → e.g. `2026-07-06T02:05:06.244Z`.
pub fn now_iso() -> String {
    format!("{:.3}", jiff::Timestamp::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_the_stored_shape() {
        let json = r#"{"version":1,"accounts":[
          {"provider":"claude","name":"alex@corp","label":"alex@corp","email":"alex@corp.example",
           "addedAt":"2026-07-06T02:02:35.648Z","profileType":"isolated"}]}"#;
        let store: Store = serde_json::from_str(json).unwrap();
        assert_eq!(store.version, 1);
        let a = &store.accounts[0];
        assert_eq!(a.name, "alex@corp");
        assert_eq!(a.profile_type, Some(ProfileType::Isolated));
        assert!(a.share.is_none());
        // re-serialize: camelCase key preserved, None fields omitted
        let out = serde_json::to_string(&store).unwrap();
        assert!(out.contains("\"profileType\":\"isolated\""));
        assert!(!out.contains("\"share\""));
        assert!(!out.contains("\"meta\""));
        // Visible accounts keep the file unchanged; hidden ones say so.
        assert!(!a.hidden);
        assert!(!out.contains("\"hidden\""));
        let mut hidden = a.clone();
        hidden.hidden = true;
        let out = serde_json::to_string(&hidden).unwrap();
        assert!(out.contains("\"hidden\":true"));
        let back: AccountRecord = serde_json::from_str(&out).unwrap();
        assert!(back.hidden);
    }

    #[test]
    fn endpoint_round_trips_through_meta_without_clobbering_it() {
        let mut record = AccountRecord::new("kimi", "work");
        assert_eq!(record.endpoint(), None);

        record.meta = Some(serde_json::json!({ "keep": "me" }));
        record.set_endpoint(Some("https://api.moonshot.ai"));
        assert_eq!(record.endpoint(), Some("https://api.moonshot.ai"));
        assert_eq!(
            record.meta.as_ref().unwrap().get("keep").unwrap(),
            &serde_json::json!("me")
        );

        record.set_endpoint(None);
        assert_eq!(record.endpoint(), None);
        assert!(record.meta.is_some(), "unrelated meta must survive");

        let mut only_endpoint = AccountRecord::new("kimi", "solo");
        only_endpoint.set_endpoint(Some("  https://api.kimi.com/coding  "));
        assert_eq!(
            only_endpoint.endpoint(),
            Some("https://api.kimi.com/coding")
        );
        only_endpoint.set_endpoint(None);
        assert!(only_endpoint.meta.is_none(), "empty meta must be dropped");

        // A blank value is not an endpoint.
        let mut blank = AccountRecord::new("kimi", "blank");
        blank.set_endpoint(Some("   "));
        assert_eq!(blank.endpoint(), None);
    }

    #[test]
    fn now_iso_has_utc_millisecond_precision() {
        let s = now_iso();
        let timestamp: jiff::Timestamp = s.parse().unwrap();
        assert_eq!(s, format!("{timestamp:.3}"));
        assert_eq!(s.len(), "2026-07-06T02:05:06.244Z".len());
    }

    #[test]
    fn emails_keep_companies_apart_and_say_nothing_else() {
        let of = |emails: &[&str]| {
            let mut accounts: Vec<_> = emails
                .iter()
                .map(|email| {
                    let mut account = AccountRecord::new("claude", *email);
                    account.email = (!email.is_empty()).then(|| email.to_string());
                    account
                })
                .collect();
            keep_apart(&mut accounts);
            let owners = accounts
                .iter()
                .map(|a| a.owner().unwrap_or("-").to_string());
            owners.collect::<Vec<_>>().join(" ")
        };
        // One company, whether other emails are known or not.
        assert_eq!(of(&["a@one.example", "b@One.example", ""]), "- - -");
        assert_eq!(
            of(&["a@one.example", "b@two.example", ""]),
            "one.example two.example -"
        );
        assert_eq!(
            of(&["a@one.example", "b@gmail.com", "c@naver.com"]),
            "one.example - -"
        );
        // Public mail services are no companies, wherever they are.
        assert_eq!(
            of(&[
                "a@gmail.com",
                "b@naver.com",
                "c@yahoo.co.uk",
                "d@outlook.kr"
            ]),
            "- - - -"
        );
        assert_eq!(
            of(&["a@live.company.example", "b@company.example"]),
            "live.company.example company.example"
        );
        // What was said goes first, and nothing of this is written down.
        let mut accounts = [
            AccountRecord::new("claude", "a"),
            AccountRecord::new("claude", "b"),
        ];
        accounts[0].email = Some("a@one.example".into());
        accounts[1].email = Some("b@two.example".into());
        accounts[0].set_owner(Some("acme"));
        keep_apart(&mut accounts);
        assert_eq!(accounts[0].owner(), Some("acme"));
        assert_eq!(accounts[1].owner(), Some("two.example"));
        let written = serde_json::to_value(&accounts[1]).unwrap();
        assert!(written.get("ofDomain").is_none() && written.get("meta").is_none());
    }

    #[test]
    fn account_sort_supports_name_added_and_stored_order() {
        let mut beta = AccountRecord::new("codex", "Beta");
        beta.added_at = "2026-02-01T00:00:00.000Z".into();
        let mut alpha = AccountRecord::new("codex", "alpha");
        alpha.added_at = "2026-03-01T00:00:00.000Z".into();
        let mut older = AccountRecord::new("codex", "zeta");
        older.added_at = "2026-01-01T00:00:00.000Z".into();

        let stored = vec![beta, alpha, older];

        let mut by_name = stored.clone();
        sort_accounts(&mut by_name, AccountSort::Name);
        assert_eq!(
            by_name.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
            ["alpha", "Beta", "zeta"]
        );

        let mut by_added = stored.clone();
        sort_accounts(&mut by_added, AccountSort::Added);
        assert_eq!(
            by_added.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
            ["zeta", "Beta", "alpha"]
        );

        let mut unchanged = stored.clone();
        sort_accounts(&mut unchanged, AccountSort::Stored);
        assert_eq!(unchanged, stored);
    }
}
