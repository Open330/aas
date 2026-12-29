//! Shared usage fetch for CLI and UI callers.
//!
//! Successful results are cached across processes, and a per-account fetch lock coalesces a
//! terminal, BarShelf, and editor asking for the same data at once. A live rate-limit gate is
//! checked before credential refresh (Codex usage never renews credentials). Only a long-lived
//! Claude probe looks past a live gate: once a minute with `--fresh`, once an hour otherwise.

use aas_core::backoff::{AUTOMATIC_RECHECK_MS, EXPLICIT_RECHECK_MS};
use aas_core::model::{sort_accounts, AccountSort};
use aas_core::store::AccountStore;
use aas_core::usage::{format_measured_at, retry_wait, Usage};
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
    /// Reuse a successful result for ten minutes, or until a window it measured is reset.
    #[default]
    PreferCache,
    /// Request live data, while still honoring rate-limit gates and coalescing simultaneous calls.
    Refresh,
}

/// One account's usage plus the bits a UI needs to group and mark it.
#[derive(Clone, Debug)]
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
    /// The meters are an older reading that could not be replaced, not where the account stands
    /// now. Quota can come back before its reset (a provider resets it early, or another machine
    /// already read a lower number), so such a reading must not be presented as settled. Decided
    /// when the reading was chosen, so a slow neighbour cannot age one that was served as fresh.
    pub uncertain: bool,
}

struct FetchedUsage {
    usage: Usage,
    cached: bool,
    fetched_at_ms: Option<i64>,
    stale: bool,
    uncertain: bool,
}

/// How old a snapshot of a slow provider may be and still be shown while it refreshes. Quota
/// windows run for hours, so a day-old reading still says roughly where an account stands.
pub const STALE_MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;

/// Below `aas exec <provider>`'s four-second limit for ranking accounts.
const AUTOMATIC_RECHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(2500);

fn cache_key(provider: Provider, account: &str) -> String {
    format!("{}/{account}", provider.id())
}

fn backoff_message(until_ms: i64) -> String {
    format!(
        "Usage refresh deferred after HTTP 429; retry in {}.",
        retry_wait(until_ms - now_ms())
    )
}

/// Older than a reading may be to pass as current. A time in the future (the clock was set back)
/// says nothing about age, so it does not pass either.
fn is_dated(fetched_at_ms: i64, now: i64) -> bool {
    !(0..=DEFAULT_MAX_AGE_MS).contains(&now.saturating_sub(fetched_at_ms))
}

/// Whether a reading can answer without asking the provider again.
fn is_current(entry: &CacheEntry, now: i64) -> bool {
    entry.is_fresh(now, DEFAULT_MAX_AGE_MS) && !entry.window_ended(now)
}

/// The note that dates a snapshot shown in place of a live reading.
fn measured_note(fetched_at_ms: i64) -> String {
    let now = now_ms();
    let changed = if is_dated(fetched_at_ms, now) {
        "; may have changed since"
    } else {
        ""
    };
    format!(
        "last measured {}{changed}",
        format_measured_at(fetched_at_ms, now)
    )
}

/// Without an `error` the entry is served as current; with one, it stands in for a failed read.
fn from_cache(mut entry: CacheEntry, error: Option<String>) -> FetchedUsage {
    let mut uncertain = false;
    if let Some(error) = error {
        uncertain = !entry.usage.meters.is_empty() && is_dated(entry.fetched_at_ms, now_ms());
        entry.usage.error = Some(error);
        entry.usage.notes.push(measured_note(entry.fetched_at_ms));
    }
    FetchedUsage {
        usage: entry.usage,
        cached: true,
        fetched_at_ms: Some(entry.fetched_at_ms),
        stale: false,
        uncertain,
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
    fetched.uncertain = !fetched.usage.meters.is_empty();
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
            uncertain: false,
        })
}

fn deferred_from_cache(mut entry: CacheEntry, message: String) -> FetchedUsage {
    // The 429 behind this reading is reported by `message`, with the time left.
    entry
        .usage
        .notes
        .retain(|note| !note.starts_with(crate::claude::DENIED_PROBE_NOTE_PREFIX));
    entry.usage.notes.push(measured_note(entry.fetched_at_ms));
    entry.usage.notes.push(message);
    let uncertain = !entry.usage.meters.is_empty() && is_dated(entry.fetched_at_ms, now_ms());
    FetchedUsage {
        uncertain,
        ..from_cache(entry, None)
    }
}

fn is_probed(provider: Provider, account: &str) -> bool {
    provider == Provider::Claude
        && aas_core::secure_store::get_secret("claude", account)
            .is_some_and(|raw| crate::claude::is_long_lived(&raw))
}

