//! Shared usage fetch for CLI and UI callers.
//!
//! Successful results are cached across processes, and a per-account fetch lock coalesces a
//! terminal, BarShelf, and editor asking for the same data at once. A live rate-limit gate is
//! checked before credential refresh (Codex usage never renews credentials). Explicit long-lived Claude probe rechecks are throttled
//! to once per minute; automatic callers never bypass a live gate.

use aas_core::model::{sort_accounts, AccountSort};
use aas_core::store::AccountStore;
use aas_core::usage::Usage;
use aas_core::usage_cache::{self, Entry as CacheEntry, DEFAULT_MAX_AGE_MS};
use tokio_util::task::AbortOnDropHandle;

use crate::{
    all_providers,
    common::{acquire_lock, now_ms},
    get_adapter, Provider,
};

type PendingUsage = (
    String,
    String,
    Option<String>,
    bool,
    AbortOnDropHandle<FetchedUsage>,
);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UsageCacheMode {
    /// Reuse a successful result for ten minutes.
    #[default]
    PreferCache,
    /// Request live data, while still honoring rate-limit gates and coalescing simultaneous calls.
    Refresh,
}

/// One account's usage plus the bits a UI needs to group and mark it.
#[derive(Debug)]
pub struct AccountUsage {
    pub provider: String,
    pub name: String,
    pub email: Option<String>,
    /// The aas-tracked active account for this provider.
    pub active: bool,
    pub usage: Usage,
    /// True when `usage` came from the shared last-known-good cache.
    pub cached: bool,
    /// Epoch milliseconds of the successful provider response, when available.
    pub fetched_at_ms: Option<i64>,
    /// `usage` is an older snapshot served in place of a slow live read (see
    /// [`Provider::slow_usage`]). The caller should refresh it without waiting, for example with a
    /// background `aas usage <account> --fresh`.
    pub stale: bool,
}

struct FetchedUsage {
    usage: Usage,
    cached: bool,
    fetched_at_ms: Option<i64>,
    stale: bool,
}

/// How old a snapshot of a slow provider may be and still be shown while it refreshes. Quota
/// windows run for hours, so a day-old reading still says roughly where an account stands.
pub const STALE_MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;

fn cache_key(provider: Provider, account: &str) -> String {
    format!("{}/{account}", provider.id())
}

fn backoff_message(until_ms: i64) -> String {
    let seconds = ((until_ms - now_ms()) / 1000).max(0);
    format!("Usage refresh deferred after HTTP 429; retry in {seconds}s (stored backoff, not a live check).")
}

fn from_cache(mut entry: CacheEntry, error: Option<String>) -> FetchedUsage {
    if let Some(error) = error {
        entry.usage.error = Some(error);
        entry
            .usage
            .notes
            .push("showing the last successful usage snapshot".into());
    }
    FetchedUsage {
        usage: entry.usage,
        cached: true,
        fetched_at_ms: Some(entry.fetched_at_ms),
        stale: false,
    }
}

/// Serve an expired snapshot instead of waiting on a slow live read, flagged for a refresh.
fn stale_from_cache(entry: CacheEntry, now_ms: i64) -> FetchedUsage {
    let minutes = (now_ms - entry.fetched_at_ms).max(0) / 60_000;
    let mut fetched = from_cache(entry, None);
    fetched.usage.notes.push(format!(
        "as of {minutes}m ago; refreshing in the background"
    ));
    fetched.stale = true;
    fetched
}

fn failure_with_cache(key: &str, headline: &str, error: String) -> FetchedUsage {
    usage_cache::get(key)
        .map(|entry| from_cache(entry, Some(error.clone())))
        .unwrap_or_else(|| FetchedUsage {
            usage: Usage::error(headline, error),
            cached: false,
            fetched_at_ms: None,
            stale: false,
        })
}

fn deferred_from_cache(mut entry: CacheEntry, message: String) -> FetchedUsage {
    entry.usage.notes.push(message);
    entry
        .usage
        .notes
        .push("showing the last successful usage snapshot".into());
    from_cache(entry, None)
}

