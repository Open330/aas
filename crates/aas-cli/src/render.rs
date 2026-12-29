//! Rendering for `list` and the `list -u` usage table (comfy-table).

use aas_core::usage::{render_bar_plain, BarLevel, Usage};
use comfy_table::modifiers::UTF8_ROUND_CORNERS;
use comfy_table::presets::UTF8_FULL;
use comfy_table::{Cell, Color, ContentArrangement, Table};
use owo_colors::OwoColorize;

pub struct UsageRow {
    pub provider: String,
    pub name: String,
    pub email: Option<String>,
    pub active: bool,
    pub current_in_system: bool,
    pub usage: Usage,
    /// The meters are an older reading (see `AccountUsage::uncertain`).
    pub uncertain: bool,
    /// Why no automatic pick here takes it, if the user has set it aside.
    pub note: Option<&'static str>,
}

/// Rounded, dynamically-arranged base table shared by every view.
fn new_table() -> Table {
    let mut t = Table::new();
    t.load_preset(UTF8_FULL)
        .apply_modifier(UTF8_ROUND_CORNERS)
        .set_content_arrangement(ContentArrangement::Dynamic);
    t
}

/// Trim per-column padding to 1 space (right only).
fn tighten(t: &mut Table) {
    for column in t.column_iter_mut() {
        column.set_padding((0, 1));
    }
}

fn account_cell(name: &str, email: &Option<String>, note: Option<&str>) -> Cell {
    let mut s = name.to_string();
    if let Some(e) = email {
        s.push('\n');
        s.push_str(e);
    }
    if let Some(note) = note {
        s.push_str(&format!("\n({note})"));
    }
    Cell::new(s)
}

fn marker_cell(active: bool, current: bool) -> Cell {
    if active {
        Cell::new("●").fg(Color::Green)
    } else if current {
        Cell::new("◆").fg(Color::Cyan)
    } else {
        Cell::new(" ")
    }
}

/// How a profile shares state (for the `list` Sharing column).
pub enum Sharing {
    Categories(String),
    CurrentInSystem,
    System,
}

pub struct ListRow {
    pub provider: String,
    pub name: String,
    pub email: Option<String>,
    pub active: bool,
    pub current_in_system: bool,
    pub sharing: Sharing,
    /// Skipped by automatic picks; runs only when named.
    pub hidden: bool,
    /// The folder the account is kept for (`aas here`).
    pub folder: Option<String>,
    /// Whose it is (`aas owner`).
    pub owner: Option<String>,
}

pub fn render_list_table(rows: &[ListRow]) {
    let mut table = new_table();
    table.set_header(vec!["", "Provider", "Account", "Sharing"]);
    for r in rows {
        let (mut txt, color) = match &r.sharing {
            Sharing::Categories(s) => (s.clone(), Color::Yellow),
            Sharing::CurrentInSystem => ("current in system".to_string(), Color::Cyan),
            Sharing::System => ("system".to_string(), Color::DarkGrey),
        };
        if r.hidden {
            txt.push_str(" · hidden");
        }
        if let Some(owner) = &r.owner {
            txt.push_str(&format!(" · of {owner}"));
        }
        if let Some(folder) = &r.folder {
            txt.push_str(&format!(" · for {folder}"));
        }
        table.add_row(vec![
            marker_cell(r.active, r.current_in_system),
            Cell::new(&r.provider),
            account_cell(&r.name, &r.email, None),
            Cell::new(txt).fg(color),
        ]);
    }
    tighten(&mut table);
    println!("{table}");
}

pub struct StatusRow {
    pub provider: String,
    pub active: Option<String>,
    /// What runs in this folder and terminal, if not simply the active account.
    pub here: Option<String>,
}

