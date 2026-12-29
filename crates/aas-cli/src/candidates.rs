//! Credential-free candidate discovery for agents. Usage is evidence, not an availability probe.
use aas_core::{model::AccountSort, store::AccountStore, usage::Usage};
use aas_providers::UsageCacheMode;

fn assessment(
    usage: &Usage,
    hidden: bool,
    left_out: Option<&'static str>,
    excluded: bool,
    cooldown: Option<i64>,
    now_ms: i64,
) -> (bool, &'static str) {
    if hidden {
        return (false, "hidden");
    }
    if let Some(reason) = left_out {
        return (false, reason);
    }
    if excluded {
        return (false, "excluded");
    }
    if cooldown.is_some() {
        return (false, "usage_rate_limited");
    }
    if usage.error.is_some() {
        return (false, "usage_error");
    }
    if usage.meters.is_empty() || usage.meters.iter().any(|m| !m.used_pct.is_finite()) {
        return (false, "usage_unknown");
    }
    // A cached meter whose window already reset says nothing about the current window; ranking
    // treats it as fresh (aas_core::pick), so it must not mark the account exhausted either.
    if usage
        .meters
        .iter()
        .any(|m| aas_core::pick::effective_remaining(m, now_ms) <= 0.0)
    {
        return (false, "quota_exhausted");
    }
    (true, "quota_available")
}

/// One ranked account. Ranking is evidence only: it is not a model-compatibility guarantee.
pub struct Candidate {
    pub provider: String,
    pub name: String,
    pub active: bool,
    pub eligible: bool,
    pub reason: &'static str,
    pub cached: bool,
    pub fetched_at_ms: Option<i64>,
    pub uncertain: bool,
    pub cooldown_until_ms: Option<i64>,
    pub score: Option<aas_core::pick::Score>,
    pub meters: Vec<aas_core::usage::Meter>,
    /// Sessions that aas started on it and that are still open.
    pub open: usize,
}

impl Candidate {
    /// Whether some window is known to have `percent` or less left.
    pub fn has_only(&self, percent: f64) -> bool {
        let now = now_ms();
        let known = self.meters.iter().filter(|m| m.used_pct.is_finite());
        known
            .map(|m| aas_core::pick::effective_remaining(m, now))
            .any(|left| left <= percent)
    }

    pub fn id(&self) -> String {
        format!("{}/{}", self.provider, self.name)
    }
}

