//! Agent logins and quota meters: background checks, hiding, the login request, and the
//! settings section. The checks are fakes; no test starts a real agent.

use super::super::agent_accounts::{LoginRow, LoginStatus, LOGIN_ROWS};
use super::super::agent_quota::{AccountState, AgentReading, ProbeResult, QuotaAgent, QuotaPool};
use super::super::footer_quota::QuotaWindow;
use super::*;
use crate::api::schema::{LoginAgent, Method};
use std::time::{Duration, Instant};

const COLS: u16 = 140;
const ROWS: u16 = 40;

fn signed_in(percent: f64) -> ProbeResult {
    ProbeResult {
        account: AccountState::SignedIn,
        reading: Some(AgentReading {
            pools: vec![QuotaPool {
                name: String::new(),
                windows: vec![(
                    "week".into(),
                    Some(QuotaWindow {
                        percent,
                        resets_at: None,
                    }),
                )],
            }],
            updated_at: None,
        }),
    }
}

/// claude signed in without numbers, codex with numbers, agy signed out.
fn mixed_probe(agent: QuotaAgent) -> ProbeResult {
    match agent {
        QuotaAgent::Claude => ProbeResult {
            account: AccountState::SignedIn,
            reading: None,
        },
        QuotaAgent::Codex => signed_in(37.0),
        QuotaAgent::Agy => ProbeResult {
            account: AccountState::SignedOut,
            reading: None,
        },
    }
}

fn config() -> ClientShellConfig {
    let mut config = ClientShellConfig::from_config(&Config::default());
    config.quota_path = None;
    config.quota_probe = Some(mixed_probe);
    config
}

fn state_with(config: ClientShellConfig) -> ClientShellState {
    let mut state = ClientShellState::new(config);
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(surface());
    state.compose(COLS, ROWS).expect("frame");
    state
}

