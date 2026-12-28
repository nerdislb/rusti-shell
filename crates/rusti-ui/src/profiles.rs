//! Window snapshots, not process names, own the automatic requests.
//! No commands, window titles, or per-app activity log.
use crate::launcher::folders;
use rusti_core::control::DesktopStatus;
use rusti_umbriel::CompositorState;
use std::{
    collections::HashSet,
    fs::File,
    io::{ErrorKind, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    time::{Duration, Instant},
};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    app: String,
    enabled: bool,
    background: bool,
    hide_bar: bool,
    quiet: bool,
    awake: bool,
    private: bool,
}

#[derive(Default, Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) struct Effects {
    pub count: usize,
    pub hide_bar: bool,
    pub quiet: bool,
    pub awake: bool,
    pub private: bool,
}

#[derive(Default)]
pub(crate) struct Profiles {
    rules: Vec<Rule>,
    invalid: bool,
    pub effects: Effects,
    manually_hidden: bool,
    reveal: bool,
    pub focus: bool,
    pub deadline: Option<Instant>,
    pub focus_duration: Option<Duration>,
}

fn parse(data: &[u8]) -> Result<Vec<Rule>, &'static str> {
    let rules: Vec<Rule> = serde_json::from_slice(data).map_err(|_| "Invalid desktop profiles")?;
    let mut ids = HashSet::new();
    if rules.len() > 64
        || rules.iter().any(|r| {
            r.app.is_empty()
                || r.app.len() > 128
                || !r
                    .app
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
                || !ids.insert(r.app.to_ascii_lowercase())
                || !(r.hide_bar || r.quiet || r.awake || r.private)
        })
    {
        return Err("Invalid or duplicate desktop profile");
    }
    Ok(rules)
}

fn load() -> Result<Vec<Rule>, &'static str> {
    let dir = folders::state_dir();
    match dir.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
        Err(_) => return Err("Profile folder unavailable"),
        Ok(_) => {}
    }
    if !folders::check_directory(&dir, false)
        || !dir.metadata().is_ok_and(|m| {
            m.is_dir() && m.uid() == rustix::process::geteuid().as_raw() && m.mode() & 0o022 == 0
        })
    {
        return Err("Unsafe desktop profile folder");
    }
    let file = match File::options()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(dir.join("desk-profiles.json"))
    {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(vec![]),
        Err(_) => return Err("Cannot read desktop profiles"),
        Ok(f) => f,
    };
    if !file.metadata().is_ok_and(|m| {
        m.is_file()
            && m.uid() == rustix::process::geteuid().as_raw()
            && m.nlink() == 1
            && m.mode() & 0o077 == 0
            && m.len() <= 65536
    }) {
        return Err("Unsafe desktop profile file");
    }
    let mut bytes = Vec::new();
    file.take(65537)
        .read_to_end(&mut bytes)
        .map_err(|_| "Cannot read desktop profiles")?;
    if bytes.len() > 65536 {
        return Err("Desktop profiles too large");
    }
    parse(&bytes)
}

impl Profiles {
    pub fn new() -> Self {
        let mut state = Self::default();
        if let Err(error) = state.reload() {
            tracing::warn!(
                error,
                "Privacy protection active until profiles can be loaded"
            );
        }
        state
    }

