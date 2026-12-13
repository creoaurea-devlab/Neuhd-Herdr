//! Usage meters in the footer: one per agent, drawn from ready-made views.
//!
//! `agent_accounts.rs` keeps the views current from its timer tick; rendering only reads them
//! and never touches the file system, a process, or the clock. One footer row shows every
//! agent side by side in as much detail as fits; a taller footer gives each agent its own row.
//!
//! Claude's numbers come from a file: a Claude Code status-line script merges the rate-limit
//! fields of its stdin JSON into `~/.cache/herdr/quota.json` (see `contrib/herdr-quota.sh`).
//!
//! File format (every field optional, unknown fields ignored):
//!
//! ```json
//! {"five_hour":{"pct":48.0,"resets_at":1765000000},
//!  "seven_day":{"pct":22.0,"resets_at":1765400000},
//!  "updated_at":1765000000}
//! ```

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use super::agent_quota::{AccountState, AgentReading, QuotaAgent, QuotaPool};
use super::render::display_width;
use super::*;

/// Minimum spacing between reads of the quota file.
pub(super) const QUOTA_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// A file not updated for this long is shown grey and marked stale.
pub(super) const QUOTA_STALE_AFTER_SECS: i64 = 10 * 60;
/// The file is tiny; anything bigger is not ours and is only read up to this many bytes.
const QUOTA_MAX_BYTES: u64 = 64 * 1024;

/// Location: `$HERDR_QUOTA_FILE`, else `~/.cache/herdr/quota.json`.
///
/// `XDG_CACHE_HOME` is deliberately ignored: herdr sessions set it per instance, so the
/// writer (a Claude Code status line inside some pane) and this reader would disagree.
pub(super) fn default_quota_path() -> Option<PathBuf> {
    quota_path_from(
        std::env::var_os("HERDR_QUOTA_FILE"),
        std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")),
    )
}

fn quota_path_from(
    override_file: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let absolute = |value: Option<std::ffi::OsString>| {
        value
            .map(PathBuf::from)
            .filter(|path| path.is_absolute() && !path.as_os_str().is_empty())
    };
    absolute(override_file)
        .or_else(|| absolute(home).map(|home| home.join(".cache").join("herdr").join("quota.json")))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct QuotaWindow {
    pub(super) percent: f64,
    pub(super) resets_at: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct QuotaReading {
    pub(super) five_hour: Option<QuotaWindow>,
    pub(super) seven_day: Option<QuotaWindow>,
    pub(super) updated_at: Option<i64>,
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|number| number.is_finite())
}

fn window(value: Option<&Value>) -> Option<QuotaWindow> {
    let object = value?.as_object()?;
    let percent = number(object.get("pct")?)?.clamp(0.0, 100.0);
    let resets_at = object
        .get("resets_at")
        .and_then(number)
        .map(|seconds| seconds as i64);
    Some(QuotaWindow { percent, resets_at })
}

/// Reads the file contents. `None` when the text is not a JSON object or carries no window at
/// all; windows with a missing or malformed `pct` are skipped on their own.
pub(super) fn parse_quota(text: &str) -> Option<QuotaReading> {
    let value: Value = serde_json::from_str(text).ok()?;
    let object = value.as_object()?;
    let reading = QuotaReading {
        five_hour: window(object.get("five_hour")),
        seven_day: window(object.get("seven_day")),
        updated_at: object
            .get("updated_at")
            .and_then(number)
            .map(|seconds| seconds as i64),
    };
    (reading.five_hour.is_some() || reading.seven_day.is_some()).then_some(reading)
}

/// Wall-clock facts for one refresh, injected so tests do not depend on the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct QuotaClock {
    pub(super) now_epoch: i64,
    /// Seconds east of UTC for the local zone.
    pub(super) utc_offset_secs: i32,
}