/// The command that re-measures `account` now. A name that is also a provider id would select that
/// provider's accounts, so such an account is reached through its own provider.
fn recheck_command(provider: Provider, account: &str) -> String {
    let target = if get_adapter(account).is_some() {
        provider.id().to_string()
    } else {
        aas_core::naming::shell_arg(account)
    };
    format!("aas usage {target} --fresh")
}

/// When an automatic caller asks the provider about a gated `key` again. `None` without a gate.
fn next_attempt(key: &str, probed: bool) -> Option<i64> {
    if probed {
        aas_core::backoff::next_automatic_recheck(key)
    } else {
        aas_core::backoff::rate_limited_until(key)
    }
}

fn deferred_usage(key: &str, provider: Provider, account: &str, until: i64) -> FetchedUsage {
    // Only a probe can look past the gate; for any other account --fresh would wait as well.
    let probed = is_probed(provider, account);
    let mut message = backoff_message(next_attempt(key, probed).unwrap_or(until));
    if probed && aas_core::backoff::ready_for_recheck(key, EXPLICIT_RECHECK_MS) {
        message.push_str(&format!(" Now: {}", recheck_command(provider, account)));
    }
    match usage_cache::get(key).filter(|entry| !entry.usage.meters.is_empty()) {
        Some(entry) => deferred_from_cache(entry, message),
        None => failure_with_cache(key, provider.id(), message),
    }
}

fn can_recheck_probe(provider: Provider, account: &str, mode: UsageCacheMode, key: &str) -> bool {
    let interval_ms = match mode {
        UsageCacheMode::Refresh => EXPLICIT_RECHECK_MS,
        UsageCacheMode::PreferCache => AUTOMATIC_RECHECK_MS,
    };
    provider == Provider::Claude
        && aas_core::backoff::ready_for_recheck(key, interval_ms)
        && is_probed(provider, account)
}

