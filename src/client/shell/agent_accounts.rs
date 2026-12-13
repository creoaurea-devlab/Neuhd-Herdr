//! Agent accounts: which agents are signed in, how much of their limits is used, and which of
//! the footer's meters are shown.
//!
//! The client's timer tick starts each check on its own thread and collects the answer later,
//! so a slow vendor CLI never delays the screen. Only agents whose meter is visible are checked
//! on a schedule; the `logins` settings section checks all of them once. Numbers describe this
//! computer's accounts, while a login runs on the machine whose spaces are open.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use super::agent_quota::{AccountState, AgentReading, ProbeResult, QuotaAgent, QuotaProbe};
use super::footer_quota::{self, AgentMeter, MeterView, QuotaClock, QUOTA_POLL_INTERVAL};
use super::*;

/// Wait after a check that gave no usable answer.
const RETRY_INTERVAL: Duration = Duration::from_secs(3 * 60);
/// Opening the settings section reuses answers younger than this.
const RECENT: Duration = Duration::from_secs(60);

#[derive(Debug, Default)]
struct AgentAccount {
    state: AccountState,
    reading: Option<AgentReading>,
    in_flight: bool,
    checked_at: Option<Instant>,
    /// `None` means as soon as the meter is visible.
    next_check: Option<Instant>,
    /// Check at the next tick even when the meter is hidden.
    requested: bool,
}

/// A login popup opened from here, so the account is checked again when it closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LoginWatch {
    agent: QuotaAgent,
    popup_seen: bool,
}

#[derive(Debug)]
pub(super) struct AgentAccounts {
    /// Usage file written by the Claude status line.
    quota_path: Option<PathBuf>,
    /// `None` runs no command at all, which is how tests get a client.
    probe: Option<QuotaProbe>,
    accounts: [AgentAccount; QuotaAgent::ALL.len()],
    meters: [AgentMeter; QuotaAgent::ALL.len()],
    /// Saved choice by identifier; identifiers this client does not know are kept.
    hidden: Vec<String>,
    result_sender: Sender<(QuotaAgent, ProbeResult)>,
    results: Receiver<(QuotaAgent, ProbeResult)>,
    next_refresh: Option<Instant>,
    login: Option<LoginWatch>,
}

impl AgentAccounts {
    pub(super) fn new(
        saved: Option<&preferences::QuotaMeterPreferences>,
        quota_path: Option<PathBuf>,
        probe: Option<QuotaProbe>,
    ) -> Self {
        let (result_sender, results) = std::sync::mpsc::channel();
        Self {
            quota_path,
            probe,
            accounts: Default::default(),
            meters: QuotaAgent::ALL.map(|agent| AgentMeter {
                agent,
                view: MeterView::default(),
            }),
            hidden: saved.map(|saved| saved.hidden.clone()).unwrap_or_default(),
            result_sender,
            results,
            next_refresh: None,
            login: None,
        }
    }

    /// `None` while every meter is shown, so untouched files stay unchanged.
    pub(super) fn to_preferences(&self) -> Option<preferences::QuotaMeterPreferences> {
        (!self.hidden.is_empty()).then(|| preferences::QuotaMeterPreferences {
            hidden: self.hidden.clone(),
        })
    }

    pub(super) fn shown(&self, agent: QuotaAgent) -> bool {
        !self.hidden.iter().any(|id| id == agent.id())
    }

    /// The meters the footer draws.
    pub(super) fn shown_meters(&self) -> Vec<&AgentMeter> {
        self.meters
            .iter()
            .filter(|meter| self.shown(meter.agent))
            .collect()
    }

    fn request_check(&mut self, agent: QuotaAgent) {
        self.accounts[agent as usize].requested = true;
    }

    fn request_stale_checks(&mut self, now: Instant) {
        for account in &mut self.accounts {
            account.requested |= account
                .checked_at
                .is_none_or(|checked| now.saturating_duration_since(checked) > RECENT);
        }
    }

