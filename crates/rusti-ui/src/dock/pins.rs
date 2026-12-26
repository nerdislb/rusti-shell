//! Persistent dock pinned-application store with safe atomic state writes,
//! canonical desktop-ID matching, and missing desktop-entry resilience.

use rusti_core::storage::LockedTarget;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

use crate::desktop::DesktopIndex;

const DOCK_PINS_FILE_NAME: &str = "dock-pins.json";
const DOCK_PINS_SCHEMA_VERSION: u64 = 1;
const MAX_PINNED_APPS: usize = 128;
const MAX_APP_ID_BYTES: usize = 256;
const MAX_PINS_STATE_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct PersistedDockPins {
    version: u64,
    config_pinned: Vec<String>,
    pinned: Vec<String>,
}

/// Returns the default `$XDG_STATE_HOME/rusti/dock-pins.json` state path.
#[must_use]
pub fn default_state_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| gtk4::glib::home_dir().join(".local/state"));
    state_dir_in(&base).join(DOCK_PINS_FILE_NAME)
}

fn state_dir_in(base: &Path) -> PathBuf {
    // Canonicalize only the existing trusted XDG/home prefix so `rusti/` and
    // `dock-pins.json` themselves still pass strict no-symlink checks.
    if base.is_absolute() {
        for ancestor in base.ancestors() {
            if let Ok(real) = ancestor.canonicalize()
                && let Ok(rest) = base.strip_prefix(ancestor)
            {
                return real.join(rest).join("rusti");
            }
        }
    }
    base.join("rusti")
}

/// Manages active dock pinned applications and their persisted user override.
#[derive(Debug, Clone)]
pub struct DockPinStore {
    state_path: PathBuf,
    config_pinned: Vec<String>,
    pinned: Vec<String>,
    saved: Option<PersistedDockPins>,
}

impl DockPinStore {
    pub(crate) fn apply(
        &mut self,
        action: super::DockAction,
        index: &DesktopIndex,
    ) -> Result<bool, String> {
        use super::DockAction;
        match action {
            DockAction::FocusWindow { .. } => Ok(false),
            DockAction::Pin { app_id } => self.pin(&app_id, index),
            DockAction::Unpin { app_id } => self.unpin(&app_id, index),
            DockAction::MovePinned {
                app_id,
                target_index,
            } => self.move_pinned(&app_id, target_index, index),
            DockAction::ShiftPinned { app_id, delta } => self.shift_pinned(&app_id, delta, index),
            DockAction::ResetPinned => self.reset(index),
        }
    }

    /// Loads persisted dock pins from `state_path` when valid and derived from the
    /// current `config_pinned`, falling back cleanly to `config_pinned` otherwise.
    #[must_use]
    pub fn load(state_path: PathBuf, config_pinned: &[String], index: &DesktopIndex) -> Self {
        let raw_config = sanitize_raw_ids(config_pinned);
        if let Some(persisted) = read_persisted(&state_path) {
            if persisted.config_pinned == raw_config {
                let pinned = canonicalize_unique(&persisted.pinned, index);
                return Self {
                    state_path,
                    config_pinned: raw_config,
                    pinned,
                    saved: Some(persisted),
                };
            }
            if let Err(err) = remove_persisted(&state_path, Some(&persisted)) {
                tracing::warn!(
                    error = %err,
                    "could not remove superseded dock pins state file on startup"
                );
            }
        }

        let pinned = canonicalize_unique(&raw_config, index);
        Self {
            state_path,
            config_pinned: raw_config,
            pinned,
            saved: None,
        }
    }