    pub fn reload(&mut self) -> Result<(), &'static str> {
        let result = load();
        self.invalid = result.is_err();
        self.rules = result?;
        Ok(())
    }

    pub fn update(&mut self, compositor: &CompositorState) {
        let active = compositor
            .globally_focused_window()
            .filter(|w| w.visible && !w.minimized);
        let mut effects = Effects::default();
        for r in self.rules.iter().filter(|r| r.enabled) {
            let matches = if r.background {
                compositor
                    .windows()
                    .iter()
                    .any(|w| w.app_id.eq_ignore_ascii_case(&r.app))
            } else {
                active.is_some_and(|w| w.app_id.eq_ignore_ascii_case(&r.app))
            };
            if matches {
                effects.count += 1;
                effects.hide_bar |= r.hide_bar;
                effects.quiet |= r.quiet;
                effects.awake |= r.awake;
                effects.private |= r.private;
            }
        }
        if !effects.hide_bar {
            self.reveal = false;
        }
        self.effects = effects;
    }

    pub fn toggle_bar(&mut self) {
        self.manually_hidden = self.bar_visible();
        self.reveal = !self.manually_hidden && self.effects.hide_bar;
    }

    pub fn bar_visible(&self) -> bool {
        !self.manually_hidden && (!self.effects.hide_bar || self.reveal)
    }

    pub fn quiet(&self) -> bool {
        self.focus || self.effects.quiet
    }
    pub fn private(&self) -> bool {
        self.invalid || self.focus || self.effects.private
    }
    pub fn invalid(&self) -> bool {
        self.invalid
    }

    pub fn set_focus(
        &mut self,
        enabled: Option<bool>,
        minutes: Option<u16>,
    ) -> Result<Option<Duration>, &'static str> {
        if minutes.is_some() && (enabled != Some(true) || !matches!(minutes, Some(1..=1440))) {
            return Err("Focus duration requires on and 1 to 1440 minutes");
        }
        let duration = minutes.map(|m| Duration::from_secs(u64::from(m) * 60));
        self.focus = enabled.unwrap_or(!self.focus);
        self.focus_duration = duration;
        self.deadline = duration.map(|d| Instant::now() + d);
        Ok(duration)
    }

    pub fn status(&self, presenting: bool, window_previews_allowed: bool) -> DesktopStatus {
        DesktopStatus {
            focus: self.focus,
            remaining_secs: self
                .deadline
                .map(|end| end.saturating_duration_since(Instant::now()).as_secs()),
            bar_visible: self.bar_visible(),
            active_profiles: self.effects.count,
            enabled_profiles: self.rules.iter().filter(|r| r.enabled).count(),
            quiet_requested: self.quiet(),
            awake_requested: self.effects.awake,
            calendar_private: self.private() || presenting,
            window_previews_allowed,
            profiles_error: self.invalid,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusti_umbriel::{UmbrielEvent, Window, Workspace};

    fn test_profiles() -> Profiles {
        let rules=parse(br#"[
        {"app":"game","enabled":true,"background":false,"hide_bar":true,"quiet":true,"awake":false,"private":false},
        {"app":"video","enabled":true,"background":true,"hide_bar":false,"quiet":false,"awake":true,"private":true}]"#).expect("rules");
        Profiles {
            rules,
            ..Default::default()
        }
    }

    fn state(apps: &[&str], focused: &str) -> CompositorState {
        let mut state = CompositorState::new();
        state.apply_event(UmbrielEvent::Workspaces(vec![Workspace {
            id: focused.into(),
            focused: true,
            ..Default::default()
        }]));
        state.apply_event(UmbrielEvent::Windows(
            apps.iter()
                .map(|app| Window {
                    app_id: app.to_string(),
                    workspace: app.to_string(),
                    focused: true,
                    visible: true,
                    ..Default::default()
                })
                .collect(),
        ));
        state
    }

    #[test]
    fn exact_global_focus_overlapping_windows_and_crash() {
        let mut p = test_profiles();
        p.update(&state(&["game", "video", "video"], "GAME"));
        assert_eq!(p.effects.count, 1);
        assert!(p.effects.awake && p.bar_visible());
        p.update(&state(&["GAME", "video"], "GAME"));
        assert_eq!(p.effects.count, 2);
        assert!(p.quiet() && p.private() && !p.bar_visible());
        p.update(&state(&["game", "video", "edit"], "edit"));
        assert!(p.bar_visible() && !p.quiet() && p.private());
        p.update(&state(&["game-helper"], "game-helper"));
        assert_eq!(p.effects, Effects::default());
    }

    #[test]
    fn manual_visibility_survives_repeated_snapshots_and_profile_exit() {
        let mut p = test_profiles();
        let game = state(&["game"], "game");
        p.update(&game);
        assert!(!p.bar_visible());
        p.toggle_bar();
        p.update(&game);
        assert!(p.bar_visible());
        p.toggle_bar();
        p.update(&CompositorState::new());
        assert!(!p.bar_visible());
        p.toggle_bar();
        p.update(&game);
        assert!(!p.bar_visible());
        p.update(&CompositorState::new());
        assert!(p.bar_visible());
    }

    #[test]
    fn focus_and_automatic_rules_end_independently() {
        let mut p = test_profiles();
        p.set_focus(Some(true), Some(25)).expect("timed");
        assert!(p.quiet() && p.private() && p.bar_visible());
        assert!(p.set_focus(Some(true), Some(0)).is_err());
        assert!(p.set_focus(Some(false), Some(1)).is_err());
        assert!(p.set_focus(Some(true), Some(1441)).is_err());
        assert!(p.deadline.is_some());
        p.update(&state(&["game"], "game"));
        p.set_focus(None, None).expect("off");
        assert!(p.quiet() && !p.private() && p.deadline.is_none());
        p.update(&CompositorState::new());
        assert!(!p.quiet());
        assert!(p.status(true, false).calendar_private);
    }

    #[test]
    fn profiles_reject_ambiguous_ids_and_executable_fields() {
        let rule = serde_json::json!({"app":"mpv","enabled":true,"background":false,"hide_bar":false,"quiet":false,"awake":true,"private":false});
        let mut other = rule.clone();
        other["app"] = "MPV".into();
        assert!(parse(serde_json::json!([rule, other]).to_string().as_bytes()).is_err());
        other["app"] = "*".into();
        assert!(parse(serde_json::json!([other]).to_string().as_bytes()).is_err());
        other["app"] = "test".into();
        other["exec"] = "anything".into();
        assert!(parse(serde_json::json!([other]).to_string().as_bytes()).is_err());
    }
}