    /// Follows the endpoint's popup: the one after a login request is the login.
    pub(super) fn popup_changed(&mut self, open: bool) {
        let Some(watch) = self.login.as_mut() else {
            return;
        };
        if open {
            watch.popup_seen = true;
        } else if watch.popup_seen {
            let agent = watch.agent;
            self.login = None;
            self.request_check(agent);
        }
    }

    fn collect_results(&mut self, now: Instant) -> bool {
        let mut any = false;
        while let Ok((agent, result)) = self.results.try_recv() {
            any = true;
            let account = &mut self.accounts[agent as usize];
            account.in_flight = false;
            account.checked_at = Some(now);
            let answered = match result.account {
                AccountState::Unknown => false,
                // Claude's numbers come from its file, not from this check.
                AccountState::SignedIn => result.reading.is_some() || agent == QuotaAgent::Claude,
                AccountState::SignedOut | AccountState::NotInstalled => true,
            };
            let wait = if answered {
                agent.check_interval()
            } else {
                RETRY_INTERVAL
            };
            account.next_check = Some(now + wait);
            if result.account != AccountState::Unknown {
                account.state = result.account;
            }
            match result.account {
                AccountState::SignedOut | AccountState::NotInstalled
                    if agent != QuotaAgent::Claude =>
                {
                    account.reading = None;
                }
                _ if result.reading.is_some() => account.reading = result.reading,
                // A failed check keeps the last numbers; they turn grey with age.
                _ => {}
            }
        }
        any
    }

    fn start_checks(&mut self, now: Instant, meters_visible: bool) -> bool {
        let Some(probe) = self.probe else {
            return false;
        };
        let mut started = false;
        for agent in QuotaAgent::ALL {
            let shown = meters_visible && self.shown(agent);
            let account = &mut self.accounts[agent as usize];
            let due = account.requested
                || (shown && account.next_check.is_none_or(|deadline| now >= deadline));
            if !due || account.in_flight {
                continue;
            }
            account.requested = false;
            let sender = self.result_sender.clone();
            let spawned = std::thread::Builder::new()
                .name("herdr-quota".to_owned())
                .spawn(move || {
                    let _ = sender.send((agent, probe(agent)));
                });
            account.in_flight = spawned.is_ok();
            if spawned.is_err() {
                account.next_check = Some(now + RETRY_INTERVAL);
            }
            started = true;
        }
        started
    }

    /// Collects finished checks, starts due ones, and refreshes the drawn views. Returns
    /// whether anything on screen can have changed.
    fn tick(
        &mut self,
        now: Instant,
        meters_visible: bool,
        settings_open: bool,
        clock: impl FnOnce() -> QuotaClock,
    ) -> bool {
        let collected = self.collect_results(now);
        let started = self.start_checks(now, meters_visible);
        let refresh = (meters_visible || settings_open)
            && self.next_refresh.is_none_or(|deadline| now >= deadline);
        if refresh {
            self.next_refresh = Some(now + QUOTA_POLL_INTERVAL);
            if settings_open || self.shown(QuotaAgent::Claude) {
                self.accounts[QuotaAgent::Claude as usize].reading = self
                    .quota_path
                    .as_deref()
                    .and_then(footer_quota::read_claude_file);
            }
        }
        let mut changed = false;
        if refresh || collected {
            let clock = clock();
            for meter in &mut self.meters {
                let account = &self.accounts[meter.agent as usize];
                let view = footer_quota::meter_view(
                    meter.agent,
                    account.state,
                    account.reading.as_ref(),
                    clock,
                );
                changed |= meter.view != view;
                meter.view = view;
            }
        }
        // The settings section also shows that a check is running.
        changed || (settings_open && (collected || started))
    }