    /// Synchronizes with a reloaded `[dock].pinned` list and refreshed [`DesktopIndex`].
    ///
    /// Preserves interactive dock changes on unrelated config reloads. When
    /// `[dock].pinned` itself changes in `config.toml`, adopts the updated config list
    /// and clears the superseded override.
    pub fn sync_config(&mut self, config_pinned: &[String], index: &DesktopIndex) -> bool {
        let next_config = sanitize_raw_ids(config_pinned);
        if next_config != self.config_pinned {
            self.config_pinned = next_config;
            let next_pinned = canonicalize_unique(&self.config_pinned, index);
            let changed = next_pinned != self.pinned || self.has_override();
            self.pinned = next_pinned;
            let saved = self.saved.take();
            if let Err(err) = remove_persisted(&self.state_path, saved.as_ref()) {
                tracing::warn!(
                    error = %err,
                    "could not remove superseded dock pins state file"
                );
            }
            return changed;
        }

        let refreshed = canonicalize_unique(&self.pinned, index);
        if refreshed != self.pinned {
            self.pinned = refreshed;
            true
        } else {
            false
        }
    }

    /// Returns the active pinned application identifiers in display order.
    #[must_use]
    pub fn pinned(&self) -> &[String] {
        &self.pinned
    }

    /// Reports whether an interactive user override is currently active.
    #[must_use]
    pub const fn has_override(&self) -> bool {
        self.saved.is_some()
    }

    /// Returns `(index, total)` if `app_id` is currently pinned.
    #[must_use]
    pub fn pinned_position(&self, app_id: &str, index: &DesktopIndex) -> Option<(usize, usize)> {
        let pos = find_pinned_index(&self.pinned, app_id, index)?;
        Some((pos, self.pinned.len()))
    }

    /// Pins `app_id` to the end of the pinned list and persists the change.
    ///
    /// Requires a resolvable launchable desktop entry so pinning never creates
    /// unlaunchable dock icons. Returns `Ok(false)` if already pinned.
    pub fn pin(&mut self, app_id: &str, index: &DesktopIndex) -> Result<bool, String> {
        let trimmed =
            valid_app_id(app_id).ok_or_else(|| "invalid application identifier".to_owned())?;
        if index.launch_command(trimmed).is_none() {
            return Err("cannot pin application without a launchable desktop entry".to_owned());
        }
        if find_pinned_index(&self.pinned, trimmed, index).is_some() {
            return Ok(false);
        }
        if self.pinned.len() >= MAX_PINNED_APPS {
            return Err("maximum number of pinned dock applications reached".to_owned());
        }

        let canonical = index
            .find_entry(trimmed)
            .and_then(|entry| valid_app_id(&entry.desktop_id))
            .unwrap_or(trimmed)
            .to_owned();
        let mut next = self.pinned.clone();
        next.push(canonical);
        self.persist_and_commit(next)?;
        Ok(true)
    }

    /// Unpins `app_id` (matching canonical desktop IDs, `StartupWMClass` aliases, or
    /// case-insensitive raw IDs for missing desktop entries) and persists the change.
    pub fn unpin(&mut self, app_id: &str, index: &DesktopIndex) -> Result<bool, String> {
        let Some(trimmed) = valid_app_id(app_id) else {
            return Ok(false);
        };
        let target_key = canonical_key(trimmed, index);
        let mut next = Vec::with_capacity(self.pinned.len());
        let mut removed = false;

        for candidate in &self.pinned {
            if matches_app(candidate, trimmed, &target_key, index) {
                removed = true;
            } else {
                next.push(candidate.clone());
            }
        }

        if !removed {
            return Ok(false);
        }

        self.persist_and_commit(next)?;
        Ok(true)
    }

    /// Moves a pinned application to `target_index` (clamped to valid bounds) and persists.
    pub fn move_pinned(
        &mut self,
        app_id: &str,
        target_index: usize,
        index: &DesktopIndex,
    ) -> Result<bool, String> {
        if self.pinned.len() < 2 {
            return Ok(false);
        }
        let Some(from) = find_pinned_index(&self.pinned, app_id, index) else {
            return Ok(false);
        };
        let to = target_index.min(self.pinned.len() - 1);
        if from == to {
            return Ok(false);
        }

        let mut next = self.pinned.clone();
        let moved = next.remove(from);
        next.insert(to, moved);
        self.persist_and_commit(next)?;
        Ok(true)
    }