/// Ticks at `now` until every started check has answered.
fn settle(state: &mut ClientShellState, now: Instant) {
    let give_up = Instant::now() + Duration::from_secs(20);
    loop {
        state.tick_agent_accounts(now, &mut ClientShellInput::default());
        if state.login_views().iter().all(|view| !view.refreshing) {
            return;
        }
        assert!(Instant::now() < give_up, "a fake check never answered");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn statuses(state: &ClientShellState) -> Vec<LoginStatus> {
    state.login_views().iter().map(|view| view.status).collect()
}

fn screen(state: &mut ClientShellState) -> Vec<String> {
    state.set_pane_surface(surface());
    let frame = state.compose(COLS, ROWS).expect("frame").frame;
    frame
        .cells
        .chunks(usize::from(frame.width))
        .map(|row| row.iter().map(|cell| cell.symbol.as_str()).collect())
        .collect()
}

fn footer(state: &mut ClientShellState) -> String {
    screen(state).pop().expect("footer row")
}

fn row_of(row: LoginRow) -> usize {
    LOGIN_ROWS
        .iter()
        .position(|candidate| *candidate == row)
        .expect("row")
}

fn login_requests(actions: &[ClientShellAction]) -> Vec<(LoginAgent, bool)> {
    actions
        .iter()
        .filter_map(|action| match action {
            ClientShellAction::Endpoint { request, .. } => match &request.method {
                Method::AgentLogin(params) => Some((params.agent, params.no_browser)),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

#[test]
fn the_footer_shows_a_meter_per_agent_after_the_first_checks() {
    let mut state = state_with(config());
    assert!(footer(&mut state).contains("quota: n/a"));
    settle(&mut state, Instant::now());
    let last = footer(&mut state);
    assert!(last.contains("claude n/a │ codex week"), "{last:?}");
    assert!(last.contains("37%"), "{last:?}");
    assert!(last.contains("│ agy log in"), "{last:?}");
}

#[test]
fn no_command_runs_unless_the_client_enables_checks() {
    let mut config = config();
    config.quota_probe = None;
    let mut state = state_with(config);
    settle(&mut state, Instant::now());
    assert_eq!(statuses(&state), [LoginStatus::NotChecked; 3]);
}

#[test]
fn checks_repeat_on_their_interval_and_keep_numbers_after_a_failure() {
    let mut state = state_with(config());
    let start = Instant::now();
    settle(&mut state, start);
    state.config.quota_probe = None;

    // Nothing is due one second later.
    let mut quiet = ClientShellInput::default();
    state.tick_agent_accounts(start + Duration::from_secs(1), &mut quiet);
    assert!(state.login_views().iter().all(|view| !view.refreshing));
    assert!(!quiet.repaint);

    // Codex is due after five minutes, the others are not.
    state.tick_agent_accounts(
        start + QuotaAgent::Codex.check_interval(),
        &mut ClientShellInput::default(),
    );
    let refreshing = state
        .login_views()
        .iter()
        .map(|view| view.refreshing)
        .collect::<Vec<_>>();
    assert!(!refreshing[0] && !refreshing[2], "{refreshing:?}");
}

#[test]
fn a_hidden_meter_is_not_drawn_not_checked_and_stays_hidden() {
    let path = std::env::temp_dir().join(format!("herdr-quota-meters-{}.json", std::process::id()));
    std::fs::write(&path, r#"{"quota_meters":{"hidden":["future","codex"]}}"#).expect("seed");
    let mut state = state_with(config().with_preferences_path(path.clone()));
    settle(&mut state, Instant::now());
    assert_eq!(
        statuses(&state),
        [
            LoginStatus::SignedIn,
            LoginStatus::NotChecked,
            LoginStatus::SignedOut
        ]
    );
    assert!(!footer(&mut state).contains("codex"));

    // Hide the other two as well: the footer is empty but still there.
    for agent in [QuotaAgent::Claude, QuotaAgent::Agy] {
        state.set_meter_shown(agent, false, &mut ClientShellInput::default());
    }
    let last = footer(&mut state);
    assert_eq!(last.trim(), "▴", "{last:?}");

    let restored = state_with(config().with_preferences_path(path.clone()));
    assert!(restored.agent_accounts.shown_meters().is_empty());
    let saved = std::fs::read_to_string(&path).expect("preferences");
    assert!(saved.contains("future"), "unknown agents are kept: {saved}");

    // Showing everything again leaves only the identifier this client does not know.
    state.open_logins(None, &mut ClientShellInput::default());
    state.apply_login_choice(row_of(LoginRow::ShowAll), &mut ClientShellInput::default());
    assert_eq!(state.agent_accounts.shown_meters().len(), 3);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_hidden_footer_runs_no_checks() {
    let mut state = state_with(config());
    state.footer.visible = false;
    settle(&mut state, Instant::now());
    assert_eq!(statuses(&state), [LoginStatus::NotChecked; 3]);
}

#[test]
fn the_settings_section_checks_hidden_agents_and_toggles_meters() {
    let mut state = state_with(config());
    state.footer.visible = false;
    let mut outcome = ClientShellInput::default();
    state.open_logins(None, &mut outcome);
    settle(&mut state, Instant::now());
    assert_eq!(
        statuses(&state),
        [
            LoginStatus::SignedIn,
            LoginStatus::SignedIn,
            LoginStatus::SignedOut
        ]
    );
    let text = screen(&mut state).join("\n");
    for expected in [
        "agent logins and quota meters",
        "never sees your password",
        "log in again or switch account…",
        "[x] show meter in the footer",
        "signed out",
        "check every agent now",
        "show every meter",
    ] {
        assert!(text.contains(expected), "{expected:?} in\n{text}");
    }

    state.apply_login_choice(row_of(LoginRow::CheckNow), &mut ClientShellInput::default());
    assert!(screen(&mut state)
        .join("\n")
        .contains("checking every agent…"));
    settle(&mut state, Instant::now());
    assert!(screen(&mut state)
        .join("\n")
        .contains("every agent is checked"));

    // A click on the checkbox hides the meter at once.
    let wanted = row_of(LoginRow::ShowMeter(QuotaAgent::Codex));
    let rect = state
        .hits
        .settings_choices
        .iter()
        .find(|(_, index)| *index == wanted)
        .map(|(rect, _)| *rect)
        .expect("row is visible");
    state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x + 2,
        row: rect.y,
        modifiers: KeyModifiers::empty(),
    })]);
    assert!(!state.agent_accounts.shown(QuotaAgent::Codex));
    let text = screen(&mut state).join("\n");
    assert!(text.contains("[ ] show meter in the footer"), "{text}");
    assert!(text.contains("codex meter hidden"), "{text}");
}

#[test]
fn a_short_screen_scrolls_to_the_selected_login_row() {
    let mut state = state_with(config());
    state.open_logins(None, &mut ClientShellInput::default());
    state.select_settings_choice(row_of(LoginRow::ShowAll));
    state.compose(COLS, 18).expect("short frame");
    assert!(state
        .hits
        .settings_choices
        .iter()
        .any(|(_, index)| *index == row_of(LoginRow::ShowAll)));
}

#[test]
fn clicking_a_meter_opens_its_login_row() {
    let mut state = state_with(config());
    settle(&mut state, Instant::now());
    footer(&mut state);
    let meter = state.hits.footer.meters[QuotaAgent::Agy as usize];
    assert!(!meter.is_empty());
    let mouse = |kind| {
        RawInputEvent::Mouse(MouseEvent {
            kind,
            column: meter.x + 1,
            row: meter.y,
            modifiers: KeyModifiers::empty(),
        })
    };
    state.handle_raw_events(vec![
        mouse(MouseEventKind::Down(MouseButton::Left)),
        mouse(MouseEventKind::Up(MouseButton::Left)),
    ]);
    let Some(ClientShellOverlay::Settings(settings)) = state.overlay.as_ref() else {
        panic!("settings open");
    };
    assert_eq!(settings.section, ClientSettingsSection::Logins);
    assert_eq!(settings.selected, row_of(LoginRow::Login(QuotaAgent::Agy)));
}

#[test]
fn a_login_opens_the_popup_and_checks_again_when_it_closes() {
    let mut state = state_with(config());
    state.agent_accounts =
        super::super::agent_accounts::AgentAccounts::new(None, None, Some(|_| signed_in(5.0)));
    state.footer.visible = false;
    state.open_logins(Some(QuotaAgent::Codex), &mut ClientShellInput::default());
    let outcome = state.handle_input_bytes(b"\r");
    assert_eq!(
        login_requests(&outcome.actions),
        [(LoginAgent::Codex, false)]
    );
    assert!(state.overlay.is_none(), "settings make room for the popup");
    assert!(state.popup_pending);
    settle(&mut state, Instant::now());

    let later = Instant::now() + Duration::from_secs(1);
    state.set_pane_surface(surface_with_popup());
    state.tick_agent_accounts(later, &mut ClientShellInput::default());
    assert!(
        state.login_views().iter().all(|view| !view.refreshing),
        "no check while the login is open"
    );
    state.set_pane_surface(surface());
    state.tick_agent_accounts(later, &mut ClientShellInput::default());
    let refreshed = state
        .login_views()
        .into_iter()
        .filter(|view| view.refreshing)
        .map(|view| view.agent)
        .collect::<Vec<_>>();
    // The fake may already have answered; only codex can have been asked.
    assert!(
        refreshed.is_empty() || refreshed == [QuotaAgent::Codex],
        "{refreshed:?}"
    );
}

#[test]
fn a_login_on_another_computer_asks_for_a_link_instead_of_a_browser() {
    let identity = serde_json::to_string(&("dev@build", "main")).expect("identity");
    let config = config().with_endpoint_preferences(
        std::path::Path::new("/run/herdr/bridge.sock"),
        Some(&identity),
    );
    let mut state = state_with(config);
    let mut outcome = ClientShellInput::default();
    state.start_agent_login(QuotaAgent::Agy, &mut outcome);
    assert_eq!(login_requests(&outcome.actions), [(LoginAgent::Agy, true)]);
    assert!(state.logins_settings_status().contains("log in runs on"));
}

#[test]
fn the_main_menu_opens_the_logins() {
    let mut state = state_with(config());
    let items = super::super::global_menu::global_menu_items(&snapshot());
    let index = items
        .iter()
        .position(|(label, _)| *label == "agent logins")
        .expect("menu item");
    state.activate_global_menu_item(index, &mut ClientShellInput::default());
    assert!(matches!(
        &state.overlay,
        Some(ClientShellOverlay::Settings(settings))
            if settings.section == ClientSettingsSection::Logins
    ));
}