    fn login_view(&self, agent: QuotaAgent) -> LoginView {
        let account = &self.accounts[agent as usize];
        let status = match account.state {
            _ if account.in_flight && account.checked_at.is_none() => LoginStatus::Checking,
            AccountState::Unknown if account.checked_at.is_some() => LoginStatus::NoAnswer,
            AccountState::Unknown => LoginStatus::NotChecked,
            AccountState::NotInstalled => LoginStatus::NotInstalled,
            AccountState::SignedOut => LoginStatus::SignedOut,
            AccountState::SignedIn => LoginStatus::SignedIn,
        };
        LoginView {
            agent,
            status,
            refreshing: account.in_flight,
            meter: self.meters[agent as usize].view.clone(),
            shown: self.shown(agent),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LoginStatus {
    NotChecked,
    Checking,
    NoAnswer,
    NotInstalled,
    SignedOut,
    SignedIn,
}

impl LoginStatus {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::NotChecked => "not checked yet",
            Self::Checking => "checking…",
            Self::NoAnswer => "gave no answer",
            Self::NotInstalled => "not installed",
            Self::SignedOut => "signed out",
            Self::SignedIn => "signed in",
        }
    }
}

/// One agent in the `logins` settings section; the overlay keeps its own copy to draw from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LoginView {
    pub(super) agent: QuotaAgent,
    pub(super) status: LoginStatus,
    pub(super) refreshing: bool,
    pub(super) meter: MeterView,
    pub(super) shown: bool,
}

/// Selectable rows of the `logins` settings section, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LoginRow {
    Login(QuotaAgent),
    ShowMeter(QuotaAgent),
    CheckNow,
    ShowAll,
}

pub(super) const LOGIN_ROWS: [LoginRow; 8] = [
    LoginRow::Login(QuotaAgent::Claude),
    LoginRow::ShowMeter(QuotaAgent::Claude),
    LoginRow::Login(QuotaAgent::Codex),
    LoginRow::ShowMeter(QuotaAgent::Codex),
    LoginRow::Login(QuotaAgent::Agy),
    LoginRow::ShowMeter(QuotaAgent::Agy),
    LoginRow::CheckNow,
    LoginRow::ShowAll,
];

const CHECKING_NOTICE: &str = "checking every agent…";

pub(super) const LOGINS_TITLE: &str = "agent logins and quota meters";

pub(super) fn login_row_label(row: LoginRow, views: &[LoginView]) -> String {
    let view = |agent| views.iter().find(|view: &&LoginView| view.agent == agent);
    match row {
        LoginRow::Login(agent) => match view(agent).map(|view| view.status) {
            Some(LoginStatus::SignedIn) => "log in again or switch account…",
            _ => "log in…",
        }
        .to_owned(),
        LoginRow::ShowMeter(agent) => format!(
            "[{}] show meter in the footer",
            if view(agent).is_none_or(|view| view.shown) {
                "x"
            } else {
                " "
            }
        ),
        LoginRow::CheckNow => "check every agent now".to_owned(),
        LoginRow::ShowAll => "show every meter".to_owned(),
    }
}

impl ClientShellState {
    pub(super) fn login_views(&self) -> Vec<LoginView> {
        QuotaAgent::ALL
            .map(|agent| self.agent_accounts.login_view(agent))
            .to_vec()
    }

    /// Says where a login happens and what the numbers describe when those are two computers.
    pub(super) fn logins_settings_status(&self) -> String {
        if self.login_is_remote() {
            format!(
                "log in runs on {} · meters show this computer's accounts",
                self.active_endpoint_label()
            )
        } else {
            "each agent signs in by itself, in a popup · herdr never sees your password".to_owned()
        }
    }

    /// Whether the server that opens the login popup runs on another computer.
    fn login_is_remote(&self) -> bool {
        self.config.server_is_remote || !self.active_endpoint_id.is_local()
    }

    fn logins_open(&self) -> bool {
        matches!(
            &self.overlay,
            Some(ClientShellOverlay::Settings(settings))
                if settings.section == ClientSettingsSection::Logins
        )
    }