    /// Shifts a pinned application by `delta` slots (e.g. `-1` up, `+1` down) and persists.
    pub fn shift_pinned(
        &mut self,
        app_id: &str,
        delta: isize,
        index: &DesktopIndex,
    ) -> Result<bool, String> {
        if delta == 0 || self.pinned.len() < 2 {
            return Ok(false);
        }
        let Some(from) = find_pinned_index(&self.pinned, app_id, index) else {
            return Ok(false);
        };
        let Some(target) = from.checked_add_signed(delta) else {
            return Ok(false);
        };
        if target >= self.pinned.len() {
            return Ok(false);
        }
        self.move_pinned(app_id, target, index)
    }

    /// Removes the saved override file and restores `[dock].pinned` from `config.toml`.
    pub fn reset(&mut self, index: &DesktopIndex) -> Result<bool, String> {
        remove_persisted(&self.state_path, self.saved.as_ref())?;
        let restored = canonicalize_unique(&self.config_pinned, index);
        let changed = restored != self.pinned || self.has_override();
        self.pinned = restored;
        self.saved = None;
        Ok(changed)
    }

    fn persist_and_commit(&mut self, next: Vec<String>) -> Result<(), String> {
        let payload = PersistedDockPins {
            version: DOCK_PINS_SCHEMA_VERSION,
            config_pinned: self.config_pinned.clone(),
            pinned: next.clone(),
        };
        write_persisted(&self.state_path, &payload, self.saved.as_ref())?;
        self.pinned = next;
        self.saved = Some(payload);
        Ok(())
    }
}

fn valid_app_id(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_APP_ID_BYTES
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    Some(trimmed)
}

fn sanitize_raw_ids(ids: &[String]) -> Vec<String> {
    ids.iter()
        .filter_map(|raw| valid_app_id(raw).map(str::to_owned))
        .take(MAX_PINNED_APPS)
        .collect()
}

fn canonical_key(id: &str, index: &DesktopIndex) -> String {
    index
        .find_entry(id)
        .map(|entry| entry.desktop_id.to_ascii_lowercase())
        .unwrap_or_else(|| id.trim().to_ascii_lowercase())
}

fn canonicalize_unique(ids: &[String], index: &DesktopIndex) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(ids.len().min(MAX_PINNED_APPS));

    for raw in ids {
        let Some(trimmed) = valid_app_id(raw) else {
            continue;
        };
        let desktop = index.find_entry(trimmed);
        let key = desktop
            .map(|entry| entry.desktop_id.to_ascii_lowercase())
            .unwrap_or_else(|| trimmed.to_ascii_lowercase());
        if !seen.insert(key) {
            continue;
        }
        let id = desktop
            .and_then(|entry| valid_app_id(&entry.desktop_id))
            .unwrap_or(trimmed)
            .to_owned();
        out.push(id);
        if out.len() >= MAX_PINNED_APPS {
            break;
        }
    }

    out
}

fn matches_app(candidate: &str, raw_target: &str, target_key: &str, index: &DesktopIndex) -> bool {
    candidate.eq_ignore_ascii_case(raw_target) || canonical_key(candidate, index) == target_key
}

fn find_pinned_index(pinned: &[String], app_id: &str, index: &DesktopIndex) -> Option<usize> {
    let trimmed = valid_app_id(app_id)?;
    let target_key = canonical_key(trimmed, index);
    pinned
        .iter()
        .position(|candidate| matches_app(candidate, trimmed, &target_key, index))
}

fn safe_directory(dir: &Path) -> bool {
    check_directory(dir, false)
}

fn check_directory(dir: &Path, create: bool) -> bool {
    let mut path = PathBuf::new();
    dir.is_absolute()
        && dir.components().all(|component| {
            if component == Component::ParentDir {
                return false;
            }
            path.push(component);
            match path.symlink_metadata() {
                Ok(meta) => meta.is_dir(),
                Err(err) if create && err.kind() == io::ErrorKind::NotFound => {
                    fs::DirBuilder::new().mode(0o700).create(&path).is_ok()
                }
                Err(_) => false,
            }
        })
}