pub fn render_status_table(rows: &[StatusRow]) {
    let mut table = new_table();
    let limited = rows.iter().any(|row| row.here.is_some());
    let mut header = vec!["Provider", "Active"];
    if limited {
        header.push("Here");
    }
    table.set_header(header);
    for row in rows {
        let cell = match &row.active {
            Some(n) => Cell::new(n).fg(Color::Green),
            None => Cell::new("(none)").fg(Color::DarkGrey),
        };
        let mut cells = vec![Cell::new(&row.provider), cell];
        if limited {
            cells.push(match &row.here {
                Some(here) => Cell::new(here).fg(Color::Yellow),
                None if row.active.is_none() => Cell::new("").fg(Color::DarkGrey),
                None => Cell::new("the active one").fg(Color::DarkGrey),
            });
        }
        table.add_row(cells);
    }
    tighten(&mut table);
    println!("{table}");
}

fn color_on() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

/// Colour a whole line by level (TTY-aware). Relies on comfy-table's `custom_styling`
/// feature so the embedded ANSI is measured correctly for column widths.
fn color_line(text: String, level: BarLevel) -> String {
    if !color_on() {
        return text;
    }
    match level {
        BarLevel::Good => text.green().to_string(),
        BarLevel::Warn => text.yellow().to_string(),
        BarLevel::Bad => text.red().to_string(),
    }
}

