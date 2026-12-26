use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    process::Command,
    sync::{Mutex, oneshot},
    time::timeout,
};

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

fn mode_text(width: i32, height: i32, mhz: i32) -> String {
    let size = format!("{width}x{height}");
    if mhz == 0 {
        return size;
    }
    let hz = format!("{}.{:03}", mhz / 1000, mhz % 1000);
    format!("{size}@{}", hz.trim_end_matches('0').trim_end_matches('.'))
}

#[derive(Clone, PartialEq)]
pub(super) struct Screen {
    pub name: String,
    key: String,
    identity: String,
    // Current mode first, followed only by advertised alternatives.
    pub modes: Vec<String>,
    pub pos: [i32; 2],
    size: [i32; 2],
}

fn integer(v: &Value) -> Option<i32> {
    i32::try_from(v.as_i64()?)
        .ok()
        .filter(|n| (-100000..=100000).contains(n))
}

fn parse(outputs: &Value, config: &Value) -> Option<Vec<Screen>> {
    let mut screens = Vec::new();
    for o in outputs.as_array()? {
        if !o["enabled"].as_bool()? {
            continue;
        }
        if o["powered"] != true {
            return None;
        }
        let name = o["name"].as_str()?;
        let key = o["config_name"]
            .as_str()
            .filter(|k| config.get(k).is_some())
            .unwrap_or(name);
        if !name.starts_with(|c: char| c.is_ascii_alphanumeric())
            || name.len() > 48
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
            || key.is_empty()
            || key.len() > 512
            || key.chars().any(char::is_control)
        {
            return None;
        }
        if let Some(settings) = config.get(key) {
            let table = settings.as_object()?;
            if let Some(mode) = table.get("mode") {
                mode.as_str()?;
            }
            if let Some(pos) = table.get("position") {
                let [x, y] = pos.as_array()?.as_slice() else {
                    return None;
                };
                integer(x)?;
                integer(y)?;
            }
        }
        let mut current = None;
        let mut modes = Vec::new();
        for m in o["modes"].as_array()? {
            let w = integer(&m["width"])?;
            let h = integer(&m["height"])?;
            let hz = i32::try_from(m["refresh_mhz"].as_u64()?).ok()?;
            if w <= 0 || h <= 0 {
                return None;
            }
            let mode = mode_text(w, h, hz);
            if m["current"].as_bool()? {
                if current.replace(mode).is_some() {
                    return None;
                }
            } else if hz > 0 && !modes.contains(&mode) {
                modes.push(mode);
            }
        }
        let current = current?;
        modes.retain(|m| m != &current);
        modes.insert(0, current);
        let size = &o["logical_size"];
        let pos = &o["position"];
        let size = [integer(&size["width"])?, integer(&size["height"])?];
        if size.iter().any(|&v| v <= 0) {
            return None;
        }
        screens.push(Screen {
            name: name.into(),
            identity: o["config_name"]
                .as_str()
                .filter(|v| !v.is_empty() && v.len() <= 512)
                .unwrap_or(name)
                .into(),
            key: key.into(),
            modes,
            pos: [integer(&pos["x"])?, integer(&pos["y"])?],
            size,
        });
    }
    screens.sort_by_key(|s| s.name.starts_with("eDP-"));
    match screens.as_slice() {
        [_] => {}
        [ext, panel]
            if !ext.name.starts_with("eDP-")
                && panel.name.starts_with("eDP-")
                && ext.key != panel.key => {}
        _ => return None,
    }
    Some(screens)
}

pub(super) fn placements(screens: &[Screen]) -> [[i32; 2]; 4] {
    let [x, y] = screens[1].pos;
    [
        [x, y - screens[0].size[1]],
        [x, y + screens[1].size[1]],
        [x - screens[0].size[0], y],
        [x + screens[1].size[0], y],
    ]
}

// A new popup can open before the old popup's rollback finishes.
static SESSION: Mutex<()> = Mutex::const_new(());
const CONFIRM: Duration = Duration::from_secs(15);