fn read_persisted(path: &Path) -> Option<PersistedDockPins> {
    if !path.parent().is_some_and(safe_directory) {
        return None;
    }
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_PINS_STATE_BYTES {
        tracing::warn!("ignoring invalid or oversized dock pins state file");
        return None;
    }

    let mut raw = Vec::new();
    let file = fs::File::open(path).ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file()
        || opened.dev() != meta.dev()
        || opened.ino() != meta.ino()
        || opened.len() > MAX_PINS_STATE_BYTES
    {
        tracing::warn!("ignoring replaced or oversized dock pins state file");
        return None;
    }
    file.take(MAX_PINS_STATE_BYTES + 1)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() as u64 > MAX_PINS_STATE_BYTES {
        return None;
    }

    let value: Value = match serde_json::from_slice(&raw) {
        Ok(value) => value,
        Err(_) => {
            tracing::warn!("ignoring malformed dock pins state file");
            return None;
        }
    };
    let Some(obj) = value.as_object() else {
        tracing::warn!("ignoring non-object dock pins state file");
        return None;
    };
    let version = obj.get("version").and_then(Value::as_u64)?;
    if version != DOCK_PINS_SCHEMA_VERSION {
        tracing::warn!(
            version,
            "ignoring dock pins state file with unsupported version"
        );
        return None;
    }
    let config_pinned = parse_string_array(obj.get("config_pinned")?)?;
    let pinned = parse_string_array(obj.get("pinned")?)?;

    Some(PersistedDockPins {
        version,
        config_pinned: sanitize_raw_ids(&config_pinned),
        pinned: sanitize_raw_ids(&pinned),
    })
}

fn parse_string_array(value: &Value) -> Option<Vec<String>> {
    let items = value.as_array()?;
    let mut out = Vec::with_capacity(items.len().min(MAX_PINNED_APPS));
    for item in items.iter().take(MAX_PINNED_APPS) {
        out.push(item.as_str()?.to_owned());
    }
    Some(out)
}

fn lock_current(path: &Path, expected: Option<&PersistedDockPins>) -> Result<LockedTarget, String> {
    let lock = LockedTarget::acquire(path).map_err(|_| "dock pins unavailable")?;
    let unchanged = match expected {
        Some(snapshot) => read_persisted(path).as_ref() == Some(snapshot),
        None => {
            matches!(path.symlink_metadata(), Err(err) if err.kind() == io::ErrorKind::NotFound)
        }
    };
    unchanged
        .then_some(lock)
        .ok_or_else(|| "dock pins changed externally".to_owned())
}

fn write_persisted(
    path: &Path,
    data: &PersistedDockPins,
    expected: Option<&PersistedDockPins>,
) -> Result<(), String> {
    const FAILED: &str = "failed to save dock pinned applications";
    let parent = path.parent().ok_or_else(|| FAILED.to_owned())?;
    if !check_directory(parent, true) {
        return Err(FAILED.to_owned());
    }
    let lock = lock_current(path, expected)?;
    let payload = json!({
        "version": data.version,
        "config_pinned": data.config_pinned,
        "pinned": data.pinned,
    });
    let encoded = serde_json::to_vec(&payload).map_err(|_| FAILED.to_owned())?;
    if encoded.len() as u64 > MAX_PINS_STATE_BYTES {
        return Err(FAILED.to_owned());
    }

    lock.replace(&encoded).map_err(|_| FAILED.to_owned())
}

fn remove_persisted(path: &Path, expected: Option<&PersistedDockPins>) -> Result<(), String> {
    const FAILED: &str = "failed to remove dock pinned applications state";
    if matches!(path.symlink_metadata(), Err(err) if err.kind() == io::ErrorKind::NotFound) {
        return Ok(());
    }
    if !path.parent().is_some_and(safe_directory) {
        return Err(FAILED.to_owned());
    }
    lock_current(path, expected)?
        .remove()
        .map_err(|_| FAILED.to_owned())
}
