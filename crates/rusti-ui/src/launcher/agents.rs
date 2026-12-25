//! Launcher rows for running coding agents.
use super::model::{Item, Target};
use rusti_core::config::AgentsConfig;
use rusti_services::agents::{Agent, AgentList, AgentState, Need};
use std::sync::Arc;

#[derive(Default)]
pub(super) struct Source {
    pub config: AgentsConfig,
    pub list: Arc<AgentList>,
}

impl Source {
    pub fn items(&self, attention: bool) -> Vec<Item> {
        let now = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or_default();
        self.list
            .agents
            .iter()
            .filter(|a| {
                !attention
                    || matches!(
                        a.state,
                        AgentState::Blocked(_) | AgentState::Error | AgentState::Finished
                    )
            })
            .map(|a| item(a, now))
            .collect()
    }

    /// Shown when no row matches.
    pub fn message(&self) -> &'static str {
        if self.config.command.is_empty() {
            "Set agents.command in config.toml to list coding agents"
        } else if !self.list.online {
            "Herdr is not running"
        } else if self.list.agents.is_empty() {
            "No agents are running"
        } else {
            "No results"
        }
    }
}

fn age(since_ms: u64, now_ms: u64) -> Option<String> {
    if since_ms == 0 {
        return None;
    }
    let minutes = now_ms.saturating_sub(since_ms) / 60_000;
    Some(match minutes {
        0 => "just now".into(),
        1..60 => format!("{minutes} min"),
        60..1440 => format!("{} h", minutes / 60),
        _ => format!("{} d", minutes / 1440),
    })
}

fn item(agent: &Agent, now_ms: u64) -> Item {
    let mut app = agent.app_label();
    if agent.helper {
        app.push_str(" helper");
    }
    let name = if agent.name.is_empty() {
        app
    } else {
        format!("{} · {app}", agent.name)
    };
    let mut detail = agent.state.words().to_owned();
    if agent.helpers > 0 {
        let plural = if agent.helpers == 1 { "" } else { "s" };
        detail = format!("{} helper{plural} working", agent.helpers);
        if agent.state != AgentState::Working {
            detail = format!("{} · {detail}", agent.state.words());
        }
    }
    if let Some(age) = age(agent.since_ms, now_ms) {
        detail.push_str(" · ");
        detail.push_str(&age);
    }
    let icon = match agent.state {
        AgentState::Blocked(Need::Permission | Need::SignIn) => "dialog-password-symbolic",
        AgentState::Blocked(_) => "dialog-question-symbolic",
        AgentState::Error => "dialog-error-symbolic",
        AgentState::Finished => "object-select-symbolic",
        AgentState::Working => "content-loading-symbolic",
        AgentState::Idle => "utilities-terminal-symbolic",
    };
    let mut row = Item::new(&name, &detail, icon, Target::Agent(agent.address.clone()));
    if !agent.space.is_empty() {
        row.secondary.push(' ');
        row.secondary.push_str(&super::model::fold(&agent.space));
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_say_what_happens_and_for_how_long() {
        let mut agent = Agent {
            space: String::new(),
            address: "t1".into(),
            app: "claude".into(),
            name: "api / 2".into(),
            state: AgentState::Blocked(Need::Permission),
            since_ms: 1_000,
            helper: false,
            helpers: 0,
        };
        agent.space = "Rusti".into();
        let row = item(&agent, 1_000 + 3 * 60_000);
        assert_eq!(
            super::super::model::matches(std::slice::from_ref(&row), "rusti"),
            [0]
        );
        assert_eq!(row.name, "api / 2 · Claude");
        assert_eq!(row.detail, "Waiting for permission · 3 min");
        // A clock that runs behind herdr-core must not wrap around.
        assert_eq!(item(&agent, 0).detail, "Waiting for permission · just now");
        agent.state = AgentState::Working;
        agent.helpers = 2;
        agent.name.clear();
        agent.since_ms = 0;
        let row = item(&agent, 9);
        assert_eq!((&*row.name, &*row.detail), ("Claude", "2 helpers working"));
        agent.helpers = 1;
        agent.state = AgentState::Finished;
        agent.since_ms = 1;
        assert_eq!(
            item(&agent, 90 * 60_000).detail,
            "Finished · 1 helper working · 1 h"
        );
    }
}
