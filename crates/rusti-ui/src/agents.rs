//! Coding agents in the bar, and the owner of the background source.
use std::sync::Arc;

use async_channel::{Receiver, Sender};
use gtk4::{Align, Box as GtkBox, Button, Image, Label, Orientation, prelude::*};
use rusti_core::config::AgentsConfig;
use rusti_core::control::AgentCounts;
use rusti_services::agents::{self, AgentList, AgentUpdate};
use rusti_services::notifications::NotificationClient;
use tokio::{runtime::Handle, task::JoinHandle};

use crate::bar::{DockPage, UiAction};

/// At most one child process, shared by every bar and the launcher.
pub(crate) struct Hub {
    runtime: Handle,
    client: NotificationClient,
    tx: Sender<AgentUpdate>,
    config: AgentsConfig,
    generation: u64,
    task: Option<JoinHandle<()>>,
    list: Arc<AgentList>,
}

impl Hub {
    pub fn new(
        runtime: Handle,
        client: NotificationClient,
        config: &AgentsConfig,
    ) -> (Self, Receiver<AgentUpdate>) {
        let (tx, rx) = async_channel::bounded(4);
        let mut hub = Self {
            runtime,
            client,
            tx,
            config: AgentsConfig::default(),
            generation: 0,
            task: None,
            list: Arc::default(),
        };
        hub.sync(config);
        (hub, rx)
    }

    /// Restarts the source only when a setting that it uses has changed.
    pub fn sync(&mut self, config: &AgentsConfig) {
        let same = self.config.command == config.command
            && self.config.socket == config.socket
            && self.config.notify == config.notify;
        self.config = config.clone();
        if same {
            return;
        }
        self.stop();
        if self.enabled() {
            self.task = Some(self.runtime.spawn(agents::run(
                config.clone(),
                self.client.clone(),
                self.generation,
                self.tx.clone(),
            )));
        }
    }

    /// Aborting the task drops the child handle, which kills and reaps the process.
    pub fn stop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.generation = self.generation.wrapping_add(1);
        self.list = Arc::default();
    }

    pub fn receive(&mut self, (generation, list): AgentUpdate) -> bool {
        let current = generation == self.generation;
        if current {
            self.list = list;
        }
        current
    }

    pub fn enabled(&self) -> bool {
        !self.config.command.is_empty()
    }

    pub fn config(&self) -> &AgentsConfig {
        &self.config
    }

    pub fn list(&self) -> &Arc<AgentList> {
        &self.list
    }

    pub fn counts(&self) -> Option<AgentCounts> {
        self.enabled().then(|| self.list.counts())
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Number and style of the most urgent group, or `None` without agents.
pub(crate) fn badge(counts: AgentCounts) -> Option<(usize, &'static str)> {
    [
        (counts.blocked, "state-warning"),
        (counts.error, "state-critical"),
        (counts.finished, "state-new"),
        (counts.working, "state-working"),
        (counts.idle, "state-stale"),
    ]
    .into_iter()
    .find(|(count, _)| *count > 0)
}

fn tooltip(counts: AgentCounts) -> String {
    let mut text = "Agents".to_owned();
    for (count, words) in [
        (counts.blocked, "waiting for you"),
        (counts.error, "stopped with an error"),
        (counts.finished, "finished"),
        (counts.working, "working"),
        (counts.idle, "idle"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    {
        text.push_str(&format!("\n{count} {words}"));
    }
    text
}

pub(crate) struct BarView {
    pub button: Button,
    count: Label,
    dock: bool,
}

impl BarView {
    pub fn new(tx: &Sender<UiAction>, dock: Option<u64>) -> Self {
        let content = GtkBox::new(Orientation::Vertical, 0);
        content.set_halign(Align::Center);
        let icon = Image::from_icon_name("utilities-terminal-symbolic");
        icon.set_pixel_size(14);
        let count = Label::new(None);
        content.append(&icon);
        content.append(&count);
        let button = Button::builder()
            .child(&content)
            .has_frame(false)
            .focusable(false)
            .halign(Align::Center)
            .visible(false)
            .build();
        let tx = tx.clone();
        button.connect_clicked(move |_| {
            let action = match dock {
                Some(instance) => UiAction::DockPage(instance, DockPage::AppAgents),
                None => UiAction::OpenLauncher(rusti_core::control::LauncherMode::Agents),
            };
            if tx.try_send(action).is_err() {
                tracing::warn!("failed to queue UI action from agents module");
            }
        });
        Self {
            button,
            count,
            dock: dock.is_some(),
        }
    }

    pub fn update(&self, list: &AgentList) {
        let counts = list.counts();
        let Some((count, state)) = badge(counts) else {
            self.button.set_visible(false);
            return;
        };
        if count > 99 {
            self.count.set_label("99+");
        } else {
            self.count.set_label(&count.to_string());
        }
        self.button
            .set_css_classes(&["pill-btn", "custom-widget", "agents-btn", state]);
        if self.dock {
            self.button.add_css_class("ember-next-page");
        }
        crate::access::label(&self.button, &format!("Agents · {}", tooltip(counts)));
        self.button.set_tooltip_text(Some(&tooltip(counts)));
        self.button.set_visible(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badge_counts_the_most_urgent_group_only() {
        let mut counts = AgentCounts {
            blocked: 1,
            error: 2,
            finished: 3,
            working: 4,
            idle: 5,
        };
        assert_eq!(
            tooltip(counts),
            "Agents\n1 waiting for you\n2 stopped with an error\n3 finished\n4 working\n5 idle"
        );
        assert_eq!(badge(counts), Some((1, "state-warning")));
        counts.blocked = 0;
        assert_eq!(badge(counts), Some((2, "state-critical")));
        counts.error = 0;
        assert_eq!(badge(counts), Some((3, "state-new")));
        counts.finished = 0;
        assert_eq!(badge(counts), Some((4, "state-working")));
        counts.working = 0;
        assert_eq!(badge(counts), Some((5, "state-stale")));
        assert_eq!(badge(AgentCounts::default()), None);
    }
}