    fn refresh_login_views(&mut self) {
        let views = self.login_views();
        if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
            if settings.notice.as_deref() == Some(CHECKING_NOTICE)
                && views.iter().all(|view| !view.refreshing)
            {
                settings.notice = Some("every agent is checked".to_owned());
            }
            settings.logins = views;
        }
    }

    /// Asks for fresh answers when the settings section opens.
    pub(super) fn logins_section_opened(&mut self, now: Instant) {
        self.agent_accounts.request_stale_checks(now);
    }

    pub(super) fn open_logins(
        &mut self,
        agent: Option<QuotaAgent>,
        outcome: &mut ClientShellInput,
    ) {
        self.open_settings_overlay();
        self.select_settings_section(ClientSettingsSection::Logins, outcome);
        let row = agent.and_then(|agent| {
            LOGIN_ROWS
                .iter()
                .position(|row| *row == LoginRow::Login(agent))
        });
        if let Some(row) = row {
            self.select_settings_choice(row);
        }
    }

    /// Timer work for the meters; never called from render.
    pub(crate) fn tick_agent_accounts(&mut self, now: Instant, outcome: &mut ClientShellInput) {
        let settings_open = self.logins_open();
        let visible = self.footer.visible;
        if !self
            .agent_accounts
            .tick(now, visible, settings_open, QuotaClock::system)
        {
            return;
        }
        if settings_open {
            self.refresh_login_views();
        }
        outcome.repaint = true;
    }

    pub(super) fn set_meter_shown(
        &mut self,
        agent: QuotaAgent,
        shown: bool,
        outcome: &mut ClientShellInput,
    ) {
        super::pane_menu::set_hidden(&mut self.agent_accounts.hidden, agent.id(), !shown);
        self.meters_changed(outcome);
    }

    fn meters_changed(&mut self, outcome: &mut ClientShellInput) {
        self.refresh_login_views();
        self.persist_chrome_preferences(outcome);
        outcome.repaint = true;
    }

    /// Opens the agent's own sign-in command in a popup on the active server.
    pub(super) fn start_agent_login(&mut self, agent: QuotaAgent, outcome: &mut ClientShellInput) {
        let method = crate::api::schema::Method::AgentLogin(crate::api::schema::AgentLoginParams {
            agent: agent.login_agent(),
            // A browser opened on another computer helps nobody.
            no_browser: self.login_is_remote(),
        });
        // The popup takes the screen, so settings close first.
        self.cancel_settings_overlay();
        self.popup_pending = true;
        self.popup_pending_deadline = None;
        if self.push_endpoint_method_with_kind(method, PendingEndpointKind::PopupCommand, outcome) {
            self.agent_accounts.login = Some(LoginWatch {
                agent,
                popup_seen: false,
            });
        } else {
            self.popup_pending = false;
        }
        outcome.repaint = true;
    }

    pub(super) fn apply_login_choice(&mut self, selected: usize, outcome: &mut ClientShellInput) {
        let notice = match LOGIN_ROWS.get(selected).copied() {
            Some(LoginRow::Login(agent)) => {
                self.start_agent_login(agent, outcome);
                return;
            }
            Some(LoginRow::ShowMeter(agent)) => {
                let shown = !self.agent_accounts.shown(agent);
                self.set_meter_shown(agent, shown, outcome);
                format!(
                    "{} meter {}",
                    agent.id(),
                    if shown { "shown" } else { "hidden" }
                )
            }
            Some(LoginRow::CheckNow) => {
                for agent in QuotaAgent::ALL {
                    self.agent_accounts.request_check(agent);
                }
                CHECKING_NOTICE.to_owned()
            }
            Some(LoginRow::ShowAll) => {
                for agent in QuotaAgent::ALL {
                    super::pane_menu::set_hidden(
                        &mut self.agent_accounts.hidden,
                        agent.id(),
                        false,
                    );
                }
                self.meters_changed(outcome);
                "every meter is shown".to_owned()
            }
            None => return,
        };
        if let Some(ClientShellOverlay::Settings(settings)) = self.overlay.as_mut() {
            settings.notice = Some(notice);
        }
        outcome.repaint = true;
    }
}