fn deferred_usage(key: &str, provider: &str, until: i64) -> FetchedUsage {
    let message = backoff_message(until);
    match usage_cache::get(key).filter(|entry| !entry.usage.meters.is_empty()) {
        Some(entry) => deferred_from_cache(entry, message),
        None => failure_with_cache(key, provider, message),
    }
}

fn can_recheck_probe(provider: Provider, account: &str, mode: UsageCacheMode, key: &str) -> bool {
    mode == UsageCacheMode::Refresh
        && provider == Provider::Claude
        && aas_core::backoff::ready_for_recheck(key)
        && aas_core::secure_store::get_secret("claude", account)
            .is_some_and(|raw| crate::claude::is_long_lived(&raw))
}

fn permits_stale_fallback(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    ![
        "http 401",
        "http 403",
        "no stored credential",
        "re-login required",
        "access token expired",
        // agy, signed out: "Please sign in to view account usage."
        "please sign in",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn usage_failure(key: &str, usage: Usage, requested_at_ms: i64) -> FetchedUsage {
    let error = usage.error.clone().unwrap_or_default();
    usage_cache::get(key)
        .filter(|entry| entry.fetched_at_ms < requested_at_ms && permits_stale_fallback(&error))
        .map(|entry| from_cache(entry, Some(error)))
        .unwrap_or(FetchedUsage {
            usage,
            cached: false,
            fetched_at_ms: None,
            stale: false,
        })
}

fn cached_failure(
    provider: Provider,
    account: &str,
    mode: UsageCacheMode,
    requested_at_ms: i64,
) -> Option<FetchedUsage> {
    let key = cache_key(provider, account);
    let entry = usage_cache::get_failure(&key)?;
    if mode == UsageCacheMode::Refresh && entry.observed_at_ms < requested_at_ms {
        return None;
    }
    let raw = aas_core::secure_store::get_secret(provider.id(), account);
    let fingerprint = usage_cache::credential_fingerprint(raw.as_deref());
    if !entry.is_fresh(now_ms(), &fingerprint) {
        return None;
    }
    let remaining =
        ((entry.observed_at_ms + usage_cache::FAILURE_MAX_AGE_MS - now_ms()) / 1000).max(0);
    let mut fetched = usage_failure(&key, entry.usage, requested_at_ms);
    fetched.cached = true;
    fetched.usage.notes.push(format!(
        "cached failure; retry in {remaining}s, or use --fresh"
    ));
    Some(fetched)
}

async fn fetch_account(provider: Provider, account: &str, mode: UsageCacheMode) -> FetchedUsage {
    let key = cache_key(provider, account);
    let requested_at_ms = now_ms();

    if let Some(failed) = cached_failure(provider, account, mode, requested_at_ms) {
        return failed;
    }

    if mode == UsageCacheMode::PreferCache {
        if let Some(entry) = usage_cache::get(&key) {
            if entry.is_fresh(requested_at_ms, DEFAULT_MAX_AGE_MS) {
                return from_cache(entry, None);
            }
            if provider.slow_usage() && entry.is_fresh(requested_at_ms, STALE_MAX_AGE_MS) {
                return stale_from_cache(entry, requested_at_ms);
            }
        }
    }

    // Automatic refresh honors the gate. An explicit long-lived probe may recheck once
    // per minute, since an inference cooldown is not proof that quota headers are unavailable.
    if let Some(until) = aas_core::backoff::rate_limited_until(&key) {
        if !can_recheck_probe(provider, account, mode, &key) {
            return deferred_usage(&key, provider.id(), until);
        }
    }

    let _fetch_lock = match acquire_lock("usage", &key).await {
        Ok(lock) => lock,
        Err(error) => {
            return failure_with_cache(
                &key,
                provider.id(),
                format!("could not acquire usage lock: {error}"),
            )
        }
    };

    if let Some(failed) = cached_failure(provider, account, mode, requested_at_ms) {
        return failed;
    }

    // Another process may have completed while this caller waited. Even `--fresh` callers reuse
    // a result newer than their own start time, coalescing simultaneous manual refreshes.
    if let Some(entry) = usage_cache::get(&key) {
        if entry.fetched_at_ms >= requested_at_ms
            || (mode == UsageCacheMode::PreferCache && entry.is_fresh(now_ms(), DEFAULT_MAX_AGE_MS))
        {
            return from_cache(entry, None);
        }
    }

    let mut recheck_probe = false;
    if let Some(until) = aas_core::backoff::rate_limited_until(&key) {
        if can_recheck_probe(provider, account, mode, &key) {
            // Serialize the recheck across CLI/UI processes. Record a minimum gate before
            // sending, so network failures cannot cause an unbounded manual retry loop.
            aas_core::backoff::record_rate_limit(&key, until.saturating_sub(now_ms()));
            recheck_probe = true;
        } else {
            return deferred_usage(&key, provider.id(), until);
        }
    }

    // Usage must not run Codex's installation-wide doctor or rotate its authentication.
    // Its adapter reports expired credentials locally and performs at most one HTTP request.
    let refresh_outcome = if provider == Provider::Codex {
        None
    } else {
        provider.refresh_if_expired(account).await
    };
    let refresh_failure = refresh_outcome
        .filter(|outcome| !outcome.ok)
        .map(|outcome| {
            format!(
                "credential refresh failed: {}{}",
                outcome.message,
                if outcome.needs_relogin {
                    "; re-login required"
                } else {
                    ""
                }
            )
        });

    let raw = aas_core::secure_store::get_secret(provider.id(), account);
    let fingerprint = usage_cache::credential_fingerprint(raw.as_deref());
    let mut usage = if recheck_probe {
        crate::claude::usage_recheck(account).await
    } else {
        provider.usage(account).await
    };
    let fetched_at_ms = now_ms();
    if usage.error.is_none() {
        let _ = usage_cache::put(
            &key,
            CacheEntry {
                fetched_at_ms,
                usage: usage.clone(),
            },
        );
    }

    if let Some(refresh_failure) = refresh_failure {
        if let Some(provider_error) = usage.error.take() {
            usage.error = Some(format!("{refresh_failure}; {provider_error}"));
        } else {
            usage.notes.push(refresh_failure);
        }
    }

    if let Some(error) = usage.error.clone() {
        if !permits_stale_fallback(&error) {
            usage_cache::clear(&key);
        }
        let _ = usage_cache::put_failure(
            &key,
            usage_cache::FailureEntry {
                observed_at_ms: fetched_at_ms,
                credential_fingerprint: fingerprint,
                usage: usage.clone(),
            },
        );
        return usage_failure(&key, usage, requested_at_ms);
    }

    FetchedUsage {
        usage,
        cached: false,
        fetched_at_ms: Some(fetched_at_ms),
        stale: false,
    }
}

/// Resolve `filter` (a provider id, an account name, or `None` for everything) to the
/// providers to scan and an optional single-account restriction.
pub fn resolve_scope(
    store: &AccountStore,
    filter: Option<&str>,
) -> anyhow::Result<(Vec<Provider>, Option<String>)> {
    match filter {
        Some(value) => {
            if let Some(adapter) = get_adapter(value) {
                Ok((vec![adapter], None))
            } else if let Some(account) = store.get_by_name(value)? {
                match get_adapter(&account.provider) {
                    Some(adapter) => Ok((vec![adapter], Some(value.to_string()))),
                    None => anyhow::bail!("Unknown provider or name: {value}"),
                }
            } else {
                anyhow::bail!("Unknown provider or name: {value}")
            }
        }
        None => Ok((all_providers().to_vec(), None)),
    }
}

pub async fn snapshot(
    store: &AccountStore,
    filter: Option<&str>,
) -> anyhow::Result<Vec<AccountUsage>> {
    snapshot_sorted(store, filter, AccountSort::Name).await
}

pub async fn snapshot_sorted(
    store: &AccountStore,
    filter: Option<&str>,
    sort: AccountSort,
) -> anyhow::Result<Vec<AccountUsage>> {
    snapshot_sorted_with_cache(store, filter, sort, UsageCacheMode::PreferCache).await
}

pub async fn snapshot_sorted_with_cache(
    store: &AccountStore,
    filter: Option<&str>,
    sort: AccountSort,
    cache_mode: UsageCacheMode,
) -> anyhow::Result<Vec<AccountUsage>> {
    let (providers, single_name) = resolve_scope(store, filter)?;
    let mut pending: Vec<PendingUsage> = Vec::new();

    for provider in providers {
        let active = store.get_active(provider.id())?;
        let mut accounts: Vec<_> = store
            .list(Some(provider.id()))?
            .into_iter()
            .filter(|account| {
                single_name
                    .as_ref()
                    .is_none_or(|name| &account.name == name)
            })
            .collect();
        sort_accounts(&mut accounts, sort);
        for account in accounts {
            let is_active = active.as_deref() == Some(account.name.as_str());
            let task_name = account.name.clone();
            // The auto-picker can drop this snapshot on timeout. Cancel its pending fetches
            // when their handles are dropped, including the one currently being awaited.
            let handle = AbortOnDropHandle::new(tokio::spawn(async move {
                fetch_account(provider, &task_name, cache_mode).await
            }));
            pending.push((
                provider.id().to_string(),
                account.name,
                account.email,
                is_active,
                handle,
            ));
        }
    }

    let mut output = Vec::with_capacity(pending.len());
    for (provider, name, email, active, handle) in pending {
        let fetched = handle.await.unwrap_or_else(|_| FetchedUsage {
            usage: Usage::error("", "usage fetch task failed"),
            cached: false,
            fetched_at_ms: None,
            stale: false,
        });
        output.push(AccountUsage {
            provider,
            name,
            email,
            active,
            usage: fetched.usage,
            cached: fetched.cached,
            fetched_at_ms: fetched.fetched_at_ms,
            stale: fetched.stale,
        });
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_failure_keeps_meters_and_surfaces_error() {
        let entry = CacheEntry {
            fetched_at_ms: 42,
            usage: Usage {
                headline: "plan=max".into(),
                meters: vec![aas_core::usage::Meter::new("5h", 12.0, None)],
                ..Default::default()
            },
        };
        let fetched = from_cache(entry, Some("rate limited".into()));
        assert!(fetched.cached);
        assert_eq!(fetched.usage.meters.len(), 1);
        assert_eq!(fetched.usage.error.as_deref(), Some("rate limited"));
        assert!(fetched.usage.notes[0].contains("last successful"));
    }

    #[test]
    fn deferred_refresh_keeps_quota_without_claiming_a_live_failure() {
        let fetched = deferred_from_cache(
            CacheEntry {
                fetched_at_ms: 42,
                usage: Usage {
                    meters: vec![aas_core::usage::Meter::new("5h", 100.0, None)],
                    ..Default::default()
                },
            },
            backoff_message(now_ms() + 60_000),
        );
        assert!(fetched.cached);
        assert_eq!(fetched.fetched_at_ms, Some(42));
        assert_eq!(fetched.usage.meters[0].used_pct, 100.0);
        assert!(fetched.usage.error.is_none());
        assert!(fetched.usage.notes[0].contains("not a live check"));
    }

    #[test]
    fn a_slow_providers_expired_snapshot_is_served_and_flagged_for_refresh() {
        let now = now_ms();
        let fetched = stale_from_cache(
            CacheEntry {
                fetched_at_ms: now - 25 * 60_000,
                usage: Usage {
                    meters: vec![aas_core::usage::Meter::new("7d", 36.0, None)],
                    ..Default::default()
                },
            },
            now,
        );
        assert!(fetched.cached);
        assert!(fetched.stale);
        assert_eq!(fetched.usage.meters[0].used_pct, 36.0);
        assert!(fetched.usage.error.is_none());
        assert_eq!(
            fetched.usage.notes,
            ["as of 25m ago; refreshing in the background"]
        );
        // Only agy is slow enough to be answered from an expired snapshot.
        assert!(Provider::Agy.slow_usage());
        assert!(!Provider::Claude.slow_usage() && !Provider::Codex.slow_usage());
    }

    #[test]
    fn auth_failures_never_fall_back_to_stale_usage() {
        assert!(!permits_stale_fallback("token invalid (HTTP 401)"));
        assert!(!permits_stale_fallback(
            "credential refresh failed; re-login required"
        ));
        assert!(!permits_stale_fallback(
            "Please sign in to view account usage."
        ));
        assert!(permits_stale_fallback("network error"));
        assert!(permits_stale_fallback("rate limited (HTTP 429)"));
    }
}
