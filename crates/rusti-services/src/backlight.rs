//! Sysfs `/sys/class/backlight` discovery/reading and `systemd-logind` brightness control.

use std::fs;
use std::path::{Path, PathBuf};

use crate::{BacklightState, ServiceCommand};

/// Default Linux sysfs backlight class directory.
pub const DEFAULT_BACKLIGHT_ROOT: &str = "/sys/class/backlight";

/// Discovered sysfs backlight device entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BacklightDevice {
    pub name: String,
    pub path: PathBuf,
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Session",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1/session/auto"
)]
trait LogindSession {
    #[zbus(name = "SetBrightness")]
    fn set_brightness(&self, subsystem: &str, name: &str, brightness: u32) -> zbus::Result<()>;
}

/// Discovers the preferred backlight device under `RUSTI_BACKLIGHT_ROOT` (when set
/// and non-empty) or [`DEFAULT_BACKLIGHT_ROOT`].
#[must_use]
pub fn discover_backlight() -> Option<BacklightDevice> {
    let override_root = std::env::var("RUSTI_BACKLIGHT_ROOT").ok();
    discover_backlight_from_env(override_root.as_deref())
}

/// Pure discovery helper honoring an optional `RUSTI_BACKLIGHT_ROOT` override
/// before falling back to [`DEFAULT_BACKLIGHT_ROOT`].
#[must_use]
pub fn discover_backlight_from_env(override_root: Option<&str>) -> Option<BacklightDevice> {
    let root = override_root
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map_or_else(|| Path::new(DEFAULT_BACKLIGHT_ROOT), Path::new);
    discover_backlight_in(root)
}

/// Discovers the preferred backlight device under `root`.
///
/// Selection prefers `intel_backlight`, then `amdgpu_bl*`, then the first sorted directory
/// containing a readable `max_brightness` greater than zero. Returns `None` when no valid
/// backlight device exists (e.g. desktop monitors without sysfs backlight).
#[must_use]
pub fn discover_backlight_in(root: &Path) -> Option<BacklightDevice> {
    let entries = fs::read_dir(root).ok()?;
    let mut candidates = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        // Follow symlinks because /sys/class/backlight/* entries are symlinks to sysfs dirs.
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if read_sysfs_u32(&path.join("max_brightness")).is_some_and(|max| max > 0) {
            candidates.push(BacklightDevice { name, path });
        }
    }

    candidates.sort_by(|a, b| {
        let key_a = (device_priority(&a.name), a.name.as_str());
        let key_b = (device_priority(&b.name), b.name.as_str());
        key_a.cmp(&key_b)
    });

    candidates.into_iter().next()
}

fn device_priority(name: &str) -> u8 {
    if name == "intel_backlight" {
        0
    } else if name.starts_with("amdgpu_bl") {
        1
    } else {
        2
    }
}

/// Reads the current brightness state for `dev`.
///
/// Prefers `brightness` (which preserves the configured level while a panel is DPMS-off)
/// with a fallback to `actual_brightness`, computes a rounded percentage clamped to `0..=100`,
/// and returns `None` if `max_brightness` is zero or required sysfs files cannot be read.
#[must_use]
pub fn read_backlight_state(dev: &BacklightDevice) -> Option<BacklightState> {
    let max = read_sysfs_u32(&dev.path.join("max_brightness"))?;
    if max == 0 {
        return None;
    }

    let raw = read_sysfs_u32(&dev.path.join("brightness"))
        .or_else(|| read_sysfs_u32(&dev.path.join("actual_brightness")))?;
    let clamped_raw = u64::from(raw.min(max));
    let max_u64 = u64::from(max);
    let percent = ((clamped_raw * 100 + max_u64 / 2) / max_u64).min(100) as u8;

    Some(BacklightState {
        device: dev.name.clone(),
        raw,
        max,
        percent,
    })
}

/// Applies a relative brightness percentage delta clamped to `1..=100`
/// so repeated decrease commands never blank the panel to zero.
#[must_use]
pub fn apply_brightness_delta(current_percent: u8, delta: i16) -> u8 {
    i32::from(current_percent)
        .saturating_add(i32::from(delta))
        .clamp(1, 100) as u8
}

/// Converts a requested percentage (`1..=100`) into a raw hardware brightness value.
///
/// Returns `0` when `max == 0`. Otherwise clamps `percent` to `1..=100` and scales with
/// rounding into `1..=max` so low brightness never blanks the display panel completely.
#[must_use]
pub fn compute_target_raw(max: u32, percent: u8) -> u32 {
    if max == 0 {
        return 0;
    }
    let clamped_pct = u64::from(percent.clamp(1, 100));
    let max_u64 = u64::from(max);
    let scaled = (max_u64 * clamped_pct + 50) / 100;
    scaled.clamp(1, max_u64) as u32
}

/// Sets backlight brightness through `org.freedesktop.login1.Session::SetBrightness`
/// on `/org/freedesktop/login1/session/auto`.
pub async fn set_backlight_percent_logind(
    conn: &zbus::Connection,
    dev: &BacklightDevice,
    percent: u8,
) -> Result<(), String> {
    let max = read_sysfs_u32(&dev.path.join("max_brightness"))
        .filter(|&value| value > 0)
        .ok_or_else(|| {
            format!(
                "backlight device `{}` has invalid or unreadable max_brightness",
                dev.name
            )
        })?;
    let target = compute_target_raw(max, percent);
    let proxy = LogindSessionProxy::new(conn)
        .await
        .map_err(|err| format!("failed to create logind session proxy: {err}"))?;
    proxy
        .set_brightness("backlight", &dev.name, target)
        .await
        .map_err(|err| format!("logind SetBrightness failed for `{}`: {err}", dev.name))
}

/// Applies a brightness [`ServiceCommand`] through logind and returns the updated
/// sysfs [`BacklightState`] snapshot. Non-brightness commands return `Ok(None)`.
pub async fn apply_brightness_command(
    conn: &zbus::Connection,
    dev: &BacklightDevice,
    cmd: ServiceCommand,
) -> Result<Option<BacklightState>, String> {
    let target = match cmd {
        ServiceCommand::SetBrightness(percent) => percent.clamp(1, 100),
        ServiceCommand::AdjustBrightness(delta) => {
            let current = read_backlight_state(dev).ok_or_else(|| {
                format!(
                    "failed reading current backlight brightness for `{}`",
                    dev.name
                )
            })?;
            apply_brightness_delta(current.percent, delta)
        }
        _ => return Ok(None),
    };
    set_backlight_percent_logind(conn, dev, target).await?;
    Ok(read_backlight_state(dev))
}

fn read_sysfs_u32(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse::<u32>().ok()
}