/// The GTK shutdown path has dropped the confirmation sender. Let the worker
/// finish restoring the layout before Tokio cancels outstanding tasks.
pub(crate) async fn finish_pending() {
    if timeout(Duration::from_secs(8), SESSION.lock())
        .await
        .is_err()
    {
        tracing::warn!("timed out waiting for display settings to settle");
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct Layout {
    pub screens: Vec<Screen>,
    config: Value,
}

async fn run(args: &[&str]) -> Option<Vec<u8>> {
    let result = timeout(
        Duration::from_secs(2),
        Command::new("umbriel")
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if result.status.success() {
        Some(result.stdout)
    } else if args == ["config", "get", "output"]
        && result.stderr == b"error: unknown config key: output\n"
    {
        Some(b"{}".to_vec())
    } else {
        None
    }
}

async fn config() -> Option<Value> {
    let cfg: Value = serde_json::from_slice(&run(&["config", "get", "output"]).await?).ok()?;
    cfg.is_object().then_some(cfg)
}

async fn snapshot() -> Option<Layout> {
    let config = config().await?;
    let raw = serde_json::from_slice(&run(&["outputs", "--json"]).await?).ok()?;
    Some(Layout {
        screens: parse(&raw, &config)?,
        config,
    })
}

pub(super) async fn load() -> Option<Layout> {
    let _guard = SESSION.lock().await;
    snapshot().await
}

struct Edit {
    output: usize,
    field: &'static str,
    value: Value,
}

impl Layout {
    fn matches(&self, before: &Layout, edits: &[Edit]) -> bool {
        if self.screens.len() != before.screens.len() {
            return false;
        }
        let mut expected = before.config.clone();
        for edit in edits {
            expected[&before.screens[edit.output].key][edit.field] = edit.value.clone();
        }
        self.config == expected
            && self
                .screens
                .iter()
                .zip(&before.screens)
                .enumerate()
                .all(|(i, (now, old))| {
                    let change = |field| {
                        edits
                            .iter()
                            .find(|e| e.output == i && e.field == field)
                            .map(|e| &e.value)
                    };
                    now.name == old.name
                        && now.key == old.key
                        && change("mode")
                            .map_or(now.modes[0] == old.modes[0], |m| m == &now.modes[0])
                        && change("position").map_or(now.pos == old.pos, |p| p == &json!(now.pos))
                })
    }
}

impl Edit {
    fn path(&self, screen: &Screen) -> String {
        // Umbriel parses a dotted TOML key and a TOML literal, not a raw mode string.
        format!("output.{}.{}", json!(screen.key), self.field)
    }
}

async fn set(path: &str, value: &Value) -> Option<()> {
    run(&["config", "set", path, &value.to_string()])
        .await
        .map(|_| ())
}

impl Layout {
    async fn write(
        &self,
        edits: &mut Vec<Edit>,
        output: usize,
        field: &'static str,
        value: Value,
    ) -> Option<()> {
        // Even a timeout can follow a successful write. Journal before dispatch.
        let edit = Edit {
            output,
            field,
            value,
        };
        let path = edit.path(&self.screens[output]);
        edits.push(edit);
        set(&path, &edits.last()?.value).await
    }

    async fn apply(
        &self,
        picks: &[usize],
        side: Option<usize>,
        edits: &mut Vec<Edit>,
    ) -> Option<Layout> {
        if self.screens.len() == 2 && self.config[&self.screens[1].key]["position"].is_null() {
            // Umbriel would otherwise auto-arrange the laptop after the change.
            self.write(edits, 1, "position", json!(self.screens[1].pos))
                .await?;
        }
        for (i, &pick) in picks.iter().enumerate() {
            if pick != 0 {
                self.write(
                    edits,
                    i,
                    "mode",
                    json!(self.screens.get(i)?.modes.get(pick)?),
                )
                .await?;
            }
        }
        let mut now = snapshot().await?;
        if self.screens.len() == 2 {
            // Use actual logical dimensions after scaling, rotation and mode changes.
            if now.screens.len() != 2 || now.screens[1].pos != self.screens[1].pos {
                return None;
            }
            let pos = *placements(&now.screens).get(side?)?;
            if now.screens[0].pos != pos || self.screens[0].pos != pos {
                self.write(edits, 0, "position", json!(pos)).await?;
                now = snapshot().await?;
            }
        }
        now.matches(self, edits).then_some(now)
    }

    async fn undo(&self, edits: &[Edit]) -> bool {
        for edit in edits.iter().rev() {
            let screen = &self.screens[edit.output];
            let path = edit.path(screen);
            let old = &self.config[&screen.key][edit.field];
            if let Some(active) = config().await
                && active[&screen.key][edit.field] != edit.value
            {
                continue; // Failed write, or superseded by someone else.
            }
            // An unconfigured headless mode stays active on unset. Restore first.
            if edit.field == "mode" && old.is_null() {
                set(&path, &json!(screen.modes[0])).await;
            }
            run(&["config", "unset", &path]).await;
            // Unset reveals the profile, which might differ from a prior session override.
            if !old.is_null()
                && config()
                    .await
                    .is_none_or(|cfg| cfg[&screen.key][edit.field] != *old)
            {
                set(&path, old).await;
            }
        }
        snapshot().await.is_some_and(|now| now.matches(self, &[]))
    }

    pub(super) async fn trial(
        self,
        picks: Vec<usize>,
        side: Option<usize>,
        ready: oneshot::Sender<()>,
        mut keep: oneshot::Receiver<()>,
    ) -> &'static str {
        let _guard = SESSION.lock().await;
        if snapshot().await.as_ref() != Some(&self)
            || !matches!(keep.try_recv(), Err(oneshot::error::TryRecvError::Empty))
        {
            return "Displays changed. Check the layout and try again.";
        }
        let mut edits = Vec::new();
        let mut result = "Test failed. Previous settings restored.";
        if let Some(applied) = self.apply(&picks, side, &mut edits).await {
            result = "Previous settings restored.";
            if ready.send(()).is_ok() && matches!(timeout(CONFIRM, keep).await, Ok(Ok(()))) {
                if snapshot().await.as_ref() == Some(&applied) {
                    return "Kept for this session.";
                }
                result = "Displays changed. Previous settings restored.";
            }
        }
        if self.undo(&edits).await {
            result
        } else {
            "Could not verify restoration. Check your displays."
        }
    }
}

// Save advertised mode strings, never indices. Monitor enumeration can change.
type Layouts = std::collections::BTreeMap<String, (Vec<String>, Option<usize>)>;
impl Layout {
    fn identity(&self) -> String {
        let keys: Vec<_> = self.screens.iter().map(|s| &s.identity).collect();
        json!(keys).to_string()
    }
    fn lookup(&self, profiles: &Layouts) -> Option<Vec<u32>> {
        let (modes, side) = profiles.get(&self.identity())?;
        if modes.len() != self.screens.len()
            || side.is_some() != (modes.len() == 2)
            || side.is_some_and(|n| n >= 4)
        {
            return None;
        }
        let mut picks = Vec::new();
        for (s, m) in self.screens.iter().zip(modes) {
            picks.push(s.modes.iter().position(|v| v == m)? as u32);
        }
        if let Some(n) = side {
            picks.push(*n as u32);
        }
        Some(picks)
    }
    pub(super) fn recalled(&self) -> Option<Vec<u32>> {
        let dir = crate::launcher::folders::state_dir();
        if !crate::launcher::folders::check_directory(&dir, false) {
            return None;
        }
        self.lookup(&load_profiles(&std::fs::File::open(dir).ok()?)?)
    }
    pub(super) fn remember(&self, picks: &[u32]) -> Result<(), &'static str> {
        let dir = crate::launcher::folders::state_dir();
        if !crate::launcher::folders::check_directory(&dir, true) {
            return Err(PROFILE_STORAGE);
        }
        self.save_in(&dir, picks)
    }
    fn save_in(&self, dir: &std::path::Path, picks: &[u32]) -> Result<(), &'static str> {
        use rusti_core::storage::{LockedTarget, retry_busy};
        let path = dir.join("desk-displays.json");
        let lock = retry_busy(|| LockedTarget::acquire(&path)).map_err(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                PROFILE_BUSY
            } else {
                PROFILE_STORAGE
            }
        })?;
        let mut map = load_profiles(lock.directory()).ok_or(PROFILE_STORAGE)?;
        if map.len() >= 32 && !map.contains_key(&self.identity()) {
            return Err("Display profile limit reached.");
        }
        let mut modes = Vec::new();
        for (s, &i) in self.screens.iter().zip(picks) {
            modes.push(s.modes.get(i as usize).ok_or(PROFILE_INVALID)?.clone());
        }
        map.insert(self.identity(), (modes, picks.get(2).map(|&n| n as usize)));
        if self.lookup(&map).as_deref() != Some(picks) {
            return Err(PROFILE_INVALID);
        }
        let bytes = serde_json::to_vec(&map).map_err(|_| PROFILE_STORAGE)?;
        if bytes.len() > 65536 {
            return Err(PROFILE_STORAGE);
        }
        lock.replace(&bytes).map_err(|_| PROFILE_STORAGE)
    }
}
const PROFILE_BUSY: &str = "Profile storage busy. Your selection is kept. Try saving again.";
const PROFILE_STORAGE: &str = "Could not save. Check display profile storage.";
const PROFILE_INVALID: &str = "Choose a valid display mode and position.";
fn load_profiles(dir: &std::fs::File) -> Option<Layouts> {
    match crate::reminders::store::private_bytes(dir, "desk-displays.json", 65536).ok()? {
        None => Some(Layouts::new()),
        Some(data) => serde_json::from_slice(&data).ok(),
    }
}