/// What an account was ranked by: what is left of each window, and the pace.
fn detail(
    meters: &[aas_core::usage::Meter],
    pace: Option<f64>,
    uncertain: bool,
    now: i64,
) -> String {
    let about = if uncertain { "~" } else { "" };
    let mut parts: Vec<String> = meters
        .iter()
        .filter(|meter| meter.used_pct.is_finite())
        .map(|meter| {
            let left = aas_core::pick::effective_remaining(meter, now);
            let resets = match meter.reset_ms {
                Some(reset) if reset > now => {
                    format!(" (resets {})", aas_core::usage::short_duration(reset - now))
                }
                Some(_) => " (reset; not measured since)".to_string(),
                None => String::new(),
            };
            format!("{} {about}{left:.0}% left{resets}", meter.label)
        })
        .collect();
    if let Some(pace) = pace {
        parts.push(format!("pace {pace:.2}×"));
    }
    parts.join(" · ")
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// Rank accounts best-first: eligible accounts by quota pace (`aas_core::pick`), then the rest.
pub async fn rank(
    store: &AccountStore,
    provider: Option<&str>,
    exclude: &[String],
    mode: UsageCacheMode,
    scope: Option<crate::here::Scope<'_>>,
) -> anyhow::Result<Vec<Candidate>> {
    let items =
        aas_providers::snapshot_sorted_with_cache(store, provider, AccountSort::Name, mode).await?;
    crate::background::refresh_stale(&items);
    rank_items(store, provider, exclude, items, scope)
}

/// The same, of readings that are there already.
pub fn rank_items(
    store: &AccountStore,
    provider: Option<&str>,
    exclude: &[String],
    items: Vec<aas_providers::AccountUsage>,
    scope: Option<crate::here::Scope<'_>>,
) -> anyhow::Result<Vec<Candidate>> {
    // What `aas here` says about the current folder, and `aas owner`, for each provider.
    let mut places = std::collections::HashMap::new();
    if let Some(scope) = scope {
        for account in store.list(provider)? {
            let key = account.provider.to_lowercase();
            if let std::collections::hash_map::Entry::Vacant(entry) = places.entry(key) {
                entry.insert(crate::here::Place::scoped(store, &account.provider, scope)?);
            }
        }
    }
    // Hidden accounts are listed for visibility but never offered: they run only when named.
    let hidden: std::collections::HashSet<(String, String)> = store
        .list(provider)?
        .into_iter()
        .filter(|account| account.hidden)
        .map(|account| (account.provider.to_lowercase(), account.name))
        .collect();
    let now = now_ms();
    let open = crate::sessions::all();
    let mut ranked: Vec<Candidate> = items
        .into_iter()
        .map(|item| {
            let id = format!("{}/{}", item.provider, item.name);
            let cooldown = aas_core::backoff::rate_limited_until(&id);
            let place = places.get(&item.provider.to_lowercase());
            let is_hidden = hidden.contains(&(item.provider.to_lowercase(), item.name.clone()))
                && !place.is_some_and(|place| place.names(&item.name));
            let (eligible, reason) = assessment(
                &item.usage,
                is_hidden,
                place.and_then(|place| place.leaves_out(&item.name)),
                exclude.contains(&item.name),
                cooldown,
                now,
            );
            Candidate {
                open: crate::sessions::count(&open, &item.provider, &item.name),
                score: aas_core::pick::score(&item.usage.meters, now),
                provider: item.provider,
                name: item.name,
                active: item.active,
                eligible,
                reason,
                uncertain: item.uncertain,
                cached: item.cached,
                fetched_at_ms: item.fetched_at_ms,
                cooldown_until_ms: cooldown,
                meters: item.usage.meters,
            }
        })
        .collect();
    order(&mut ranked, crate::sessions::spread() == Some(true));
    Ok(ranked)
}

/// Best first; with `spread`, for one more session beside those that are open on each.
pub fn order(ranked: &mut [Candidate], spread: bool) {
    let score = |c: &Candidate| {
        let open = if spread { c.open } else { 0 };
        c.score.map(|score| score.shared_by(open))
    };
    ranked.sort_by(|a, b| {
        b.eligible
            .cmp(&a.eligible)
            .then_with(|| match (&score(a), &score(b)) {
                (Some(x), Some(y)) => aas_core::pick::compare(x, a.active, y, b.active),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            })
            .then_with(|| a.id().cmp(&b.id()))
    });
}

/// The two accounts that a start in a terminal asks about, as nobody has said whether their email
/// domains matter: the one it would use, and the best of `others`. The rules are those of
/// `exec::carry::offer_at_start`.
fn asked_about<'a>(
    store: &AccountStore,
    of: &[&'a Candidate],
    next: Option<&'a Candidate>,
    others: &[&'a Candidate],
) -> anyhow::Result<Option<(&'a Candidate, &'a Candidate)>> {
    use crate::exec::carry::{is_undecided, shares_conversations};
    // The choice was made for a folder that is kept to its accounts.
    if of.iter().any(|c| c.reason == "not_for_this_folder") {
        return Ok(None);
    }
    let spent = |c: &&&Candidate| c.active && !c.uncertain && c.has_only(0.0);
    let Some(from) = next.or_else(|| of.iter().find(spent).copied()) else {
        return Ok(None);
    };
    let Some(account) = store.get(&from.provider, &from.name)? else {
        return Ok(None);
    };
    if !shares_conversations(&account) {
        return Ok(None);
    }
    let least = if next.is_some() { 10.0 } else { 0.0 };
    // One of the same owner that has more is taken without a question.
    let same = of.iter().filter(|c| c.eligible && c.name != from.name);
    for (candidate, crosses) in same
        .map(|c| (*c, false))
        .chain(others.iter().map(|c| (*c, true)))
    {
        let Some(other) = store.get(&candidate.provider, &candidate.name)? else {
            continue;
        };
        if !candidate.has_only(least)
            && other.endpoint() == account.endpoint()
            && shares_conversations(&other)
        {
            let asks = crosses && is_undecided(store, &account, &other);
            return Ok(asks.then_some((from, candidate)));
        }
    }
    Ok(None)
}

/// Under the usage table: what `aas exec <provider>` would start now, and whether the account that
/// plain `claude` or `codex` uses is nearly out.
pub async fn print_next(store: &AccountStore, ranked: &[Candidate]) -> anyhow::Result<()> {
    let mut providers: Vec<&str> = ranked.iter().map(|c| c.provider.as_str()).collect();
    providers.sort_unstable();
    providers.dedup();
    let mut lines = Vec::new();
    for provider in providers {
        let of: Vec<&Candidate> = ranked.iter().filter(|c| c.provider == provider).collect();
        if of.len() < 2 {
            continue;
        }
        // As the automatic pick does, pass over an account that would not start.
        let mut ready = Vec::new();
        for candidate in of.iter().filter(|c| c.eligible) {
            if let Some(account) = store.get(provider, &candidate.name)? {
                // The table is there already; it is not worth a long wait for the network.
                let can_run = crate::exec::can_run(store, &account);
                let limit = std::time::Duration::from_secs(3);
                if tokio::time::timeout(limit, can_run).await == Ok(true) {
                    ready.push(*candidate);
                    if !candidate.active {
                        break;
                    }
                }
            }
        }
        let start = format!("aas exec {provider}");
        let began = lines.len();
        match ready.first() {
            Some(next) => {
                lines.push(format!(
                    "  {start:15} → {}",
                    crate::exec::pick_summary(next, None)
                ));
                if crate::sessions::spread() == Some(true) {
                    // Those before it in this order would have been taken, had they started: their
                    // sessions are not the reason.
                    let others = of.iter().copied().filter(|c| c.eligible);
                    let others = others.skip_while(|c| c.name != next.name).skip(1);
                    if let Some(why) = crate::exec::passed_for_its_sessions(others, next) {
                        lines.push(format!("  {:15}   {why} (aas spread is on)", ""));
                    }
                }
            }
            None if of.iter().any(|c| c.reason == "owner_unclear") => lines.push(format!(
                "  {start:15}   starts nothing: aas cannot tell whose account the CLI is signed in to. Choose the \
                 default:  aas switch <account>"
            )),
            // Others may have plenty, and are only not picked.
            None if of.iter().any(|c| c.reason == "other_owner") => lines.push(format!(
                "  {start:15}   none of the accounts it picks from is known to have quota left"
            )),
            None => lines.push(format!(
                "  {start:15}   no account is known to have quota left"
            )),
        }
        let now = now_ms();
        // The same as at the start: with hardly anything left, what another owner has is worth naming.
        if ready.first().is_none_or(|next| next.has_only(10.0)) {
            let mut others: Vec<_> = of
                .iter()
                .filter(|c| c.reason == "other_owner" && !c.uncertain)
                .filter_map(|c| Some((*c, c.score?)))
                .collect();
            others.sort_by(|(a, x), (b, y)| aas_core::pick::compare(x, a.active, y, b.active));
            let others: Vec<_> = others.into_iter().map(|(c, _)| c).collect();
            if let Some((from, to)) = asked_about(store, &of, ready.first().copied(), &others)? {
                lines.truncate(began);
                let otherwise = match ready.first() {
                    Some(next) => format!("{} is used otherwise", next.name),
                    None => "nothing starts otherwise".to_string(),
                };
                lines.push(format!(
                    "  {start:15} → asks which, in a terminal; {otherwise}:"
                ));
                for candidate in [to, from] {
                    let account = store.get(provider, &candidate.name)?;
                    lines.push(format!(
                        "  {:15}     {}, {}",
                        "",
                        crate::exec::pick_summary(candidate, None),
                        crate::here::whose(account.as_ref().and_then(|a| a.owner()))
                    ));
                }
                lines.push(format!(
                    "  {:15}   say it once:  aas owner --together (any account for any work)  or  aas owner --by-email (apart)",
                    ""
                ));
                // What it has left was just said.
                if from.active {
                    continue;
                }
            } else if let Some(best) = others.iter().find(|c| !c.has_only(10.0)) {
                let account = store.get(provider, &best.name)?;
                let whose = crate::here::whose(account.as_ref().and_then(|a| a.owner()));
                lines.push(format!(
                    "  {:15}   one {whose} has more left and runs by its name:  aas exec {}  →  {}",
                    "",
                    aas_core::naming::shell_arg(&best.name),
                    crate::exec::pick_summary(best, None)
                ));
            }
        }
        let low = of
            .iter()
            .filter(|c| c.active && !c.uncertain)
            .find_map(|c| {
                let left =
                    |m: &&aas_core::usage::Meter| aas_core::pick::effective_remaining(m, now);
                let least = c.meters.iter().filter(|m| m.used_pct.is_finite());
                let least = least.min_by(|a, b| left(a).total_cmp(&left(b)))?;
                (left(&least) <= 10.0).then(|| (c, least, left(&least)))
            });
        let Some((active, meter, left)) = low else {
            continue;
        };
        lines.push(format!(
            "  {:15}   {}, the active one, is nearly out: {} {left:.0}% left",
            "", active.name, meter.label
        ));
        let Some(next) = ready.iter().find(|c| !c.active) else {
            continue;
        };
        let shared = |name: &str| -> anyhow::Result<bool> {
            let account = store.get(provider, name)?;
            Ok(account.is_some_and(|account| crate::exec::carry::shares_conversations(&account)))
        };
        let last = match provider {
            "claude" => Some("--continue"),
            "codex" => Some("resume --last"),
            _ => None,
        };
        let records = (
            store.get(provider, &active.name)?,
            store.get(provider, &next.name)?,
        );
        let same = matches!(&records, (Some(a), Some(b)) if a.has_owner_of(b));
        // Accounts that share their sessions can go on with each other's conversations.
        if let Some(last) = last.filter(|_| ready.first().is_some_and(|c| !c.active)) {
            if same && shared(&active.name)? && shared(&next.name)? {
                lines.push(format!(
                    "  {:15}   go on with your last conversation in this folder, then on {}:  aas exec {provider} -- {last}",
                    "", next.name
                ));
            }
        }
        // Where the folder decides, a switch is not what helps; and it changes whose are picked.
        if !same || of.iter().any(|c| c.reason == "not_for_this_folder") {
            continue;
        }
        lines.push(format!(
            "  {:15}   make {} the default of every terminal:  aas switch {}",
            "",
            next.name,
            aas_core::naming::shell_arg(&next.name)
        ));
    }
    if lines.is_empty() {
        return Ok(());
    }
    let limited = ranked.iter().any(|c| c.reason == "not_for_this_folder");
    println!(
        "Next{}, by the quota left for the time until it resets (pace: 1× lasts just until then):",
        if limited { " in this folder" } else { "" }
    );
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

pub async fn run(
    store: &AccountStore,
    provider: Option<&str>,
    exclude: &[String],
    json: bool,
    fresh: bool,
) -> anyhow::Result<()> {
    let provider = provider
        .map(|p| {
            aas_core::naming::normalize_provider(p)
                .filter(|p| aas_providers::get_adapter(p).is_some())
                .ok_or_else(|| anyhow::anyhow!("Unknown provider: {p}"))
        })
        .transpose()?;
    let mode = if fresh {
        UsageCacheMode::Refresh
    } else {
        UsageCacheMode::PreferCache
    };
    let ranked = rank(
        store,
        provider.as_deref(),
        exclude,
        mode,
        Some(crate::here::Scope::Here),
    )
    .await?;
    if !json {
        // Aligned for a person; one tab between the fields for a program.
        let terminal = std::io::IsTerminal::is_terminal(&std::io::stdout());
        let width = |text: fn(&Candidate) -> String| {
            let longest = ranked.iter().map(|c| text(c).chars().count()).max();
            longest.filter(|_| terminal).unwrap_or(0)
        };
        let (id, reason) = (width(Candidate::id), width(|c| c.reason.into()));
        let (state, gap) = if terminal { (11, "  ") } else { (0, "\t") };
        let now = now_ms();
        let spread = crate::sessions::spread() == Some(true);
        for c in &ranked {
            let status = if c.eligible {
                "candidate"
            } else {
                "unavailable"
            };
            let pace = c.score.map(|score| score.pace);
            let mut detail = detail(&c.meters, pace, c.uncertain, now);
            // Spreading ranks by these too.
            if c.open > 0 && spread {
                let gap = if detail.is_empty() { "" } else { " · " };
                detail.push_str(&format!("{gap}shared with {} open", c.open));
            }
            let line = format!(
                "{:id$}{gap}{status:state$}{gap}{:reason$}{gap}{detail}",
                c.id(),
                c.reason
            );
            println!("{}", line.trim_end());
        }
        return Ok(());
    }
    let accounts: Vec<_> = ranked
        .into_iter()
        .map(|c| {
            serde_json::json!({
                "id": c.id(), "name": c.name, "provider": c.provider,
                "active": c.active, "eligible": c.eligible, "reason": c.reason,
                "cached": c.cached, "fetchedAtMs": c.fetched_at_ms,
                "uncertain": c.uncertain,
                "remainingPct": c.score.map(|s| s.remaining_pct),
                "paceScore": c.score.map(|s| s.pace),
                "openSessions": c.open,
                "usageCooldownUntilMs": c.cooldown_until_ms,
                "meters": c.meters,
            })
        })
        .collect();
    println!(
        "{}",
        serde_json::json!({"schemaVersion": 1, "accounts": accounts})
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aas_core::usage::Meter;

    const NOW: i64 = 1_000_000_000_000;

    #[test]
    fn the_text_says_what_the_ranking_is_made_of() {
        let hour = 3_600_000;
        let meters = [
            Meter::new("5h", 96.0, Some(NOW + 2 * hour)),
            Meter::new("7d", 71.0, Some(NOW - hour)),
            Meter::new("credits", 10.4, None),
        ];
        assert_eq!(
            detail(&meters, Some(0.084), true, NOW),
            "5h ~4% left (resets 2h 0m) · 7d ~100% left (reset; not measured since) · \
             credits ~90% left · pace 0.08×"
        );
        assert_eq!(detail(&[], None, false, NOW), "");
    }

    #[test]
    fn unknown_errors_and_cooldowns_never_become_available() {
        let mut usage = Usage::default();
        assert_eq!(
            assessment(&usage, false, None, false, None, NOW),
            (false, "usage_unknown")
        );
        usage.meters.push(Meter::new("5h", 20.0, None));
        assert_eq!(
            assessment(&usage, false, None, false, None, NOW),
            (true, "quota_available")
        );
        assert_eq!(
            assessment(&usage, false, None, true, None, NOW),
            (false, "excluded")
        );
        assert_eq!(
            assessment(&usage, false, Some("not_for_this_folder"), false, None, NOW),
            (false, "not_for_this_folder")
        );
        assert_eq!(
            assessment(&usage, true, None, false, None, NOW),
            (false, "hidden")
        );
        assert_eq!(
            assessment(&usage, false, None, false, Some(123), NOW),
            (false, "usage_rate_limited")
        );
        usage.error = Some("stale fallback after failed fetch".into());
        assert_eq!(
            assessment(&usage, false, None, false, None, NOW),
            (false, "usage_error")
        );
        usage.error = None;
        usage.meters.push(Meter::new("7d", 100.0, None));
        assert_eq!(
            assessment(&usage, false, None, false, None, NOW),
            (false, "quota_exhausted")
        );
        // A snapshot taken before the window reset does not exhaust the current window.
        usage.meters[1].reset_ms = Some(NOW - 60_000);
        assert_eq!(
            assessment(&usage, false, None, false, None, NOW),
            (true, "quota_available")
        );
        usage.meters[1].reset_ms = Some(NOW + 60_000);
        assert_eq!(
            assessment(&usage, false, None, false, None, NOW),
            (false, "quota_exhausted")
        );
        // An error alongside an already-reset snapshot is still an error, never fresh quota.
        usage.meters[1].reset_ms = Some(NOW - 60_000);
        usage.error = Some("network error".into());
        assert_eq!(
            assessment(&usage, false, None, false, None, NOW),
            (false, "usage_error")
        );
        usage.error = None;
        usage.meters[1].reset_ms = Some(NOW + 60_000);
        usage.meters[1].used_pct = f64::NAN;
        assert_eq!(
            assessment(&usage, false, None, false, None, NOW),
            (false, "usage_unknown")
        );
    }
}
