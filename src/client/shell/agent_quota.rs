//! Sign-in state and usage limits of the agents Herdr can log in: Claude Code, Codex, and
//! Antigravity (`agy`).
//!
//! Everything comes from the vendor CLIs' own commands, run with a time limit on a background
//! thread, plus one small file for Claude:
//!
//! | Agent  | Signed in?           | Usage                                                   |
//! | ------ | -------------------- | ------------------------------------------------------- |
//! | claude | `claude auth status` | `~/.cache/herdr/quota.json`, written by a status line   |
//! | codex  | `codex app-server`   | `account/rateLimits/read` on that app server            |
//! | agy    | `agy login --status` | `agy usage --json`                                      |
//!
//! No credential file is opened, and account details the commands print (email, organization)
//! are dropped here: only the sign-in state and the percentages leave this module.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::footer_quota::QuotaWindow;

/// Slowest acceptable answer. `agy usage` normally needs about three seconds.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// Command output beyond this is not one of the small answers we ask for.
const OUTPUT_MAX_BYTES: u64 = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum QuotaAgent {
    Claude,
    Codex,
    Agy,
}

impl QuotaAgent {
    pub(super) const ALL: [Self; 3] = [Self::Claude, Self::Codex, Self::Agy];

    /// Stable identifier persisted in client preferences; also the program name.
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }

    pub(super) fn login_agent(self) -> crate::api::schema::LoginAgent {
        match self {
            Self::Claude => crate::api::schema::LoginAgent::Claude,
            Self::Codex => crate::api::schema::LoginAgent::Codex,
            Self::Agy => crate::api::schema::LoginAgent::Agy,
        }
    }

    /// Time between checks. `agy usage` costs several seconds of CPU, so it runs rarely.
    pub(super) fn check_interval(self) -> Duration {
        match self {
            Self::Codex => Duration::from_secs(5 * 60),
            Self::Claude | Self::Agy => Duration::from_secs(15 * 60),
        }
    }

    /// Age after which numbers are drawn grey: a few missed updates.
    pub(super) fn stale_after_secs(self) -> i64 {
        match self {
            Self::Claude => super::footer_quota::QUOTA_STALE_AFTER_SECS,
            Self::Codex => 15 * 60,
            Self::Agy => 45 * 60,
        }
    }
}

/// What the agent's own status command said.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum AccountState {
    /// Not checked yet, or the check gave no usable answer.
    #[default]
    Unknown,
    NotInstalled,
    SignedOut,
    SignedIn,
}

/// A limit's name (`5h`, `week`, …) with the share already **used**; `None` when the agent
/// reports the limit without a usable number.
pub(super) type NamedWindow = (String, Option<QuotaWindow>);