impl QuotaClock {
    pub(super) fn system() -> Self {
        let now = time::OffsetDateTime::now_utc();
        // The platform layer only exposes the local wall clock; the difference to UTC is the
        // zone offset, rounded to the quarter hour so the two reads need not be simultaneous.
        let utc_offset_secs = crate::platform::local_datetime()
            .map(|local| {
                let utc = time::PrimitiveDateTime::new(now.date(), now.time());
                let seconds = (local - utc).whole_seconds();
                (((seconds as f64) / 900.0).round() as i64 * 900).clamp(-86_400, 86_400) as i32
            })
            .unwrap_or(0);
        Self {
            now_epoch: now.unix_timestamp(),
            utc_offset_secs,
        }
    }
}

/// `HH:MM` when the moment falls on today's local date, the weekday (`Mon`) otherwise.
pub(super) fn format_reset(resets_at: i64, clock: QuotaClock) -> Option<String> {
    let offset = time::UtcOffset::from_whole_seconds(clock.utc_offset_secs).ok()?;
    let reset = time::OffsetDateTime::from_unix_timestamp(resets_at)
        .ok()?
        .to_offset(offset);
    let today = time::OffsetDateTime::from_unix_timestamp(clock.now_epoch)
        .ok()?
        .to_offset(offset)
        .date();
    if reset.date() == today {
        Some(format!("{:02}:{:02}", reset.hour(), reset.minute()))
    } else {
        let name = reset.weekday().to_string();
        Some(name.chars().take(3).collect())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WindowView {
    pub(super) percent: u8,
    pub(super) reset: Option<String>,
    /// The reset moment has passed, so the number belongs to the previous window.
    pub(super) outdated: bool,
}

fn window_view(window: &QuotaWindow, clock: QuotaClock) -> WindowView {
    let outdated = window
        .resets_at
        .is_some_and(|resets_at| resets_at <= clock.now_epoch);
    WindowView {
        percent: window.percent.round().clamp(0.0, 100.0) as u8,
        reset: window
            .resets_at
            .filter(|_| !outdated)
            .and_then(|resets_at| format_reset(resets_at, clock)),
        outdated,
    }
}

/// Reads Claude's usage file. Windows the file leaves out stay visible as `--`, so a status
/// line that reports only one of them is noticed.
pub(super) fn read_claude_file(path: &Path) -> Option<AgentReading> {
    let (text, modified) = read_limited(path)?;
    let reading = parse_quota(&text)?;
    Some(AgentReading {
        pools: vec![QuotaPool {
            name: String::new(),
            windows: vec![
                ("5h".to_owned(), reading.five_hour),
                ("week".to_owned(), reading.seven_day),
            ],
        }],
        // Without its own timestamp the file's modification time says how fresh it is.
        updated_at: reading.updated_at.or(modified),
    })
}

fn read_limited(path: &Path) -> Option<(String, Option<i64>)> {
    let file = std::fs::File::open(path).ok()?;
    let modified = file
        .metadata()
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|age| i64::try_from(age.as_secs()).ok());
    let mut text = String::new();
    file.take(QUOTA_MAX_BYTES).read_to_string(&mut text).ok()?;
    Some((text, modified))
}

/// One allowance of an agent, ready to draw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PoolView {
    pub(super) name: String,
    pub(super) windows: Vec<(String, Option<WindowView>)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum MeterView {
    /// Nothing known yet, or the agent gives no numbers.
    #[default]
    Empty,
    NotInstalled,
    SignedOut,
    Ready {
        pools: Vec<PoolView>,
        stale: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AgentMeter {
    pub(super) agent: QuotaAgent,
    pub(super) view: MeterView,
}

pub(super) fn meter_view(
    agent: QuotaAgent,
    account: AccountState,
    reading: Option<&AgentReading>,
    clock: QuotaClock,
) -> MeterView {
    let ready = reading.map(|reading| {
        let stale = reading.updated_at.is_some_and(|updated| {
            clock.now_epoch.saturating_sub(updated) > agent.stale_after_secs()
        });
        let pools = reading
            .pools
            .iter()
            .map(|pool| PoolView {
                name: pool.name.clone(),
                windows: pool
                    .windows
                    .iter()
                    .map(|(label, window)| {
                        let view = window.as_ref().map(|window| window_view(window, clock));
                        (label.clone(), view)
                    })
                    .collect(),
            })
            .collect();
        (pools, stale)
    });
    match (account, ready) {
        // Current numbers win: the agent works even if its status command says otherwise,
        // for example with a token from the environment.
        (_, Some((pools, false))) => MeterView::Ready {
            pools,
            stale: false,
        },
        (AccountState::SignedOut, _) => MeterView::SignedOut,
        (AccountState::NotInstalled, _) => MeterView::NotInstalled,
        (_, Some((pools, true))) => MeterView::Ready { pools, stale: true },
        (_, None) => MeterView::Empty,
    }
}

const BAR_FILLED: &str = "▓";
const BAR_EMPTY: &str = "░";

fn bar(percent: u8, cells: u16) -> (String, String) {
    let filled =
        ((u32::from(percent) * u32::from(cells) + 50) / 100).min(u32::from(cells)) as usize;
    (
        BAR_FILLED.repeat(filled),
        BAR_EMPTY.repeat(usize::from(cells) - filled),
    )
}

fn percent_color(percent: u8, palette: &Palette) -> ratatui::style::Color {
    match percent {
        0..=59 => palette.green,
        60..=84 => palette.yellow,
        _ => palette.red,
    }
}

/// Which limits to draw when there is no room for all of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    All,
    /// The fullest window of every pool.
    PerPool,
    /// The fullest window of the agent: the one that will stop it first.
    PerAgent,
}

/// How much of a meter to draw; the renderer picks the first level that fits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Detail {
    bar_cells: u16,
    resets: bool,
    scope: Scope,
}

const fn detail(bar_cells: u16, resets: bool, scope: Scope) -> Detail {
    Detail {
        bar_cells,
        resets,
        scope,
    }
}

const DETAILS: [Detail; 8] = [
    detail(8, true, Scope::All),
    detail(8, false, Scope::All),
    detail(4, false, Scope::All),
    detail(0, false, Scope::All),
    detail(4, false, Scope::PerPool),
    detail(4, false, Scope::PerAgent),
    detail(0, false, Scope::PerPool),
    detail(0, false, Scope::PerAgent),
];
/// Plain numbers for everything, used when not even the shortest level fits.
const LAST_DETAIL: Detail = DETAILS[DETAILS.len() - 1];

pub(super) type Segments = Vec<(String, Style)>;

fn window_segments(
    label: &str,
    view: Option<&WindowView>,
    dim: bool,
    detail: Detail,
    palette: &Palette,
) -> Segments {
    let grey = Style::default().fg(palette.overlay0);
    let label_style = if dim {
        grey
    } else {
        Style::default().fg(palette.subtext0)
    };
    let mut segments: Segments = vec![(label.to_owned(), label_style)];
    let Some(view) = view else {
        if detail.bar_cells > 0 {
            segments.push((
                format!(" {}", BAR_EMPTY.repeat(usize::from(detail.bar_cells))),
                grey,
            ));
        }
        segments.push((" --".to_owned(), grey));
        return segments;
    };
    let dim = dim || view.outdated;
    let accent = if dim {
        grey
    } else {
        Style::default().fg(percent_color(view.percent, palette))
    };
    if detail.bar_cells > 0 {
        let (filled, empty) = bar(view.percent, detail.bar_cells);
        segments.push((" ".to_owned(), grey));
        segments.push((filled, accent));
        segments.push((empty, grey));
    }
    segments.push((format!(" {}%", view.percent), accent));
    if detail.resets {
        if let Some(reset) = &view.reset {
            segments.push((format!(" · {reset}"), grey));
        }
    }
    segments
}

fn segments_width(segments: &Segments) -> u16 {
    segments
        .iter()
        .map(|(text, _)| display_width(text))
        .fold(0, u16::saturating_add)
}

/// Indices of the fullest window; the first one wins a tie.
fn fullest(pools: &[(usize, &PoolView)]) -> Option<(usize, usize)> {
    let mut best: Option<(u8, (usize, usize))> = None;
    for (pool_index, pool) in pools {
        for (window_index, (_, view)) in pool.windows.iter().enumerate() {
            // A window past its reset says nothing about the current one.
            let percent = view
                .as_ref()
                .filter(|view| !view.outdated)
                .map_or(0, |view| view.percent);
            if best.is_none_or(|(most, _)| percent > most) {
                best = Some((percent, (*pool_index, window_index)));
            }
        }
    }
    best.map(|(_, place)| place)
}

fn pool_segments(pools: &[PoolView], stale: bool, detail: Detail, palette: &Palette) -> Segments {
    let grey = Style::default().fg(palette.overlay0);
    let indexed = pools.iter().enumerate().collect::<Vec<_>>();
    let chosen = match detail.scope {
        Scope::All => None,
        Scope::PerPool => Some(
            indexed
                .iter()
                .filter_map(|pool| fullest(std::slice::from_ref(pool)))
                .collect::<Vec<_>>(),
        ),
        Scope::PerAgent => Some(fullest(&indexed).into_iter().collect()),
    };
    let mut segments = Segments::new();
    for (pool_index, pool) in indexed {
        let mut named = false;
        for (window_index, (label, view)) in pool.windows.iter().enumerate() {
            if chosen
                .as_ref()
                .is_some_and(|chosen| !chosen.contains(&(pool_index, window_index)))
            {
                continue;
            }
            if !segments.is_empty() {
                segments.push(("   ".to_owned(), grey));
            }
            if !named && !pool.name.is_empty() {
                segments.push((format!("{} ", pool.name), grey));
                named = true;
            }
            segments.extend(window_segments(
                label,
                view.as_ref(),
                stale,
                detail,
                palette,
            ));
        }
    }
    if stale && detail.scope == Scope::All {
        segments.push((" stale".to_owned(), grey));
    }
    segments
}

/// The numbers of one meter without its name, in the most detail that fits `width`.
pub(super) fn usage_segments(view: &MeterView, width: u16, palette: &Palette) -> Segments {
    let MeterView::Ready { pools, stale } = view else {
        return Segments::new();
    };
    DETAILS
        .iter()
        .map(|detail| pool_segments(pools, *stale, *detail, palette))
        .find(|segments| segments_width(segments) <= width)
        .unwrap_or_else(|| pool_segments(pools, *stale, LAST_DETAIL, palette))
}

fn meter_segments(
    meter: &AgentMeter,
    name_width: usize,
    detail: Detail,
    palette: &Palette,
) -> Segments {
    let grey = Style::default().fg(palette.overlay0);
    let mut segments = vec![(
        format!("{:<name_width$} ", meter.agent.id()),
        Style::default()
            .fg(palette.text)
            .add_modifier(Modifier::BOLD),
    )];
    match &meter.view {
        MeterView::Ready { pools, stale } => {
            segments.extend(pool_segments(pools, *stale, detail, palette));
        }
        MeterView::SignedOut => {
            segments.push(("log in".to_owned(), Style::default().fg(palette.accent)));
        }
        MeterView::NotInstalled | MeterView::Empty => segments.push(("n/a".to_owned(), grey)),
    }
    segments
}

/// One agent's part of a footer row, so a click can be traced back to the agent.
pub(super) struct MeterText {
    /// `None` for separators and the placeholder.
    pub(super) agent: Option<QuotaAgent>,
    pub(super) segments: Segments,
}

/// Lays the shown meters out in `width` columns and at most `rows` rows. Agents that are not
/// installed take no space; with every meter hidden there is nothing to draw.
pub(super) fn meter_rows(
    meters: &[&AgentMeter],
    width: u16,
    rows: u16,
    palette: &Palette,
) -> Vec<Vec<MeterText>> {
    if meters.is_empty() {
        return Vec::new();
    }
    let meters = meters
        .iter()
        .copied()
        .filter(|meter| meter.view != MeterView::NotInstalled)
        .collect::<Vec<_>>();
    if meters.iter().all(|meter| meter.view == MeterView::Empty) {
        return vec![vec![MeterText {
            agent: None,
            segments: vec![(
                "quota: n/a".to_owned(),
                Style::default().fg(palette.overlay0),
            )],
        }]];
    }
    if rows > 1 && meters.len() <= usize::from(rows) {
        let name_width = meters
            .iter()
            .map(|meter| meter.agent.id().len())
            .max()
            .unwrap_or_default();
        return meters
            .into_iter()
            .map(|meter| {
                let at = |detail: Detail| meter_segments(meter, name_width, detail, palette);
                let segments = DETAILS
                    .into_iter()
                    .map(at)
                    .find(|segments| segments_width(segments) <= width)
                    .unwrap_or_else(|| at(LAST_DETAIL));
                vec![MeterText {
                    agent: Some(meter.agent),
                    segments,
                }]
            })
            .collect();
    }
    let line = |detail: Detail, with_empty: bool| {
        let mut line = Vec::new();
        for meter in &meters {
            if !with_empty && meter.view == MeterView::Empty {
                continue;
            }
            if !line.is_empty() {
                line.push(MeterText {
                    agent: None,
                    segments: vec![(" │ ".to_owned(), Style::default().fg(palette.surface1))],
                });
            }
            line.push(MeterText {
                agent: Some(meter.agent),
                segments: meter_segments(meter, 0, detail, palette),
            });
        }
        line
    };
    let fits = |line: &Vec<MeterText>| {
        line.iter()
            .map(|part| segments_width(&part.segments))
            .fold(0, u16::saturating_add)
            <= width
    };
    // A bare `n/a` is drawn only next to full detail; it goes before anything real does.
    vec![std::iter::once(line(DETAILS[0], true))
        .chain(DETAILS.into_iter().map(|detail| line(detail, false)))
        .find(fits)
        .unwrap_or_else(|| line(LAST_DETAIL, false))]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clock(now_epoch: i64, utc_offset_secs: i32) -> QuotaClock {
        QuotaClock {
            now_epoch,
            utc_offset_secs,
        }
    }

    // 2025-11-24 (a Monday) 12:00:00 UTC.
    const NOON: i64 = 1_763_985_600;

    #[test]
    fn quota_path_is_the_override_or_home_cache_never_xdg() {
        assert_eq!(
            quota_path_from(Some("/tmp/q.json".into()), Some("/home/u".into())),
            Some(PathBuf::from("/tmp/q.json"))
        );
        assert_eq!(
            quota_path_from(None, Some("/home/u".into())),
            Some(PathBuf::from("/home/u/.cache/herdr/quota.json"))
        );
        assert_eq!(
            quota_path_from(Some("relative.json".into()), Some("/home/u".into())),
            Some(PathBuf::from("/home/u/.cache/herdr/quota.json"))
        );
        assert_eq!(quota_path_from(None, None), None);
    }

    #[test]
    fn parses_a_full_file() {
        let reading = parse_quota(
            r#"{"five_hour":{"pct":48.0,"resets_at":1763989200},
                "seven_day":{"pct":22,"resets_at":1764400000},"updated_at":1763985000,"extra":1}"#,
        )
        .expect("reading");
        assert_eq!(
            reading.five_hour,
            Some(QuotaWindow {
                percent: 48.0,
                resets_at: Some(1_763_989_200)
            })
        );
        assert_eq!(reading.seven_day.map(|w| w.percent), Some(22.0));
        assert_eq!(reading.updated_at, Some(1_763_985_000));
    }

    #[test]
    fn tolerates_missing_and_malformed_fields() {
        let only_week = parse_quota(r#"{"seven_day":{"pct":10}}"#).expect("reading");
        assert_eq!(only_week.five_hour, None);
        assert_eq!(
            only_week.seven_day,
            Some(QuotaWindow {
                percent: 10.0,
                resets_at: None
            })
        );
        assert_eq!(only_week.updated_at, None);
        // A window without a usable pct is skipped, the other one survives.
        let mixed =
            parse_quota(r#"{"five_hour":{"pct":"lots"},"seven_day":{"pct":150}}"#).expect("mix");
        assert_eq!(mixed.five_hour, None);
        assert_eq!(mixed.seven_day.map(|w| w.percent), Some(100.0));
        for bad in [
            "",
            "{",
            "[]",
            "null",
            r#"{"updated_at":1}"#,
            r#"{"five_hour":3}"#,
        ] {
            assert_eq!(parse_quota(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn reset_is_clock_time_today_and_weekday_otherwise() {
        // UTC+2: noon UTC is 14:00 local, still Monday.
        let local = clock(NOON, 2 * 3600);
        assert_eq!(
            format_reset(NOON + 20 * 60, local).as_deref(),
            Some("14:20")
        );
        assert_eq!(format_reset(NOON + 86_400, local).as_deref(), Some("Tue"));
        // Local date, not UTC date: 23:00 UTC Monday is already Tuesday at UTC+2.
        assert_eq!(
            format_reset(NOON + 11 * 3600, local).as_deref(),
            Some("Tue")
        );
        // UTC-5: noon UTC is 07:00 Monday; 04:00 UTC Tuesday is 23:00 Monday.
        let west = clock(NOON, -5 * 3600);
        assert_eq!(
            format_reset(NOON + 16 * 3600, west).as_deref(),
            Some("23:00")
        );
    }

    fn claude_reading(
        five_hour: Option<QuotaWindow>,
        seven_day: Option<QuotaWindow>,
        updated_at: Option<i64>,
    ) -> AgentReading {
        AgentReading {
            pools: vec![QuotaPool {
                name: String::new(),
                windows: vec![("5h".into(), five_hour), ("week".into(), seven_day)],
            }],
            updated_at,
        }
    }

    fn claude_view(account: AccountState, reading: Option<&AgentReading>) -> MeterView {
        meter_view(QuotaAgent::Claude, account, reading, clock(NOON, 0))
    }

    #[test]
    fn stale_after_ten_minutes_and_outdated_windows_are_flagged() {
        let five_hour = Some(QuotaWindow {
            percent: 48.4,
            resets_at: Some(NOON + 1200),
        });
        let seven_day = Some(QuotaWindow {
            percent: 22.0,
            resets_at: Some(NOON - 5),
        });
        let reading = claude_reading(five_hour, seven_day, Some(NOON - QUOTA_STALE_AFTER_SECS));
        let MeterView::Ready { pools, stale } = claude_view(AccountState::SignedIn, Some(&reading))
        else {
            panic!("ready");
        };
        assert!(!stale, "exactly ten minutes is still fresh");
        let five_hour = pools[0].windows[0].1.as_ref().expect("5h");
        assert_eq!(
            (five_hour.percent, five_hour.reset.as_deref()),
            (48, Some("12:20"))
        );
        let seven_day = pools[0].windows[1].1.as_ref().expect("week");
        assert!(seven_day.outdated && seven_day.reset.is_none());

        let later = AgentReading {
            updated_at: Some(NOON - QUOTA_STALE_AFTER_SECS - 1),
            ..reading
        };
        assert!(matches!(
            claude_view(AccountState::SignedIn, Some(&later)),
            MeterView::Ready { stale: true, .. }
        ));
    }

    #[test]
    fn current_numbers_win_over_the_account_state_and_old_ones_do_not() {
        let window = Some(QuotaWindow {
            percent: 10.0,
            resets_at: None,
        });
        let fresh = claude_reading(window, None, Some(NOON));
        assert!(matches!(
            claude_view(AccountState::SignedOut, Some(&fresh)),
            MeterView::Ready { stale: false, .. }
        ));
        let old = claude_reading(window, None, Some(NOON - 86_400));
        assert_eq!(
            claude_view(AccountState::SignedOut, Some(&old)),
            MeterView::SignedOut
        );
        assert_eq!(
            claude_view(AccountState::NotInstalled, Some(&old)),
            MeterView::NotInstalled
        );
        assert_eq!(claude_view(AccountState::SignedIn, None), MeterView::Empty);
    }

    #[test]
    fn claude_file_without_a_timestamp_uses_its_modification_time() {
        let path =
            std::env::temp_dir().join(format!("herdr-quota-mtime-{}.json", std::process::id()));
        std::fs::write(&path, r#"{"five_hour":{"pct":30}}"#).expect("write");
        let mtime = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .expect("mtime")
            .duration_since(std::time::UNIX_EPOCH)
            .expect("epoch")
            .as_secs() as i64;
        let reading = read_claude_file(&path).expect("reading");
        assert_eq!(reading.updated_at, Some(mtime));
        assert_eq!(reading.pools[0].windows[1], ("week".to_owned(), None));
        std::fs::write(&path, "not json").expect("write");
        assert_eq!(read_claude_file(&path), None);
        let _ = std::fs::remove_file(&path);
        assert_eq!(read_claude_file(&path), None);
    }

    fn shown(percent: u8, reset: &str) -> Option<WindowView> {
        Some(WindowView {
            percent,
            reset: (!reset.is_empty()).then(|| reset.to_owned()),
            outdated: false,
        })
    }

    fn pool(name: &str, windows: Vec<(&str, Option<WindowView>)>) -> PoolView {
        PoolView {
            name: name.to_owned(),
            windows: windows
                .into_iter()
                .map(|(label, view)| (label.to_owned(), view))
                .collect(),
        }
    }

    fn meter(agent: QuotaAgent, view: MeterView) -> AgentMeter {
        AgentMeter { agent, view }
    }

    fn claude(stale: bool) -> AgentMeter {
        let windows = vec![("5h", shown(48, "14:20")), ("week", shown(22, "Mon"))];
        meter(
            QuotaAgent::Claude,
            MeterView::Ready {
                pools: vec![pool("", windows)],
                stale,
            },
        )
    }

    fn codex() -> AgentMeter {
        meter(
            QuotaAgent::Codex,
            MeterView::Ready {
                pools: vec![pool("", vec![("week", shown(6, "Fri"))])],
                stale: false,
            },
        )
    }

    fn agy() -> AgentMeter {
        meter(
            QuotaAgent::Agy,
            MeterView::Ready {
                pools: vec![
                    pool("gemini", vec![("week", shown(90, ""))]),
                    pool(
                        "claude+gpt",
                        vec![("5h", shown(0, "")), ("week", shown(25, ""))],
                    ),
                ],
                stale: false,
            },
        )
    }

    fn lines(meters: &[AgentMeter], width: u16, rows: u16) -> Vec<String> {
        let meters = meters.iter().collect::<Vec<_>>();
        meter_rows(&meters, width, rows, &Palette::catppuccin())
            .iter()
            .map(|parts| {
                parts
                    .iter()
                    .flat_map(|part| part.segments.iter().map(|(text, _)| text.as_str()))
                    .collect()
            })
            .collect()
    }

    #[test]
    fn one_meter_shrinks_to_fit_the_width() {
        let at = |width| lines(&[claude(false)], width, 1).remove(0);
        assert_eq!(
            at(80),
            "claude 5h ▓▓▓▓░░░░ 48% · 14:20   week ▓▓░░░░░░ 22% · Mon"
        );
        assert_eq!(at(47), "claude 5h ▓▓▓▓░░░░ 48%   week ▓▓░░░░░░ 22%");
        assert_eq!(at(36), "claude 5h ▓▓░░ 48%   week ▓░░░ 22%");
        assert_eq!(at(26), "claude 5h 48%   week 22%");
        assert_eq!(at(20), "claude 5h ▓▓░░ 48%");
        assert_eq!(at(5), "claude 5h 48%");
    }

    #[test]
    fn one_row_holds_every_agent_and_keeps_the_fullest_window_when_tight() {
        let all = [claude(false), codex(), agy()];
        assert_eq!(
            lines(&all, 200, 1),
            [
                "claude 5h ▓▓▓▓░░░░ 48% · 14:20   week ▓▓░░░░░░ 22% · Mon │ \
                 codex week ░░░░░░░░ 6% · Fri │ \
                 agy gemini week ▓▓▓▓▓▓▓░ 90%   claude+gpt 5h ░░░░░░░░ 0%   week ▓▓░░░░░░ 25%"
            ]
        );
        assert_eq!(
            lines(&all, 62, 1),
            ["claude 5h 48% │ codex week 6% │ agy gemini week 90%"]
        );
    }

    #[test]
    fn a_tall_footer_gives_each_agent_an_aligned_row() {
        let all = [claude(false), codex(), agy()];
        let rows = lines(&all, 100, 3);
        assert_eq!(rows.len(), 3);
        assert!(rows[0].starts_with("claude 5h "), "{rows:?}");
        assert!(rows[1].starts_with("codex  week "), "{rows:?}");
        assert!(rows[2].starts_with("agy    gemini week "), "{rows:?}");
        assert_eq!(lines(&all, 100, 2).len(), 1, "too low for one row each");
    }

    #[test]
    fn signed_out_missing_and_unknown_agents_say_so() {
        let out = meter(QuotaAgent::Codex, MeterView::SignedOut);
        let missing = meter(QuotaAgent::Agy, MeterView::NotInstalled);
        let unknown = meter(QuotaAgent::Claude, MeterView::Empty);
        assert_eq!(
            lines(&[unknown.clone(), out, missing.clone()], 80, 1),
            ["claude n/a │ codex log in"]
        );
        assert_eq!(
            lines(&[unknown.clone(), codex()], 20, 1),
            ["codex week ░░░░ 6%"],
            "n/a makes room for numbers"
        );
        assert_eq!(lines(&[unknown, missing.clone()], 80, 1), ["quota: n/a"]);
        assert_eq!(lines(&[missing], 80, 4), ["quota: n/a"]);
        assert!(lines(&[], 80, 1).is_empty(), "every meter is hidden");
    }

    #[test]
    fn stale_numbers_are_grey_and_tagged() {
        let palette = Palette::catppuccin();
        let stale = usage_segments(&claude(true).view, 80, &palette);
        assert_eq!(stale.last().map(|(text, _)| text.as_str()), Some(" stale"));
        assert!(stale
            .iter()
            .all(|(_, style)| style.fg == Some(palette.overlay0)));
        let fresh = usage_segments(&claude(false).view, 80, &palette);
        assert!(fresh
            .iter()
            .any(|(_, style)| style.fg == Some(palette.green)));
    }

    #[test]
    fn a_window_without_a_number_stays_visible() {
        let partial = meter(
            QuotaAgent::Claude,
            MeterView::Ready {
                pools: vec![pool("", vec![("5h", None), ("week", shown(100, ""))])],
                stale: false,
            },
        );
        assert_eq!(
            lines(&[partial], 80, 1),
            ["claude 5h ░░░░░░░░ --   week ▓▓▓▓▓▓▓▓ 100%"]
        );
    }
}
