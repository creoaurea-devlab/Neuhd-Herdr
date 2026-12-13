//! `agent.login`: opens an agent's own sign-in command in a popup.
//!
//! Herdr runs the vendor CLI in a real terminal and nothing else: it never sees, stores, or
//! forwards a password, code, or token. The commands are fixed here, so a request can only
//! choose which agent signs in and whether a browser may be opened.

use super::responses::{encode_error, encode_success};
use crate::api::schema::{AgentLoginParams, LoginAgent, ResponseResult};
use crate::app::popup::PopupGeometry;
use crate::app::App;
use crate::popup_size::PopupSize;

/// The program to look up and the full sign-in command.
fn login_command(agent: LoginAgent, no_browser: bool) -> (&'static str, &'static str) {
    match (agent, no_browser) {
        // Claude Code always prints its sign-in link, so it has no separate flag.
        (LoginAgent::Claude, _) => ("claude", "claude auth login"),
        (LoginAgent::Codex, false) => ("codex", "codex login"),
        (LoginAgent::Codex, true) => ("codex", "codex login --device-auth"),
        (LoginAgent::Agy, false) => ("agy", "agy login"),
        (LoginAgent::Agy, true) => ("agy", "agy login --no-browser"),
    }
}

impl App {
    pub(super) fn handle_agent_login(&mut self, id: String, params: AgentLoginParams) -> String {
        if self.state.popup_pane.is_some() {
            return encode_error(id, "popup_already_open", "close the open popup first");
        }
        let (program, command) = login_command(params.agent, params.no_browser);
        let script = crate::platform::login_popup_command(program, command);
        let opened = self.spawn_popup_shell_command(
            &script,
            crate::integration::home_dir().ok(),
            Vec::new(),
            PopupGeometry {
                // Sign-in links are long; a wide popup breaks them over fewer lines.
                width: Some(PopupSize::Percent(90)),
                height: Some(PopupSize::Percent(80)),
            },
        );
        if let Err(error) = opened {
            return encode_error(id, "login_failed", error.to_string());
        }
        let terminal_id = self
            .state
            .popup_pane
            .as_ref()
            .map(|popup| popup.terminal_id.clone());
        if let Some(terminal) = terminal_id.and_then(|id| self.state.terminals.get_mut(&id)) {
            terminal.manual_label = Some(format!("log in · {program}"));
        }
        encode_success(id, ResponseResult::Ok {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_agent_runs_its_own_login_command() {
        for agent in [LoginAgent::Claude, LoginAgent::Codex, LoginAgent::Agy] {
            for no_browser in [false, true] {
                let (program, command) = login_command(agent, no_browser);
                assert!(command.starts_with(&format!("{program} ")), "{command}");
                assert!(command.contains(" login"), "{command}");
            }
        }
        assert_eq!(
            login_command(LoginAgent::Codex, true).1,
            "codex login --device-auth"
        );
        assert_eq!(
            login_command(LoginAgent::Agy, true).1,
            "agy login --no-browser"
        );
    }
}