fn permits_stale_fallback(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    ![
        "http 401",
        "http 403",
        "no stored credential",
        "sign in again",
        "access token expired",
        // agy, signed out: "Please sign in to view account usage."
        "please sign in",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// The command that helps comes last, where it is easy to copy. A refresh failure that already names
/// it needs only the status of the rejection, so that no old reading is shown for a refused login.
fn after_failed_refresh(refresh_failure: &str, provider_error: &str) -> String {
    let advises = crate::advises(refresh_failure);
    match ["HTTP 401", "HTTP 403"]
        .into_iter()
        .find(|status| advises && provider_error.contains(status))
    {
        Some(status) => format!("{status}; {refresh_failure}"),
        None if advises => {
            format!(
                "{}; {refresh_failure}",
                provider_error.trim_end_matches('.')
            )
        }
        // The renewal may only be failing for now, and then the login is still good.
        None => format!(
            "{refresh_failure}; {}",
            provider_error.replacen(
                ". Sign in again: ",
                ". Try again later; if it keeps failing, sign in again: ",
                1
            )
        ),
    }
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
            uncertain: false,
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
    let expires = entry.observed_at_ms + usage_cache::FAILURE_MAX_AGE_MS;
    let mut fetched = usage_failure(&key, entry.usage, requested_at_ms);
    fetched.cached = true;
    // Behind a gate the failure's own expiry changes nothing, and --fresh waits as well.
    let note = match next_attempt(&key, is_probed(provider, account)) {
        Some(next) => format!(
            "cached failure; retry in {}",
            retry_wait(next.max(expires) - now_ms())
        ),
        None => format!(
            "cached failure; retry in {}s, or use --fresh",
            ((expires - now_ms()) / 1000).max(0)
        ),
    };
    fetched.usage.notes.push(note);
    Some(fetched)
}

/// The login stored now, or `Some(None)` if there is none, when it is no longer the one of `before`.
fn changed_login(
    provider: Provider,
    account: &str,
    before: Option<&str>,
) -> Option<Option<String>> {
    // A store that cannot be read, such as a locked Keychain, says nothing about a change.
    let current = aas_core::secure_store::get_secret_result(provider.id(), account).ok()?;
    let same = match (before, current.as_deref()) {
        // agy renews its login while it reads the usage, which is then a reading of that login.
        (Some(before), Some(current)) => provider.same_credential(before, current),
        (before, current) => before == current,
    };
    (!same).then_some(current)
}

async fn fetch_account(provider: Provider, account: &str, mode: UsageCacheMode) -> FetchedUsage {
    let key = cache_key(provider, account);
    let requested_at_ms = now_ms();

    if let Some(failed) = cached_failure(provider, account, mode, requested_at_ms) {
        return failed;
    }

    if mode == UsageCacheMode::PreferCache {
        if let Some(entry) = usage_cache::get(&key) {
            if is_current(&entry, requested_at_ms) {
                return from_cache(entry, None);
            }
            if provider.slow_usage() && entry.is_fresh(requested_at_ms, STALE_MAX_AGE_MS) {
                return stale_from_cache(entry, requested_at_ms);
            }
        }
    }

    // A live gate holds everyone back except a long-lived probe that is due again: an inference
    // cooldown is not proof that quota headers are unavailable, or that the quota is still used up.
    let gate = aas_core::backoff::rate_limited_until(&key);
    if let Some(until) = gate {
        if !can_recheck_probe(provider, account, mode, &key) {
            return deferred_usage(&key, provider, account, until);
        }
    }

    // An automatic recheck could have been answered from the last reading, so neither the wait for
    // another process's request nor its own may hold up the accounts beside it, or make
    // `aas exec <provider>` time out.
    let deadline = tokio::time::Instant::now() + AUTOMATIC_RECHECK_TIMEOUT;
    let lock = match gate.filter(|_| mode == UsageCacheMode::PreferCache) {
        Some(until) => match tokio::time::timeout_at(deadline, acquire_lock("usage", &key)).await {
            Ok(lock) => lock,
            Err(_) => return deferred_usage(&key, provider, account, until),
        },
        None => acquire_lock("usage", &key).await,
    };
    let _fetch_lock = match lock {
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
            || (mode == UsageCacheMode::PreferCache && is_current(&entry, now_ms()))
        {
            return from_cache(entry, None);
        }
    }

    let mut recheck_probe = false;
    if let Some(until) = aas_core::backoff::rate_limited_until(&key) {
        if can_recheck_probe(provider, account, mode, &key) {
            // Serialize the recheck across CLI/UI processes. Record it before sending, so network
            // failures cannot cause an unbounded retry loop; if that fails, do not send.
            if aas_core::backoff::record_probe(&key).is_err() {
                return deferred_usage(&key, provider, account, until);
            }
            recheck_probe = true;
        } else {
            return deferred_usage(&key, provider, account, until);
        }
    }

    // Usage must not run Codex's installation-wide doctor or rotate its authentication.
    // Its adapter reports expired credentials locally and performs at most one HTTP request.
    let refresh_outcome = if provider == Provider::Codex {
        None
    } else {
        provider.refresh_if_expired(account).await
    };
    let mut refresh_failure = refresh_outcome
        .filter(|outcome| !outcome.ok)
        .map(|outcome| format!("credential refresh failed: {}", outcome.message));

    let mut raw = aas_core::secure_store::get_secret(provider.id(), account);
    let mut usage = if recheck_probe {
        let recheck = crate::claude::usage_recheck(account);
        if mode == UsageCacheMode::Refresh {
            recheck.await
        } else {
            match tokio::time::timeout_at(deadline, recheck).await {
                Ok(usage) => usage,
                Err(_) => {
                    let until = aas_core::backoff::rate_limited_until(&key).unwrap_or_else(now_ms);
                    return deferred_usage(&key, provider, account, until);
                }
            }
        }
    } else {
        provider.usage(account).await
    };
    // The login was replaced or renewed meanwhile, so this says nothing about the one stored now.
    // Forget it, with the wait a 429 may have recorded, and ask once more.
    let mut asked_again = false;
    while let Some(current) = changed_login(provider, account, raw.as_deref()) {
        aas_core::backoff::clear(&key);
        let automatic = recheck_probe && mode == UsageCacheMode::PreferCache;
        if current.is_none() || asked_again || automatic {
            return FetchedUsage {
                usage: Usage::error(
                    provider.id(),
                    "The login changed while its usage was being read; run this again.",
                ),
                cached: false,
                fetched_at_ms: None,
                stale: false,
                uncertain: false,
            };
        }
        asked_again = true;
        raw = current;
        refresh_failure = None;
        usage = provider.usage(account).await;
    }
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
            usage.error = Some(after_failed_refresh(&refresh_failure, &provider_error));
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
                credential_fingerprint: usage_cache::credential_fingerprint(raw.as_deref()),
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
        uncertain: false,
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
            uncertain: false,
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
            uncertain: fetched.uncertain,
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
        // The fallback keeps the snapshot's own time; an old reading is never restamped as new.
        assert_eq!(fetched.fetched_at_ms, Some(42));
        assert_eq!(fetched.usage.meters.len(), 1);
        assert_eq!(fetched.usage.error.as_deref(), Some("rate limited"));
        assert!(fetched.usage.notes[0].contains("may have changed since"));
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
            backoff_message(now_ms() + 80_000),
        );
        assert!(fetched.cached);
        assert_eq!(fetched.fetched_at_ms, Some(42));
        assert_eq!(fetched.usage.meters[0].used_pct, 100.0);
        assert!(fetched.usage.error.is_none());
        assert!(fetched.usage.notes[0].starts_with("last measured "));
        assert!(fetched.usage.notes[1].contains("retry in 1m."));
    }

    /// A 429 whose headers say 100% is a real reading when it arrives. It stops being one with
    /// age, although the provider's Retry-After can hold it in place until the window resets.
    #[test]
    fn a_denied_probes_reading_becomes_uncertain_with_age() {
        let account = |age_ms: i64| {
            let usage = crate::claude::denied_probe_usage(|name| match name {
                "anthropic-ratelimit-unified-7d-utilization" => Some("1.0".into()),
                _ => None,
            });
            assert!(usage.error.is_none());
            let fetched = deferred_from_cache(
                CacheEntry {
                    fetched_at_ms: now_ms() - age_ms,
                    usage,
                },
                backoff_message(now_ms() + 277_716_000),
            );
            AccountUsage {
                provider: "claude".into(),
                name: "work".into(),
                email: None,
                active: false,
                usage: fetched.usage,
                cached: fetched.cached,
                fetched_at_ms: fetched.fetched_at_ms,
                stale: fetched.stale,
                uncertain: fetched.uncertain,
            }
        };
        let old = account(38 * 3_600_000);
        assert!(old.uncertain);
        assert_eq!(old.usage.meters[0].used_pct, 100.0);
        assert_eq!(old.usage.notes.len(), 2, "{:?}", old.usage.notes);
        assert!(old.usage.notes[0].ends_with("(1d 14h ago); may have changed since"));
        assert!(old.usage.notes[1].contains("retry in 3d 5h"));

        let recent = account(60_000);
        assert!(!recent.uncertain);
        assert!(!recent.usage.notes[0].contains("may have changed"));

        // Measured "in the future": the clock was set back, so its age is unknown.
        let ahead = account(-3_600_000);
        assert!(ahead.uncertain);
        assert!(ahead.usage.notes[0].contains("may have changed"));
    }

    /// Accounts are awaited in turn, so one served as fresh can pass ten minutes before the
    /// slowest answers. It was never due for renewal.
    #[test]
    fn a_reading_served_as_fresh_stays_certain() {
        let entry = || CacheEntry {
            fetched_at_ms: now_ms() - DEFAULT_MAX_AGE_MS - 5_000,
            usage: Usage {
                meters: vec![aas_core::usage::Meter::new("5h", 29.0, None)],
                ..Default::default()
            },
        };
        assert!(!from_cache(entry(), None).uncertain);
        assert!(from_cache(entry(), Some("network error".into())).uncertain);
    }

    #[test]
    fn the_recheck_command_reaches_the_account_it_is_about() {
        let command = |name| recheck_command(Provider::Claude, name);
        assert_eq!(command("work"), "aas usage work --fresh");
        assert_eq!(command("codex"), "aas usage claude --fresh");
        assert!(!command("my work").contains("usage my work"));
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
        assert!(fetched.stale && fetched.uncertain);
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
            "credential refresh failed: revoked. Sign in again: aas login claude work"
        ));
        assert!(!permits_stale_fallback(
            "Please sign in to view account usage."
        ));
        assert!(permits_stale_fallback("network error"));
        assert!(permits_stale_fallback("rate limited (HTTP 429)"));
    }

    #[test]
    fn a_failed_refresh_gives_one_way_out() {
        let rejected = "token expired or invalid (HTTP 401). Sign in again: aas login claude work";
        let own = after_failed_refresh("dead. To use it: aas load claude work", rejected);
        assert_eq!(own, "HTTP 401; dead. To use it: aas load claude work");
        assert!(!permits_stale_fallback(&own));
        assert_eq!(
            after_failed_refresh("refresh failed (HTTP 500: )", rejected),
            "refresh failed (HTTP 500: ); token expired or invalid (HTTP 401). Try again later; \
             if it keeps failing, sign in again: aas login claude work"
        );
        assert!(
            after_failed_refresh("To use it: aas load claude work", "network error.")
                .ends_with(": aas load claude work")
        );
    }

    #[test]
    fn a_rejected_api_key_does_not_fall_back_to_stale_usage() {
        for provider in ["zai", "kimi"] {
            let spec = crate::key_adapter::spec(provider).unwrap();
            let permits = |status: u16| {
                let usage = crate::key_adapter::usage_http_error(spec, status, " (hint)");
                permits_stale_fallback(usage.error.as_deref().unwrap())
            };
            assert!(!permits(401), "{provider}");
            assert!(!permits(403), "{provider}");
            assert!(permits(429), "{provider}");
            assert!(permits(500), "{provider}");
        }
    }
}