/// Limits that share one allowance. Claude and Codex have a single unnamed pool; agy has one
/// per model family.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct QuotaPool {
    pub(super) name: String,
    pub(super) windows: Vec<NamedWindow>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct AgentReading {
    pub(super) pools: Vec<QuotaPool>,
    pub(super) updated_at: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct ProbeResult {
    pub(super) account: AccountState,
    /// `None` when the agent gave no numbers; the caller keeps its last ones.
    pub(super) reading: Option<AgentReading>,
}

impl ProbeResult {
    fn account(account: AccountState) -> Self {
        Self {
            account,
            reading: None,
        }
    }
}

/// Asks one agent. Injected into the client, so tests never start a real CLI.
pub(super) type QuotaProbe = fn(QuotaAgent) -> ProbeResult;

/// The probe used by a real client. Blocks for up to [`COMMAND_TIMEOUT`] per command, so it
/// belongs on its own thread.
pub(super) fn probe(agent: QuotaAgent) -> ProbeResult {
    let Some(program) = find_program(agent.id()) else {
        return ProbeResult::account(AccountState::NotInstalled);
    };
    match agent {
        QuotaAgent::Claude => ProbeResult::account(
            run(&program, &["auth", "status"])
                .map_or(AccountState::Unknown, |output| claude_account(&output.text)),
        ),
        QuotaAgent::Codex => probe_codex(&program),
        QuotaAgent::Agy => probe_agy(&program),
    }
}

fn probe_agy(program: &std::path::Path) -> ProbeResult {
    match run(program, &["login", "--status"]) {
        None => return ProbeResult::default(),
        Some(output) if !output.success => {
            return ProbeResult::account(AccountState::SignedOut);
        }
        Some(_) => {}
    }
    ProbeResult {
        account: AccountState::SignedIn,
        reading: run(program, &["usage", "--json"])
            .and_then(|output| parse_agy_usage(&output.text))
            .map(stamped),
    }
}

/// `codex app-server` speaks JSON-RPC over stdio, one message per line.
fn probe_codex(program: &std::path::Path) -> ProbeResult {
    let mut command = command(program, &["app-server"]);
    command.stdin(Stdio::piped());
    let Ok(mut child) = command.spawn() else {
        return ProbeResult::default();
    };
    let answer = ask_codex(&mut child);
    // Its input is closed by now, which ends the app server; `kill` is for one that hangs.
    let deadline = Instant::now() + Duration::from_secs(2);
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    match answer.as_deref().map(parse_codex_answer) {
        Some(mut result) => {
            result.reading = result.reading.map(stamped);
            result
        }
        None => ProbeResult::default(),
    }
}

const CODEX_RATE_LIMITS_ID: u64 = 2;

fn ask_codex(child: &mut Child) -> Option<String> {
    let mut stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;
    let (sender, lines) = std::sync::mpsc::channel();
    // Ends when the child is killed and its stdout closes, or when nobody listens any more.
    std::thread::spawn(move || {
        for line in BufReader::new(stdout.take(OUTPUT_MAX_BYTES)).lines() {
            let Ok(line) = line else { break };
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    let wait_for = |id: u64| loop {
        let line = lines
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok()?;
        let answers = serde_json::from_str::<Value>(&line)
            .ok()
            .and_then(|message| message.get("id")?.as_u64())
            == Some(id);
        if answers {
            return Some(line);
        }
    };
    let hello = serde_json::json!({"id": 1, "method": "initialize", "params": {
        "clientInfo": {"name": "herdr", "title": "Herdr", "version": env!("CARGO_PKG_VERSION")}
    }});
    writeln!(stdin, "{hello}").ok()?;
    wait_for(1)?;
    let ready = serde_json::json!({"method": "initialized"});
    let ask = serde_json::json!({"id": CODEX_RATE_LIMITS_ID, "method": "account/rateLimits/read"});
    writeln!(stdin, "{ready}\n{ask}").ok()?;
    wait_for(CODEX_RATE_LIMITS_ID)
}

fn claude_account(text: &str) -> AccountState {
    match serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|status| status.get("loggedIn")?.as_bool())
    {
        Some(true) => AccountState::SignedIn,
        Some(false) => AccountState::SignedOut,
        None => AccountState::Unknown,
    }
}

fn used_percent(value: f64) -> Option<f64> {
    value.is_finite().then(|| value.clamp(0.0, 100.0))
}

/// `5h`, `week`, or the plain length of any other window.
fn window_label(minutes: u64) -> String {
    match minutes {
        10_080 => "week".to_owned(),
        _ if minutes >= 1440 && minutes.is_multiple_of(1440) => format!("{}d", minutes / 1440),
        _ if minutes >= 60 && minutes.is_multiple_of(60) => format!("{}h", minutes / 60),
        _ => format!("{minutes}m"),
    }
}

fn codex_window(value: Option<&Value>) -> Option<NamedWindow> {
    let value = value?;
    let percent = used_percent(value.get("usedPercent")?.as_f64()?)?;
    let label = value
        .get("windowDurationMins")
        .and_then(Value::as_u64)
        .map_or_else(|| "limit".to_owned(), window_label);
    let resets_at = value.get("resetsAt").and_then(Value::as_i64);
    Some((label, Some(QuotaWindow { percent, resets_at })))
}

fn parse_codex_answer(line: &str) -> ProbeResult {
    let Ok(message) = serde_json::from_str::<Value>(line) else {
        return ProbeResult::default();
    };
    if let Some(error) = message.get("error") {
        let signed_out = error
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|text| text.contains("authentication required"));
        return ProbeResult::account(if signed_out {
            AccountState::SignedOut
        } else {
            AccountState::Unknown
        });
    }
    let Some(limits) = message.pointer("/result/rateLimits") else {
        return ProbeResult::default();
    };
    let windows = ["primary", "secondary"]
        .into_iter()
        .filter_map(|key| codex_window(limits.get(key)))
        .collect::<Vec<_>>();
    ProbeResult {
        account: AccountState::SignedIn,
        reading: (!windows.is_empty()).then(|| AgentReading {
            pools: vec![QuotaPool {
                name: String::new(),
                windows,
            }],
            updated_at: None,
        }),
    }
}

/// agy groups its models; the third-party group covers Claude and GPT models.
fn agy_pool_name(group: &Value) -> String {
    let name = group
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("models");
    let name = name.to_lowercase();
    let name = name.strip_suffix(" models").unwrap_or(&name);
    name.replace(" and ", "+")
}

/// agy reports the share that is **left**; meters show the share used. A disabled window does
/// not apply at the moment, so it is left out.
fn agy_window(bucket: &Value) -> Option<NamedWindow> {
    if bucket.get("disabled").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let remaining = bucket.get("remaining_fraction")?.as_f64()?;
    let percent = used_percent((1.0 - remaining) * 100.0)?;
    let label = match bucket.get("window").and_then(Value::as_str)? {
        "weekly" => "week",
        other => other,
    };
    let resets_at = bucket
        .get("reset_time")
        .and_then(Value::as_str)
        .and_then(|text| {
            time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()
        })
        .map(time::OffsetDateTime::unix_timestamp);
    Some((label.to_owned(), Some(QuotaWindow { percent, resets_at })))
}

fn parse_agy_usage(text: &str) -> Option<AgentReading> {
    let value = serde_json::from_str::<Value>(text).ok()?;
    let pools = value
        .pointer("/command/data/groups")?
        .as_array()?
        .iter()
        .filter_map(|group| {
            let mut windows = group
                .get("buckets")?
                .as_array()?
                .iter()
                .filter_map(agy_window)
                .collect::<Vec<_>>();
            // Shortest window first, like the other agents.
            windows.sort_by_key(|(label, _)| label == "week");
            (!windows.is_empty()).then(|| QuotaPool {
                name: agy_pool_name(group),
                windows,
            })
        })
        .collect::<Vec<_>>();
    (!pools.is_empty()).then_some(AgentReading {
        pools,
        updated_at: None,
    })
}

fn stamped(reading: AgentReading) -> AgentReading {
    AgentReading {
        updated_at: Some(time::OffsetDateTime::now_utc().unix_timestamp()),
        ..reading
    }
}

/// Looks on `PATH` and in the usual per-user install folders, which a client started from a
/// desktop launcher may not have on its `PATH`.
fn find_program(name: &str) -> Option<PathBuf> {
    let mut folders = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .unwrap_or_default();
    if let Ok(home) = crate::integration::home_dir() {
        folders.push(home.join(".local").join("bin"));
    }
    folders.push(PathBuf::from("/usr/local/bin"));
    folders.push(PathBuf::from("/opt/homebrew/bin"));
    crate::integration::find_command(name, &folders)
}

fn command(program: &std::path::Path, args: &[&str]) -> std::process::Command {
    let mut command = crate::noninteractive_process::command(program);
    // A neutral folder: an agent must not read some project's settings for a status question.
    command
        .args(args)
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

struct CommandOutput {
    success: bool,
    text: String,
}

/// Runs a short command. `None` when it cannot start, does not finish in time, or prints
/// something other than text.
fn run(program: &std::path::Path, args: &[&str]) -> Option<CommandOutput> {
    run_with_timeout(command(program, args), COMMAND_TIMEOUT)
}

fn run_with_timeout(
    mut command: std::process::Command,
    timeout: Duration,
) -> Option<CommandOutput> {
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        stdout
            .take(OUTPUT_MAX_BYTES)
            .read_to_string(&mut text)
            .ok()
            .map(|_| text)
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    Some(CommandOutput {
        success: status.success(),
        text: reader.join().ok()??,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn used(window: &Option<QuotaWindow>) -> f64 {
        window.as_ref().map_or(-1.0, |window| window.percent)
    }

    #[test]
    fn codex_windows_are_named_by_their_length() {
        let result = parse_codex_answer(
            r#"{"id":2,"result":{"accountId":"x","rateLimits":{
                "primary":{"usedPercent":15,"windowDurationMins":300,"resetsAt":1797697535},
                "secondary":{"usedPercent":140,"windowDurationMins":10080,"resetsAt":null}}}}"#,
        );
        assert_eq!(result.account, AccountState::SignedIn);
        let reading = result.reading.expect("limits");
        assert_eq!(reading.pools.len(), 1);
        let windows = &reading.pools[0].windows;
        assert_eq!((windows[0].0.as_str(), used(&windows[0].1)), ("5h", 15.0));
        assert_eq!(
            (windows[1].0.as_str(), used(&windows[1].1)),
            ("week", 100.0)
        );
        assert_eq!(
            windows[0].1.and_then(|window| window.resets_at),
            Some(1_797_697_535)
        );
        assert_eq!(window_label(1440), "1d");
        assert_eq!(window_label(90), "90m");
    }

    #[test]
    fn codex_errors_and_missing_windows_are_not_numbers() {
        let signed_out = parse_codex_answer(
            r#"{"error":{"code":-32600,"message":"codex account authentication required to read rate limits"},"id":2}"#,
        );
        assert_eq!(signed_out.account, AccountState::SignedOut);
        let offline = parse_codex_answer(r#"{"error":{"message":"network down"},"id":2}"#);
        assert_eq!(offline, ProbeResult::default());
        let empty = parse_codex_answer(r#"{"id":2,"result":{"rateLimits":{"primary":null}}}"#);
        assert_eq!(empty.account, AccountState::SignedIn);
        assert_eq!(empty.reading, None);
        assert_eq!(parse_codex_answer("nonsense"), ProbeResult::default());
    }

    #[test]
    fn agy_reports_what_is_left_and_meters_show_what_is_used() {
        let reading = parse_agy_usage(
            r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[
              {"name":"Gemini Models","buckets":[
                {"window":"weekly","remaining_fraction":0,"reset_time":"2026-12-14T01:44:05Z"},
                {"window":"5h","disabled":true,"remaining_fraction":1}]},
              {"name":"Claude and GPT models","buckets":[
                {"window":"weekly","remaining_fraction":0.75},
                {"window":"5h","remaining_fraction":1}]}]}}}"#,
        )
        .expect("usage");
        let names = reading
            .pools
            .iter()
            .map(|pool| pool.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["gemini", "claude+gpt"]);
        let gemini = &reading.pools[0].windows;
        assert_eq!(gemini.len(), 1, "a disabled window does not apply");
        assert_eq!((gemini[0].0.as_str(), used(&gemini[0].1)), ("week", 100.0));
        assert_eq!(
            gemini[0].1.and_then(|window| window.resets_at),
            Some(1_797_212_645)
        );
        let other = &reading.pools[1].windows;
        assert_eq!((other[0].0.as_str(), used(&other[0].1)), ("5h", 0.0));
        assert_eq!((other[1].0.as_str(), used(&other[1].1)), ("week", 25.0));

        for bad in ["", "{}", r#"{"command":{"data":{"groups":[]}}}"#] {
            assert_eq!(parse_agy_usage(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn claude_status_is_read_from_the_logged_in_flag_only() {
        assert_eq!(
            claude_account(r#"{"loggedIn":true,"email":"a@b.c"}"#),
            AccountState::SignedIn
        );
        assert_eq!(
            claude_account(r#"{"loggedIn":false}"#),
            AccountState::SignedOut
        );
        assert_eq!(claude_account("Not logged in"), AccountState::Unknown);
    }

    #[cfg(unix)]
    #[test]
    fn a_command_that_hangs_is_stopped_at_the_time_limit() {
        let shell = std::path::Path::new("/bin/sh");
        let started = Instant::now();
        assert!(run_with_timeout(
            command(shell, &["-c", "sleep 20"]),
            Duration::from_millis(100)
        )
        .is_none());
        assert!(started.elapsed() < Duration::from_secs(10));

        let output = run(shell, &["-c", "echo hi; exit 3"]).expect("output");
        assert_eq!((output.success, output.text.as_str()), (false, "hi\n"));
    }
}
