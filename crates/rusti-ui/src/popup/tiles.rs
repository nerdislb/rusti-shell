//! Preserve the original hardware buttons and their picker bindings across edits.
use super::*;
use rusti_core::{
    control::LauncherMode,
    panel::{Control, Panel, Tile, Timer, TimerKind},
};
use rusti_services::notifications::NotificationCommand;

pub(crate) const CONTROLS: &[(Control, &str)] = &[
    (Control::Wifi, "Wi-Fi"),
    (Control::Bluetooth, "Bluetooth"),
    (Control::Quiet, "Quiet mode"),
    (Control::Power, "Power mode"),
    (Control::Caffeine, "Caffeine"),
    (Control::LidAwake, "Lid Awake"),
    (Control::Microphone, "Microphone"),
    (Control::Sound, "Sound"),
    (Control::Overview, "Overview"),
    (Control::Projects, "Projects"),
    (Control::Agents, "Agents"),
    (Control::Files, "Files"),
    (Control::Tasks, "Tasks"),
    (Control::Spaces, "Spaces"),
    (Control::Desk, "Rusti Desk"),
];
pub(crate) const TIMERS: &[(TimerKind, &str)] = &[
    (TimerKind::Focus, "Focus"),
    (TimerKind::Quiet, "Quiet"),
    (TimerKind::Caffeine, "Caffeine"),
];
pub(crate) fn label(control: Control) -> &'static str {
    CONTROLS
        .iter()
        .find(|(key, _)| *key == control)
        .expect("known control")
        .1
}
pub(crate) fn duration(t: &Timer) -> String {
    let kind = TIMERS
        .iter()
        .find(|(k, _)| *k == t.timer)
        .expect("known timer")
        .1;
    match (t.minutes / 60, t.minutes % 60) {
        (0, m) => format!("{kind} · {m} min"),
        (h, 0) => format!("{kind} · {h}h"),
        (h, m) => format!("{kind} · {h}h{m:02}"),
    }
}
fn preset(t: &Timer) -> UiAction {
    let dt = Duration::from_secs(u64::from(t.minutes) * 60);
    match t.timer {
        TimerKind::Focus => UiAction::Focus(Some(true), Some(t.minutes)),
        TimerKind::Quiet => UiAction::Notification(NotificationCommand::EnableDnd(Some(dt))),
        TimerKind::Caffeine => UiAction::Service(ServiceCommand::CaffeineFor(dt)),
    }
}

pub(super) struct Tiles {
    root: GtkBox,
    items: HashMap<Control, gtk4::Widget>,
    mic: (Button, Label),
    sound: (Button, Label),
    overview: (Button, Label),
    tx: async_channel::Sender<UiAction>,
}
impl Tiles {
    pub fn new(
        root: &GtkBox,
        hardware: [(Control, gtk4::Widget); 6],
        tx: &async_channel::Sender<UiAction>,
    ) -> Self {
        use Control::*;
        let mut items = HashMap::from(hardware);
        let mut add = |key, icon, sub, action: UiAction| {
            let (button, _, subtitle) = build_quick_tile(icon, label(key), sub, None);
            let tx = tx.clone();
            button.connect_clicked(move |_| send_ui_action(&tx, action.clone()));
            items.insert(key, button.clone().upcast());
            (button, subtitle)
        };
        let mic = add(
            Microphone,
            "audio-input-microphone-symbolic",
            "Unavailable",
            UiAction::Service(ServiceCommand::ToggleMicMute),
        );
        let sound = add(
            Sound,
            "audio-volume-high-symbolic",
            "Unavailable",
            UiAction::Service(ServiceCommand::ToggleMute),
        );
        let overview = add(
            Overview,
            "view-grid-symbolic",
            "Windows",
            UiAction::ToggleOverview,
        );
        add(
            Agents,
            "system-users-symbolic",
            "Launcher",
            UiAction::OpenLauncher(LauncherMode::Agents),
        );
        add(
            Projects,
            "folder-symbolic",
            "Launcher",
            UiAction::OpenLauncher(LauncherMode::Projects),
        );
        add(
            Files,
            "system-file-manager-symbolic",
            "Launcher",
            UiAction::OpenLauncher(LauncherMode::Files),
        );
        add(
            Tasks,
            "view-list-symbolic",
            "Rusti Desk",
            UiAction::Desk(Some("--tasks")),
        );
        add(
            Spaces,
            "view-paged-symbolic",
            "Rusti Desk",
            UiAction::Desk(Some("--spaces")),
        );
        add(Desk, "view-grid-symbolic", "Today", UiAction::Desk(None));
        debug_assert_eq!(items.len(), CONTROLS.len());
        Self {
            root: root.clone(),
            items,
            mic,
            sound,
            overview,
            tx: tx.clone(),
        }
    }