/// Colour time-remaining: lots of time left = green, almost reset = red.
fn remaining_level(remaining_pct: f64) -> BarLevel {
    if remaining_pct <= 15.0 {
        BarLevel::Bad
    } else if remaining_pct <= 40.0 {
        BarLevel::Warn
    } else {
        BarLevel::Good
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Fraction of a time-boxed window (5h / 7d) still remaining, from its reset time.
/// Shown next to the time-left so both the amount and the % refer to what remains.
fn remaining_window_pct(label: &str, reset_ms: i64) -> Option<f64> {
    let dur_ms = aas_core::pick::window_ms(label)? as f64;
    let rem = reset_ms as f64 - now_ms() as f64;
    Some((rem / dur_ms).clamp(0.0, 1.0) * 100.0)
}

/// Colour by how close to the limit: low use green, high use red.
fn used_level(used_pct: f64) -> BarLevel {
    if used_pct >= 85.0 {
        BarLevel::Bad
    } else if used_pct >= 60.0 {
        BarLevel::Warn
    } else {
        BarLevel::Good
    }
}

/// Compact time to reset without a suffix, e.g. `9m`, `7h 59m`, `3d 5h`, `now`.
fn time_amount(reset_ms: i64) -> String {
    let diff = reset_ms - now_ms();
    if diff <= 0 {
        return "now".to_string();
    }
    aas_core::usage::short_duration(diff)
}

/// Combine subscription + short tier, using current Claude product names.
pub fn plan_label(u: &Usage) -> String {
    let base = u
        .plan
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| u.headline.clone());
    // Also normalize pre-migration cached snapshots. A plan name never changes
    // the server's meters: unverified Ultra accounts can still have a 5h limit.
    if base.eq_ignore_ascii_case("ultra")
        || (base.eq_ignore_ascii_case("max")
            && u.headline
                .split_whitespace()
                .any(|word| word == "tier=default_claude_max_20x"))
    {
        return "Ultra".into();
    }
    // Pull `tier=default_claude_max_20x` out of the headline and shorten to `20x`.
    if let Some(tier) = u
        .headline
        .split_whitespace()
        .find_map(|w| w.strip_prefix("tier="))
    {
        let short = tier.rsplit('_').next().unwrap_or(tier);
        if !short.is_empty() && short != "default" && short != base {
            return format!("{base} · {short}");
        }
    }
    base
}

/// Build the `Usage` and `Reset` cell contents for an account — one line per meter (5h/7d),
/// each line coloured independently (usage green→red by used %, reset green→red by time left).
///
/// An `uncertain` reading is marked `~` and never coloured as if it were settled: neither the
/// green of spare quota nor the red of an exhausted account.
fn usage_reset_cells(u: &Usage, uncertain: bool) -> (String, String) {
    let mut usage_lines: Vec<String> = Vec::new();
    let mut reset_lines: Vec<String> = Vec::new();
    if let Some(err) = &u.error {
        usage_lines.push(color_line(format!("⚠ {err}"), BarLevel::Bad));
    }
    let now = now_ms();
    for m in &u.meters {
        // A cached meter whose reset already passed measured an earlier window: show it as
        // unknown (no number, no colour), not as the current window's usage. The Reset column
        // does not promise that a rerun helps: the provider may still refuse to answer.
        if m.reset_ms.is_some_and(|reset| reset <= now) {
            usage_lines.push(format!("{:<3}{}    —", m.label, render_bar_plain(0.0, 8)));
            reset_lines.push("reset; not measured since".to_string());
            continue;
        }
        let used = m.used_pct.clamp(0.0, 100.0);
        let about = if uncertain { "~" } else { "" };
        // Bar fills with USED (like Claude Code's /usage): a full bar = at the limit.
        let bar = render_bar_plain(used, 8);
        usage_lines.push(color_line(
            format!(
                "{:<3}{} {:>4} used, {about}{:.0}% left",
                m.label,
                bar,
                format!("{about}{used:.0}%"),
                100.0 - used.round()
            ),
            if uncertain {
                BarLevel::Warn
            } else {
                used_level(used)
            },
        ));
        // e.g. "in 7h 7m (4% of 7d)": the time to go, and its share of the window.
        let rline = match m.reset_ms {
            Some(ms) => {
                let amount = time_amount(ms);
                if amount == "now" {
                    color_line("now".to_string(), BarLevel::Bad)
                } else if let Some(rem) = remaining_window_pct(&m.label, ms) {
                    color_line(
                        format!("in {amount} ({rem:.0}% of {})", m.label),
                        remaining_level(rem),
                    )
                } else {
                    format!("in {amount}")
                }
            }
            None => String::new(),
        };
        reset_lines.push(rline);
    }
    for n in &u.notes {
        usage_lines.push(n.clone());
    }
    if usage_lines.is_empty() {
        usage_lines.push(u.headline.clone());
    }
    (usage_lines.join("\n"), reset_lines.join("\n"))
}

/// Commands from the errors that the table had to break over several lines, to copy from below it.
fn broken_commands(table: &str, rows: &[UsageRow]) -> Vec<String> {
    let mut lines = Vec::new();
    for row in rows {
        let error = row.usage.error.as_deref().unwrap_or_default();
        let commands = aas_providers::advised_commands(error);
        if commands.iter().all(|command| table.contains(command)) {
            continue;
        }
        // Give all of them, in order: the second is for when the first does not help.
        for (nth, command) in commands.into_iter().enumerate() {
            lines.push(match nth {
                0 => format!("{}:  {command}", row.name),
                _ => format!("  if that fails:  {command}"),
            });
        }
    }
    lines
}

pub fn render_usage_table(rows: &[UsageRow]) {
    let mut table = new_table();
    table.set_header(vec!["", "Provider", "Account", "Plan", "Usage", "Reset"]);

    for r in rows {
        let (usage, reset) = usage_reset_cells(&r.usage, r.uncertain);
        table.add_row(vec![
            marker_cell(r.active, r.current_in_system),
            Cell::new(&r.provider),
            account_cell(&r.name, &r.email, r.note),
            Cell::new(plan_label(&r.usage)),
            Cell::new(usage),
            Cell::new(reset),
        ]);
    }

    tighten(&mut table);
    let table = table.to_string();
    println!("{table}");
    let broken = broken_commands(&table, rows);
    if !broken.is_empty() {
        println!("Commands to copy:");
        for line in broken {
            println!("  {line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aas_core::usage::Meter;

    #[test]
    fn reset_times_past_a_day_are_shown_in_days() {
        const MIN: i64 = 60_000;
        // A little slack keeps the rounding stable while the test runs.
        let at = |mins: i64| time_amount(now_ms() + mins * MIN + MIN / 4);
        assert_eq!(at(9), "9m");
        assert_eq!(at(7 * 60 + 59), "7h 59m");
        assert_eq!(at(77 * 60 + 10), "3d 5h");
        assert_eq!(time_amount(now_ms() - 1), "now");
    }

    #[test]
    fn ultra_labels_normalize_cached_max20_without_hiding_reported_limits() {
        for (plan, headline) in [
            ("ultra", "subscription=ultra tier=default_claude_max_20x"),
            ("max", "subscription=max tier=default_claude_max_20x"),
        ] {
            let usage = Usage {
                plan: Some(plan.into()),
                headline: headline.into(),
                meters: vec![Meter::new("5h", 10.0, None), Meter::new("7d", 30.0, None)],
                ..Default::default()
            };
            assert_eq!(plan_label(&usage), "Ultra");
            let (text, _) = usage_reset_cells(&usage, false);
            assert!(text.contains("5h"));
            assert!(text.contains("7d"));
        }
        let weekly = Usage {
            plan: Some("ultra".into()),
            meters: vec![Meter::new("7d", 30.0, None)],
            ..Default::default()
        };
        let (text, _) = usage_reset_cells(&weekly, false);
        assert!(!text.contains("5h"));
        assert!(text.contains("7d"));
        assert_eq!(
            plan_label(&Usage {
                plan: Some("max".into()),
                headline: "subscription=max tier=default_claude_max_5x".into(),
                ..Default::default()
            }),
            "max · 5x"
        );
        assert_eq!(
            plan_label(&Usage {
                headline: "long-lived token".into(),
                ..Default::default()
            }),
            "long-lived token"
        );
    }

    #[test]
    fn a_command_the_table_broke_is_repeated_whole() {
        let command = "aas login claude work --long-lived";
        let row = UsageRow {
            provider: "claude".into(),
            name: "work".into(),
            email: None,
            active: false,
            current_in_system: false,
            usage: Usage::error("t", format!("refused (HTTP 401). Sign in again: {command}")),
            uncertain: false,
            note: None,
        };
        let rows = [row];
        assert!(broken_commands(&format!("| {command} |"), &rows).is_empty());
        let broken = broken_commands("| aas login claude |\n| work --long-lived |", &rows);
        assert_eq!(broken, [format!("work:  {command}")]);

        let mut rows = rows;
        rows[0].usage.error = Some(
            "expired. Renew it with `aas refresh work`; if that fails, sign in again: aas login \
             codex work"
                .into(),
        );
        assert_eq!(
            broken_commands("aas refresh work | aas login |", &rows),
            [
                "work:  aas refresh work",
                "  if that fails:  aas login codex work"
            ]
        );
    }

    #[test]
    fn an_uncertain_reading_is_marked_approximate() {
        let usage = Usage {
            meters: vec![Meter::new("7d", 100.0, None)],
            ..Default::default()
        };
        assert!(usage_reset_cells(&usage, false)
            .0
            .contains(" 100% used, 0% left"));
        assert!(usage_reset_cells(&usage, true)
            .0
            .contains("~100% used, ~0% left"));
    }

    #[test]
    fn a_meter_whose_window_already_reset_is_not_shown_as_current_usage() {
        let far = i64::MAX / 2;
        let usage = |meters: Vec<Meter>| Usage {
            meters,
            ..Default::default()
        };
        // Inside its window the reading is shown as-is.
        let (text, _) = usage_reset_cells(&usage(vec![Meter::new("7d", 79.0, Some(far))]), false);
        assert!(text.contains("79% used"), "{text}");

        // A snapshot served after its reset measured the previous window, uncertain or not.
        for uncertain in [false, true] {
            for used in [99.0, 100.0] {
                let passed = usage(vec![Meter::new("7d", used, Some(1))]);
                let (text, reset) = usage_reset_cells(&passed, uncertain);
                assert!(!text.contains('%'), "used={used}: {text}");
                assert!(text.contains("7d") && text.ends_with('—'), "{text}");
                assert_eq!(reset, "reset; not measured since");
            }
        }

        // An already-reset 5h does not hide the still-current 7d reading.
        let mixed = usage(vec![
            Meter::new("5h", 100.0, Some(1)),
            Meter::new("7d", 79.0, Some(far)),
        ]);
        let (text, reset) = usage_reset_cells(&mixed, false);
        assert!(!text.contains("100%"), "{text}");
        assert!(text.contains("79% used"), "{text}");
        assert_eq!(text.lines().count(), reset.lines().count());
    }
}