    pub fn sync_overview(&self, open: bool, allowed: bool) {
        let (button, subtitle) = &self.overview;
        let (detail, hint) = if open {
            ("Close", "Close workspace overview")
        } else if allowed {
            ("Windows", "Open workspace overview")
        } else {
            (
                "Previews off",
                "Workspace overview unavailable while previews are off",
            )
        };
        sync_toggle(button, subtitle, open, None, Some(detail));
        button.set_sensitive(open || allowed);
        if button.tooltip_text().as_deref() != Some(hint) {
            button.set_tooltip_text(Some(hint));
        }
    }

    pub fn sync_audio(&self, state: &ServicesState, has_output: bool) {
        for ((button, sub), muted) in [
            (&self.mic, state.audio.as_ref().and_then(|a| a.mic_muted)),
            (
                &self.sound,
                state.audio.as_ref().filter(|_| has_output).map(|a| a.muted),
            ),
        ] {
            button.set_sensitive(muted.is_some());
            sync_toggle(
                button,
                sub,
                muted == Some(true),
                None,
                Some(match muted {
                    Some(true) => "Muted",
                    Some(false) => "Unmuted",
                    None => "Unavailable",
                }),
            );
        }
    }

    pub fn arrange(&self, panel: &Panel) {
        while let Some(row) = self.root.first_child().and_downcast::<GtkBox>() {
            while let Some(child) = row.first_child() {
                row.remove(&child);
            }
            self.root.remove(&row);
        }
        self.root.set_visible(!panel.tiles.is_empty());
        for pair in panel.tiles.chunks(2) {
            let row = GtkBox::new(Orientation::Horizontal, 6);
            row.set_homogeneous(true);
            row.add_css_class("ie-pair");
            for tile in pair {
                match tile {
                    Tile::Builtin(key) => row.append(&self.items[key]),
                    Tile::Timer(t) => {
                        let sub = duration(t);
                        let (button, _, detail) =
                            build_quick_tile("alarm-symbolic", &t.label, &sub, None);
                        detail.set_max_width_chars(19);
                        button.set_tooltip_text(Some(&format!("{} · Start {sub}", t.label)));
                        button.add_css_class("cc-preset");
                        if t.timer == TimerKind::Quiet {
                            self.items[&Control::Quiet]
                                .bind_property("sensitive", &button, "sensitive")
                                .sync_create()
                                .build();
                        }
                        let tx = self.tx.clone();
                        let action = preset(t);
                        button.connect_clicked(move |_| send_ui_action(&tx, action.clone()));
                        row.append(&button);
                    }
                }
            }
            self.root.append(&row);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timer_duration_fits_even_at_the_limit() {
        let display = |minutes| {
            duration(&Timer {
                timer: TimerKind::Caffeine,
                label: "Read".into(),
                minutes,
            })
        };
        assert_eq!(display(25), "Caffeine · 25 min");
        assert_eq!(display(1439), "Caffeine · 23h59");
        assert_eq!(display(1440), "Caffeine · 24h");
    }
    #[test]
    fn timers_set_absolute_actions_never_toggle() {
        let make = |timer| {
            preset(&Timer {
                timer,
                label: "Reading".into(),
                minutes: 25,
            })
        };
        assert!(matches!(
            make(TimerKind::Focus),
            UiAction::Focus(Some(true), Some(25))
        ));
        assert!(
            matches!(make(TimerKind::Quiet),UiAction::Notification(NotificationCommand::EnableDnd(Some(t))) if t.as_secs()==1500)
        );
        assert!(
            matches!(make(TimerKind::Caffeine),UiAction::Service(ServiceCommand::CaffeineFor(t)) if t.as_secs()==1500)
        );
    }
}
