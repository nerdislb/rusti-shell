//! Pure headless view-models for the left bar: minute-aligned clock,
//! per-output workspaces, global-focus dock projection, and M2 service
//! status/metrics/tray/group-visibility projections.
//!
//! This module deliberately avoids GTK initialization so all projections
//! can be unit-tested cleanly without a Wayland display.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::time::Duration;

use chrono::{DateTime, Local, Timelike};
use rusti_core::config::{BarConfig, ClockConfig, DockConfig, GroupConfig, ModuleId};
use rusti_services::{
    AudioSink, AudioState, AudioStream, BatteryStatus, BluetoothDevice, BluetoothDeviceKind,
    MediaState, NetworkKind, PlaybackStatus, PowerProfile, PowerProfilesState, ServicesState,
    TrayItem, TrayPixmap,
};
use rusti_umbriel::CompositorState;

use crate::desktop::{DesktopIndex, FALLBACK_ICON_NAME, IconSpec};

/// Small safety buffer past `:00.000` so minute-aligned wakeups never fire early.
pub const MINUTE_BOUNDARY_BUFFER_MS: u64 = 50;

/// Rendered vertical clock view-model for the bar start section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClockView {
    /// Formatted hour line (e.g. `"09"` or `"14"`).
    pub hour: String,
    /// Formatted minute line (e.g. `"05"`).
    pub minute: String,
    /// Two-line vertical label (`"HH\nMM"`).
    pub label_vertical: String,
    /// Full date/time tooltip string.
    pub tooltip: String,
}

/// Computes the exact delay until the next `:00.050` minute boundary.
///
/// Subsecond milliseconds `>= 1000` are normalized cleanly into seconds so this
/// function never underflows or panics for any `(unix_secs, subsec_millis)` input.
#[must_use]
pub fn next_minute_delay_secs(unix_secs: u64, subsec_millis: u32) -> Duration {
    let extra_secs = u64::from(subsec_millis / 1_000);
    let millis = u64::from(subsec_millis % 1_000);
    let sec_in_minute = ((unix_secs % 60) + (extra_secs % 60)) % 60;
    let remaining_secs = 60 - sec_in_minute;
    let delay_ms = remaining_secs * 1_000 - millis + MINUTE_BOUNDARY_BUFFER_MS;
    Duration::from_millis(delay_ms)
}

/// Builds a [`ClockView`] from numeric hour/minute values and a preformatted tooltip.
#[must_use]
pub fn format_clock_view(local_hour: u32, local_min: u32, tooltip: String) -> ClockView {
    let hour = format!("{local_hour:02}");
    let minute = format!("{local_min:02}");
    let label_vertical = format!("{hour}\n{minute}");
    ClockView {
        hour,
        minute,
        label_vertical,
        tooltip,
    }
}

/// Formats a [`ClockView`] from [`ClockConfig`] and a local [`DateTime`].
///
/// Invalid `strftime` format specifiers fall back safely to standard two-digit
/// hour/minute values and default date formatting instead of panicking.
#[must_use]
pub fn clock_view_from_config(cfg: &ClockConfig, now: DateTime<Local>) -> ClockView {
    let tooltip = safe_format_datetime(&now, &cfg.tooltip_format, || {
        safe_format_datetime(&now, "%A, %d %B %Y", || now.date_naive().to_string())
    });

    if cfg.format_hour == "%H" && cfg.format_minute == "%M" {
        return format_clock_view(now.hour(), now.minute(), tooltip);
    }

    let fallback = format_clock_view(now.hour(), now.minute(), tooltip.clone());
    let hour = safe_format_non_empty(&now, &cfg.format_hour, || fallback.hour);
    let minute = safe_format_non_empty(&now, &cfg.format_minute, || fallback.minute);
    let label_vertical = format!("{hour}\n{minute}");
    ClockView {
        hour,
        minute,
        label_vertical,
        tooltip,
    }
}

fn safe_format_datetime(
    now: &DateTime<Local>,
    fmt: &str,
    fallback: impl FnOnce() -> String,
) -> String {
    let mut out = String::new();
    if write!(&mut out, "{}", now.format(fmt)).is_ok() {
        out
    } else {
        fallback()
    }
}

fn safe_format_non_empty(
    now: &DateTime<Local>,
    fmt: &str,
    fallback: impl FnOnce() -> String,
) -> String {
    let mut out = String::new();
    if write!(&mut out, "{}", now.format(fmt)).is_ok() && !out.is_empty() {
        out
    } else {
        fallback()
    }
}

/// Projected workspace indicator item for a single bar output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceView {
    pub id: String,
    pub index: u32,
    pub name: String,
    /// A remote output can invalidate the project identity without changing this row.
    pub unique_name: bool,
    pub label: String,
    pub output: String,
    pub active: bool,
    pub focused: bool,
    pub occupied: bool,
    pub urgent: bool,
    pub window_count: u32,
    /// Up to six distinct app IDs for a local, title-free hover preview.
    pub preview_apps: Vec<String>,
}

/// Projects workspaces assigned to `output`, sorted by ascending workspace index.
#[must_use]
pub fn project_workspaces(state: &CompositorState, output: &str) -> Vec<WorkspaceView> {
    let mut window_counts: HashMap<&str, u32> = HashMap::new();
    let mut apps: HashMap<&str, Vec<String>> = HashMap::new();
    for window in state.windows() {
        let count = window_counts.entry(window.workspace.as_str()).or_insert(0);
        *count = count.saturating_add(1);
        let app = window.app_id.trim();
        let preview = apps.entry(&window.workspace).or_default();
        if !app.is_empty()
            && app.len() <= 255
            && preview.len() < 6
            && !preview.iter().any(|id| id.eq_ignore_ascii_case(app))
        {
            preview.push(app.to_owned());
        }
    }

    state
        .workspaces_for_output(output)
        .into_iter()
        .map(|ws| {
            let live_count = window_counts.get(ws.id.as_str()).copied().unwrap_or(0);
            let window_count = ws.window_count.max(live_count);
            let occupied = ws.occupied || window_count > 0;
            let trimmed_name = ws.name.trim();
            let label = if trimmed_name.is_empty() {
                ws.index.to_string()
            } else {
                trimmed_name.to_owned()
            };

            WorkspaceView {
                id: ws.id.clone(),
                index: ws.index,
                name: ws.name.clone(),
                unique_name: ws.named && !state.ambiguous_names().contains(&ws.name),
                label,
                output: ws.output.clone(),
                active: ws.active,
                focused: ws.focused,
                occupied,
                urgent: ws.urgent,
                window_count,
                preview_apps: apps.remove(ws.id.as_str()).unwrap_or_default(),
            }
        })
        .collect()
}

/// Maximum character length kept for a projected dock window title.
const MAX_DOCK_WINDOW_TITLE_CHARS: usize = 96;

/// Single live window grouped under a [`DockEntry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockWindow {
    pub id: String,
    pub title: String,
    pub workspace_label: Option<String>,
    pub focused: bool,
    pub urgent: bool,
    pub minimized: bool,
}

/// Projected dock button item combining pinned configuration, running windows,
/// global focus state, and resolved desktop metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockEntry {
    pub app_id: String,
    pub display_name: String,
    pub icon: IconSpec,
    pub pinned: bool,
    pub running: bool,
    pub focused: bool,
    pub has_desktop_entry: bool,
    pub window_ids: Vec<String>,
    pub windows: Vec<DockWindow>,
    pub launch_command: Option<String>,
}

impl DockEntry {
    /// Returns the number of live windows grouped under this dock entry.
    #[must_use]
    pub fn window_count(&self) -> usize {
        self.windows.len()
    }

    /// Returns `true` when this dock entry currently represents more than one live window.
    #[must_use]
    pub fn has_multiple_windows(&self) -> bool {
        self.windows.len() > 1
    }
}

fn is_hidden_bidi_or_format(ch: char) -> bool {
    matches!(
        ch,
        '\u{061c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

fn sanitize_single_line_text(raw: &str, max_chars: usize) -> String {
    let mut cleaned = String::new();
    let mut pending_space = false;
    let mut count = 0usize;
    let mut truncated = false;

    for ch in raw.chars() {
        if is_hidden_bidi_or_format(ch) {
            continue;
        }
        if ch.is_control() || ch.is_whitespace() {
            if count > 0 {
                pending_space = true;
            }
            continue;
        }

        let needed = usize::from(pending_space) + 1;
        if count + needed > max_chars {
            truncated = true;
            break;
        }
        if pending_space {
            cleaned.push(' ');
            count += 1;
            pending_space = false;
        }
        cleaned.push(ch);
        count += 1;
    }

    if truncated {
        cleaned.push('…');
    }
    cleaned
}

fn resolve_window_workspace_label(
    window: &rusti_umbriel::Window,
    workspace_labels: &HashMap<&str, String>,
) -> Option<String> {
    if let Some(label) = workspace_labels.get(window.workspace.as_str()) {
        return Some(label.clone());
    }
    let scratchpad = sanitize_single_line_text(&window.scratchpad, 24);
    if !scratchpad.is_empty() {
        return Some("Scratchpad".to_owned());
    }
    let raw_ws = sanitize_single_line_text(&window.workspace, 24);
    (!raw_ws.is_empty()).then_some(raw_ws)
}

fn build_dock_window(
    window: &rusti_umbriel::Window,
    fallback_title: &str,
    workspace_labels: &HashMap<&str, String>,
    is_focused: bool,
) -> DockWindow {
    let clean_title = sanitize_single_line_text(&window.title, MAX_DOCK_WINDOW_TITLE_CHARS);
    let title = if clean_title.is_empty() {
        let fallback = sanitize_single_line_text(fallback_title, MAX_DOCK_WINDOW_TITLE_CHARS);
        if fallback.is_empty() {
            "Untitled window".to_owned()
        } else {
            fallback
        }
    } else {
        clean_title
    };

    DockWindow {
        id: window.id.clone(),
        title,
        workspace_label: resolve_window_workspace_label(window, workspace_labels),
        focused: is_focused,
        urgent: window.urgent,
        minimized: window.minimized,
    }
}

/// Projects the bar dock from compositor state, pinned configuration, and desktop index.
///
/// - Preserves `dock.pinned` order first (deduplicating aliases/duplicates by canonical app key).
/// - Groups open windows by canonical app key (case-insensitive `app_id`, bridged via
///   [`DesktopIndex`] `StartupWMClass` <-> `desktop_id`).
/// - Appends non-pinned running apps in deterministic canonical-key order.
/// - Marks `focused = true` only on the entry containing [`CompositorState::globally_focused_window`].
#[must_use]
pub fn project_dock(
    state: &CompositorState,
    dock: &DockConfig,
    index: &DesktopIndex,
) -> Vec<DockEntry> {
    let globally_focused_id = state.globally_focused_window().map(|w| w.id.as_str());
    let workspace_labels: HashMap<&str, String> = state
        .workspaces()
        .iter()
        .map(|ws| {
            let trimmed_name = sanitize_single_line_text(&ws.name, 24);
            let label = if trimmed_name.is_empty() {
                ws.index.to_string()
            } else {
                trimmed_name
            };
            (ws.id.as_str(), label)
        })
        .collect();

    let mut pinned_entries: Vec<DockEntry> = Vec::with_capacity(dock.pinned.len());
    let mut pinned_by_key: HashMap<String, usize> = HashMap::new();

    for raw_pinned in &dock.pinned {
        let trimmed = raw_pinned.trim();
        if trimmed.is_empty() {
            continue;
        }
        let desktop = index.find_entry(trimmed);
        let key = desktop
            .map(|e| e.desktop_id.to_ascii_lowercase())
            .unwrap_or_else(|| trimmed.to_ascii_lowercase());

        if pinned_by_key.contains_key(&key) {
            continue;
        }

        let app_id = desktop
            .map(|e| e.desktop_id.clone())
            .unwrap_or_else(|| trimmed.to_owned());
        let display_name = desktop.map(|e| e.name.clone()).unwrap_or_else(|| {
            let clean = sanitize_single_line_text(&app_id, MAX_DOCK_WINDOW_TITLE_CHARS);
            if clean.is_empty() {
                app_id.clone()
            } else {
                clean
            }
        });
        let icon = index.resolve_icon(trimmed);
        let launch_command = index.launch_command(trimmed);
        let has_desktop_entry = launch_command.is_some();

        let idx = pinned_entries.len();
        pinned_entries.push(DockEntry {
            app_id,
            display_name,
            icon,
            pinned: true,
            running: false,
            focused: false,
            has_desktop_entry,
            window_ids: Vec::new(),
            windows: Vec::new(),
            launch_command,
        });
        pinned_by_key.insert(key, idx);
    }

    let mut unpinned_entries: Vec<(String, DockEntry)> = Vec::new();
    let mut unpinned_by_key: HashMap<String, usize> = HashMap::new();

    for window in state.windows() {
        let trimmed = window.app_id.trim();
        if window.id.trim().is_empty() || trimmed.is_empty() {
            continue;
        }
        let desktop = index.find_entry(trimmed);
        let key = desktop
            .map(|e| e.desktop_id.to_ascii_lowercase())
            .unwrap_or_else(|| trimmed.to_ascii_lowercase());
        let is_focused = globally_focused_id == Some(window.id.as_str());

        if let Some(&idx) = pinned_by_key.get(&key) {
            if let Some(entry) = pinned_entries.get_mut(idx) {
                let dock_window =
                    build_dock_window(window, &entry.display_name, &workspace_labels, is_focused);
                entry.running = true;
                entry.window_ids.push(dock_window.id.clone());
                entry.windows.push(dock_window);
                if is_focused {
                    entry.focused = true;
                }
            }
            continue;
        }

        if let Some(&idx) = unpinned_by_key.get(&key) {
            if let Some((_, entry)) = unpinned_entries.get_mut(idx) {
                let dock_window =
                    build_dock_window(window, &entry.display_name, &workspace_labels, is_focused);
                entry.window_ids.push(dock_window.id.clone());
                entry.windows.push(dock_window);
                if is_focused {
                    entry.focused = true;
                }
            }
            continue;
        }

        let app_id = desktop
            .map(|e| e.desktop_id.clone())
            .unwrap_or_else(|| trimmed.to_owned());
        let display_name = desktop.map(|e| e.name.clone()).unwrap_or_else(|| {
            let clean = sanitize_single_line_text(&app_id, MAX_DOCK_WINDOW_TITLE_CHARS);
            if clean.is_empty() {
                app_id.clone()
            } else {
                clean
            }
        });
        let icon = index.resolve_icon(trimmed);
        let launch_command = index.launch_command(trimmed);
        let has_desktop_entry = launch_command.is_some();
        let dock_window = build_dock_window(window, &display_name, &workspace_labels, is_focused);

        let idx = unpinned_entries.len();
        unpinned_entries.push((
            key.clone(),
            DockEntry {
                app_id,
                display_name,
                icon,
                pinned: false,
                running: true,
                focused: is_focused,
                has_desktop_entry,
                window_ids: vec![dock_window.id.clone()],
                windows: vec![dock_window],
                launch_command,
            },
        ));
        unpinned_by_key.insert(key, idx);
    }

    unpinned_entries.sort_by(|a, b| a.0.cmp(&b.0));

    pinned_entries.extend(unpinned_entries.into_iter().map(|(_, entry)| entry));
    pinned_entries
}

/// Maximum allowed dimension (in pixels) for an SNI tray pixmap accepted by the UI.
const MAX_TRAY_PIXMAP_DIM: u32 = 512;

/// Compact symbolic-icon view-model for the bar status and inhibitor widgets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusIconsView {
    /// Symbolic icon name for audio output volume/mute state.
    pub audio_icon: String,
    /// Plain-text tooltip describing the current audio output state.
    pub audio_tooltip: String,
    /// Whether audio output is currently muted (or unavailable).
    pub audio_muted: bool,
    /// Current audio volume percentage if the audio backend is available.
    pub audio_volume_percent: Option<u16>,
    /// Symbolic icon name for primary network connectivity and Wi-Fi signal strength.
    pub network_icon: String,
    /// Plain-text tooltip describing network connectivity / SSID.
    pub network_tooltip: String,
    /// Whether the host currently has an active network connection.
    pub network_connected: bool,
    /// Optional Bluetooth symbolic icon (`None` when no Bluetooth adapter is present).
    pub bluetooth_icon: Option<String>,
    /// Optional plain-text Bluetooth tooltip.
    pub bluetooth_tooltip: Option<String>,
    /// Whether the Bluetooth adapter is powered on.
    pub bluetooth_powered: bool,
    /// Whether at least one Bluetooth device is connected.
    pub bluetooth_connected: bool,
    /// Compact headset battery percentage (`"0"`..`"100"`, <= 3 chars) when a connected
    /// headset reports a valid charge; `None` when battery charge is unknown or unsupported.
    pub bluetooth_battery_label: Option<String>,
    /// Whether the reported headset battery is low (`11..=20%`).
    pub bluetooth_battery_warning: bool,
    /// Whether the reported headset battery is critical (`<= 10%`).
    pub bluetooth_battery_critical: bool,
    /// Optional battery symbolic icon (`None` on desktops with no battery).
    pub battery_icon: Option<String>,
    /// Optional compact battery percentage label (`"0"`..`"100"`, <= 3 chars, `None` when absent).
    pub battery_label: Option<String>,
    /// Optional plain-text battery tooltip.
    pub battery_tooltip: Option<String>,
    /// Whether the battery is currently charging, full, or pending charge.
    pub battery_charging: bool,
    /// Whether the battery is discharging at a low level (`<= 20%` and `> 10%`).
    pub battery_warning: bool,
    /// Whether the battery is discharging at a critical level (`<= 10%` or `Empty`).
    pub battery_critical: bool,
    /// Capture activity, independent of the microphone mute control.
    pub privacy: rusti_services::privacy::PrivacyState,
    /// Whether the Caffeine (idle) inhibitor is currently active.
    pub caffeine_active: bool,
    /// Whether the Lid-Awake (handle-lid-switch) inhibitor is currently active.
    pub lid_awake_active: bool,
}

/// Picks the connected headset whose battery percentage should be surfaced in compact indicators.
///
/// Use only recognized headsets, lowest charge first, then name. Keep other readings
/// in the per-device summary instead of attributing them to the headset.
#[must_use]
pub fn primary_headset_battery(devices: &[BluetoothDevice]) -> Option<&BluetoothDevice> {
    devices
        .iter()
        .filter(|dev| {
            dev.kind == BluetoothDeviceKind::Headset && matches!(dev.battery_percent, Some(0..=100))
        })
        .min_by(|a, b| (a.battery_percent, &a.name).cmp(&(b.battery_percent, &b.name)))
}

/// Put charge first on the narrow toggle; keep the full device list in its tooltip.
#[must_use]
pub fn bluetooth_toggle_label(devices: &[BluetoothDevice]) -> String {
    if let Some(device) = primary_headset_battery(devices)
        && let Some(percent) = device.battery_percent
    {
        return format!("{percent}% · {}", device.name);
    }
    format_bluetooth_devices_summary(devices)
}

/// Formats connected Bluetooth devices for tooltips and Control Center subtitles.
///
/// Devices with a reported battery percentage include `" (N%)"`; devices without battery
/// support show only their name so unknown charge never looks like an empty battery.
#[must_use]
pub fn format_bluetooth_devices_summary(devices: &[BluetoothDevice]) -> String {
    devices
        .iter()
        .map(|dev| match dev.battery_percent {
            Some(pct @ 0..=100) => format!("{} ({}%)", dev.name, pct),
            _ => dev.name.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn battery_icon(bat: rusti_services::BatteryState) -> String {
    let percent = bat.percent.min(100);
    let bucket = ((u16::from(percent) + 5) / 10 * 10).min(100);
    match bat.status {
        BatteryStatus::Full => "battery-level-100-charged-symbolic".to_owned(),
        BatteryStatus::Charging | BatteryStatus::PendingCharge => {
            if percent >= 100 {
                "battery-level-100-charged-symbolic".to_owned()
            } else {
                let charging_bucket = bucket.min(90);
                format!("battery-level-{charging_bucket}-charging-symbolic")
            }
        }
        BatteryStatus::Empty => "battery-level-0-symbolic".to_owned(),
        BatteryStatus::Discharging | BatteryStatus::PendingDischarge | BatteryStatus::Unknown => {
            format!("battery-level-{bucket}-symbolic")
        }
    }
}

/// Projects [`ServicesState`] into compact symbolic-icon status indicators fitting a 36 px bar.
///
/// Absent hardware (such as `battery: None` on desktop systems or `bluetooth: None`) maps
/// to `None` fields so the corresponding bar widgets auto-hide cleanly.
#[must_use]
pub fn project_status_icons(state: &ServicesState) -> StatusIconsView {
    let (audio_icon, audio_tooltip, audio_muted, audio_volume_percent) = match &state.audio {
        Some(audio) => {
            let icon = if audio.muted || audio.volume_percent == 0 {
                "audio-volume-muted-symbolic"
            } else if audio.volume_percent <= 33 {
                "audio-volume-low-symbolic"
            } else if audio.volume_percent <= 66 {
                "audio-volume-medium-symbolic"
            } else if audio.volume_percent > 100 {
                "audio-volume-overamplified-symbolic"
            } else {
                "audio-volume-high-symbolic"
            };
            let tooltip = if audio.muted {
                format!("Volume: {}% (muted)", audio.volume_percent)
            } else {
                format!("Volume: {}%", audio.volume_percent)
            };
            (
                icon.to_owned(),
                tooltip,
                audio.muted,
                Some(audio.volume_percent),
            )
        }
        None => (
            "audio-volume-muted-symbolic".to_owned(),
            "Audio unavailable".to_owned(),
            true,
            None,
        ),
    };

    let (network_icon, network_tooltip, network_connected) = match state.network.kind {
        NetworkKind::Ethernet => (
            "network-wired-symbolic".to_owned(),
            "Ethernet connected".to_owned(),
            true,
        ),
        NetworkKind::Wifi => {
            let icon = match state.network.strength {
                Some(s) if s >= 80 => "network-wireless-signal-excellent-symbolic",
                Some(s) if s >= 55 => "network-wireless-signal-good-symbolic",
                Some(s) if s >= 30 => "network-wireless-signal-ok-symbolic",
                Some(s) if s > 0 => "network-wireless-signal-weak-symbolic",
                Some(_) => "network-wireless-signal-none-symbolic",
                None => "network-wireless-symbolic",
            };
            let ssid = state
                .network
                .ssid
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let tooltip = match (ssid, state.network.strength) {
                (Some(name), Some(strength)) => format!("Wi-Fi: {name} ({}%)", strength.min(100)),
                (Some(name), None) => format!("Wi-Fi: {name}"),
                (None, Some(strength)) => format!("Wi-Fi connected ({}%)", strength.min(100)),
                (None, None) => "Wi-Fi connected".to_owned(),
            };
            (icon.to_owned(), tooltip, true)
        }
        NetworkKind::Disconnected => {
            if !state.network.available {
                (
                    "network-offline-symbolic".to_owned(),
                    "Network unavailable".to_owned(),
                    false,
                )
            } else if !state.network.wifi_enabled {
                (
                    "network-wireless-disabled-symbolic".to_owned(),
                    "Network disconnected (Wi-Fi off)".to_owned(),
                    false,
                )
            } else {
                (
                    "network-offline-symbolic".to_owned(),
                    "Network disconnected".to_owned(),
                    false,
                )
            }
        }
    };

    let (
        bluetooth_icon,
        bluetooth_tooltip,
        bluetooth_powered,
        bluetooth_connected,
        bluetooth_battery_label,
        bluetooth_battery_warning,
        bluetooth_battery_critical,
    ) = match &state.bluetooth {
        Some(bt) => {
            let connected = bt.powered && !bt.connected_devices.is_empty();
            let icon = if !bt.powered {
                "bluetooth-disabled-symbolic"
            } else if connected {
                "bluetooth-active-symbolic"
            } else {
                "bluetooth-symbolic"
            };
            let tooltip = if !bt.powered {
                "Bluetooth: off".to_owned()
            } else if bt.connected_devices.is_empty() {
                "Bluetooth: on".to_owned()
            } else {
                format!(
                    "Bluetooth: {}",
                    format_bluetooth_devices_summary(&bt.connected_devices)
                )
            };
            let headset_charge = if bt.powered {
                primary_headset_battery(&bt.connected_devices).and_then(|dev| dev.battery_percent)
            } else {
                None
            };
            let bt_label = headset_charge.map(|pct| pct.to_string());
            let bt_critical = headset_charge.is_some_and(|pct| pct <= 10);
            let bt_warning = headset_charge.is_some_and(|pct| (11..=20).contains(&pct));
            (
                Some(icon.to_owned()),
                Some(tooltip),
                bt.powered,
                connected,
                bt_label,
                bt_warning,
                bt_critical,
            )
        }
        None => (None, None, false, false, None, false, false),
    };

    let (
        battery_icon,
        battery_label,
        battery_tooltip,
        battery_charging,
        battery_warning,
        battery_critical,
    ) = match state.battery {
        Some(bat) => {
            let percent = bat.percent.min(100);
            let charging = matches!(
                bat.status,
                BatteryStatus::Charging | BatteryStatus::Full | BatteryStatus::PendingCharge
            );
            let icon = battery_icon(bat);
            let status_text = match bat.status {
                BatteryStatus::Charging => "Charging",
                BatteryStatus::Discharging => "Discharging",
                BatteryStatus::Empty => "Empty",
                BatteryStatus::Full => "Full",
                BatteryStatus::PendingCharge => "Pending charge",
                BatteryStatus::PendingDischarge => "Pending discharge",
                BatteryStatus::Unknown => "Unknown",
            };
            let duration_hint = battery_duration(bat)
                .map(|time| format!(", {time}"))
                .unwrap_or_default();
            let power_hint = bat
                .energy_rate_milliwatts
                .map(|mw| format!(", {}", format_power_watts(mw)))
                .unwrap_or_default();
            let tooltip = format!("Battery: {percent}% ({status_text}{duration_hint}{power_hint})");
            let critical = !charging && (percent <= 10 || bat.status == BatteryStatus::Empty);
            let warning = !charging && !critical && percent <= 20;

            (
                Some(icon),
                Some(percent.to_string()),
                Some(tooltip),
                charging,
                warning,
                critical,
            )
        }
        None => (None, None, None, false, false, false),
    };

    StatusIconsView {
        audio_icon,
        audio_tooltip,
        audio_muted,
        audio_volume_percent,
        network_icon,
        network_tooltip,
        network_connected,
        bluetooth_icon,
        bluetooth_tooltip,
        bluetooth_powered,
        bluetooth_connected,
        bluetooth_battery_label,
        bluetooth_battery_warning,
        bluetooth_battery_critical,
        battery_icon,
        battery_label,
        battery_tooltip,
        battery_charging,
        battery_warning,
        battery_critical,
        privacy: state.privacy,
        caffeine_active: state.inhibitors.caffeine,
        lid_awake_active: state.inhibitors.lid_awake,
    }
}

fn format_power_watts(milliwatts: u32) -> String {
    let tenths = (u64::from(milliwatts) + 50) / 100;
    if tenths == 0 {
        "<0.1 W".to_owned()
    } else {
        format!("{}.{} W", tenths / 10, tenths % 10)
    }
}

fn battery_duration(bat: rusti_services::BatteryState) -> Option<String> {
    match bat.status {
        BatteryStatus::Charging | BatteryStatus::PendingCharge => bat
            .time_to_full_secs
            .filter(plausible_battery_time)
            .map(|secs| format!("{} to full", format_duration_hm(secs))),
        BatteryStatus::Discharging | BatteryStatus::PendingDischarge => bat
            .time_to_empty_secs
            .filter(plausible_battery_time)
            .map(|secs| format!("{} left", format_duration_hm(secs))),
        _ => None,
    }
}

pub(crate) fn compact_battery(bat: rusti_services::BatteryState) -> String {
    let time = battery_duration(bat);
    let status = match bat.status {
        BatteryStatus::Full => "Charged",
        BatteryStatus::Empty => "Empty",
        BatteryStatus::Charging => "Charging",
        BatteryStatus::PendingCharge => "Plugged in",
        _ => "No estimate",
    };
    format!(
        "{}% · {}",
        bat.percent.min(100),
        time.as_deref().unwrap_or(status)
    )
}

#[test]
fn compact_battery_requires_a_plausible_matching_estimate() {
    use rusti_services::BatteryState;
    let mut b = BatteryState {
        percent: 62,
        status: BatteryStatus::Discharging,
        time_to_empty_secs: Some(8280),
        time_to_full_secs: Some(600),
        ..Default::default()
    };
    assert_eq!(compact_battery(b), "62% · 2h 18m left");
    b.time_to_empty_secs = Some(999_999);
    assert_eq!(compact_battery(b), "62% · No estimate");
    b.status = BatteryStatus::Charging;
    assert_eq!(compact_battery(b), "62% · 10m to full");
    b.status = BatteryStatus::Full;
    assert_eq!(compact_battery(b), "62% · Charged");
}

// Near-zero rates can leave months-long UPower estimates across state changes.
fn plausible_battery_time(secs: &u64) -> bool {
    (1..=7 * 86_400).contains(secs)
}

fn format_duration_hm(secs: u64) -> String {
    let hours = secs / 3_600;
    let mins = (secs % 3_600) / 60;
    if hours > 0 && mins > 0 {
        format!("{hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h")
    } else if mins > 0 {
        format!("{mins}m")
    } else {
        "<1m".to_owned()
    }
}

/// Compact CPU and RAM percentage view-model fitting inside a 36 px vertical bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemMetricsView {
    /// Clamped CPU utilization percentage (`0..=100`).
    pub cpu_percent: u8,
    /// Clamped RAM utilization percentage (`0..=100`).
    pub mem_percent: u8,
    /// Compact 2–3 char CPU display text (`"00"`..`"99"`, `"100"`).
    pub cpu_label: String,
    /// Compact 2–3 char RAM display text (`"00"`..`"99"`, `"100"`).
    pub mem_label: String,
    /// Plain-text tooltip summarizing CPU and RAM usage.
    pub tooltip: String,
}

/// Projects [`ServicesState::metrics`] into clamped, compact 2–3 char CPU/RAM labels.
#[must_use]
pub fn project_system_metrics(state: &ServicesState) -> SystemMetricsView {
    let cpu_percent = state.metrics.cpu_percent.min(100);
    let mem_percent = state.metrics.mem_percent.min(100);
    let cpu_label = format!("{cpu_percent:02}");
    let mem_label = format!("{mem_percent:02}");
    let tooltip = format!("CPU: {cpu_percent}%\nRAM: {mem_percent}%");
    SystemMetricsView {
        cpu_percent,
        mem_percent,
        cpu_label,
        mem_label,
        tooltip,
    }
}

/// Projected system tray item view-model consumed by the GTK4 bar tray container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayItemView {
    /// Stable StatusNotifierItem identifier.
    pub id: String,
    /// Plain-text tooltip string (never Pango markup; always apply via `set_tooltip_text`).
    pub tooltip: String,
    /// Validated RGBA8 pixmap buffer ready for `gdk::MemoryTexture`, if present and valid.
    pub pixmap: Option<TrayPixmap>,
    /// Themed icon name fallback (defaults to [`FALLBACK_ICON_NAME`] when absent/blank).
    pub icon_name: String,
    /// Optional custom icon theme directory advertised by the SNI item.
    pub icon_theme_path: Option<String>,
    /// Whether this item exposes a `com.canonical.dbusmenu` object path.
    pub has_menu: bool,
    /// Whether the item requests opening its menu on primary activation (`ItemIsMenu`).
    pub item_is_menu: bool,
}

/// Returns `true` when `pixmap` has valid non-zero dimensions `<= 512` px and an exact
/// `width * height * 4` RGBA8 byte buffer suitable for `gdk::MemoryTexture`.
#[must_use]
pub fn is_valid_tray_pixmap(pixmap: &TrayPixmap) -> bool {
    if pixmap.width == 0
        || pixmap.height == 0
        || pixmap.width > MAX_TRAY_PIXMAP_DIM
        || pixmap.height > MAX_TRAY_PIXMAP_DIM
    {
        return false;
    }
    if i32::try_from(pixmap.width).is_err() || i32::try_from(pixmap.height).is_err() {
        return false;
    }
    let Some(w) = usize::try_from(pixmap.width).ok() else {
        return false;
    };
    let Some(h) = usize::try_from(pixmap.height).ok() else {
        return false;
    };
    w.checked_mul(h)
        .and_then(|px| px.checked_mul(4))
        .is_some_and(|expected| pixmap.rgba.len() == expected)
}

/// Projects registered [`TrayItem`] entries into validated [`TrayItemView`] records.
///
/// - Drops items with empty/whitespace IDs.
/// - Preserves raw plain-text tooltips (falling back to `title`, then `id`) without
///   Pango markup parsing so callers can pass them directly to `set_tooltip_text`.
/// - Drops malformed or oversized [`TrayPixmap`] buffers so icon-name fallback applies cleanly.
#[must_use]
pub fn project_tray_items(items: &[TrayItem]) -> Vec<TrayItemView> {
    items
        .iter()
        .filter_map(|item| {
            let id = item.id.trim();
            if id.is_empty() {
                return None;
            }

            let tooltip = non_empty_trimmed(&item.tooltip)
                .or_else(|| non_empty_trimmed(&item.title))
                .unwrap_or(id)
                .to_owned();

            let pixmap = item
                .pixmap
                .as_ref()
                .filter(|pm| is_valid_tray_pixmap(pm))
                .cloned();

            let icon_name = item
                .icon_name
                .as_deref()
                .and_then(non_empty_trimmed)
                .unwrap_or(FALLBACK_ICON_NAME)
                .to_owned();

            let icon_theme_path = item
                .icon_theme_path
                .as_deref()
                .and_then(non_empty_trimmed)
                .map(str::to_owned);

            let has_menu = item
                .menu_path
                .as_deref()
                .and_then(non_empty_trimmed)
                .is_some();

            Some(TrayItemView {
                id: id.to_owned(),
                tooltip,
                pixmap,
                icon_name,
                icon_theme_path,
                has_menu,
                item_is_menu: item.item_is_menu,
            })
        })
        .collect()
}

fn non_empty_trimmed(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Synchronizes per-group expanded state against the active [`GroupConfig`] list.
///
/// - Drops entries for group IDs no longer present in `new_groups`.
/// - Seeds newly added groups from `!group.collapsed`.
/// - When `old_groups` is `Some` and a surviving group's `collapsed` default changed
///   in `new_groups`, resets that group's expanded state to `!group.collapsed` so live
///   config edits take effect immediately.
/// - When a surviving group's `collapsed` default is unchanged (or `old_groups` is `None`),
///   preserves the user's current manually toggled expanded state.
pub fn sync_group_expanded_state(
    expanded: &mut HashMap<String, bool>,
    old_groups: Option<&[GroupConfig]>,
    new_groups: &[GroupConfig],
) {
    let active_ids: HashSet<&str> = new_groups.iter().map(|g| g.id.as_str()).collect();
    expanded.retain(|id, _| active_ids.contains(id.as_str()));

    let mut old_collapsed_by_id: HashMap<&str, bool> = HashMap::new();
    if let Some(prev_groups) = old_groups {
        for group in prev_groups {
            old_collapsed_by_id
                .entry(group.id.as_str())
                .or_insert(group.collapsed);
        }
    }

    let mut seen_new: HashSet<&str> = HashSet::new();
    for group in new_groups {
        if !seen_new.insert(group.id.as_str()) {
            continue;
        }
        let collapsed_changed = old_collapsed_by_id
            .get(group.id.as_str())
            .is_some_and(|&prev_collapsed| prev_collapsed != group.collapsed);
        if collapsed_changed {
            expanded.insert(group.id.clone(), !group.collapsed);
        } else {
            expanded.entry(group.id.clone()).or_insert(!group.collapsed);
        }
    }
}

/// Returns `true` when any [`ModuleId::System`] module is currently visible on the bar —
/// either directly top-level in `start`/`center`/`end` or inside a 1-level collapsible
/// group whose expanded state is `true` (defaulting to `!group.collapsed` when absent from
/// `group_expanded`).
#[must_use]
pub fn any_metrics_visible(bar: &BarConfig, group_expanded: &HashMap<String, bool>) -> bool {
    for section in [&bar.start, &bar.center, &bar.end] {
        for module in section {
            match module {
                ModuleId::System => return true,
                ModuleId::Group(id) => {
                    let Some(group) = bar.groups.iter().find(|g| g.id == *id) else {
                        continue;
                    };
                    let expanded = group_expanded
                        .get(id.as_str())
                        .copied()
                        .unwrap_or(!group.collapsed);
                    if expanded
                        && group
                            .modules
                            .iter()
                            .any(|child| matches!(child, ModuleId::System))
                    {
                        return true;
                    }
                }
                _ => {}
            }
        }
    }
    false
}

/// Pure view-model for one selectable audio output sink in the Control Center.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSinkView {
    pub index: u32,
    pub name: String,
    pub description: String,
    pub icon_name: &'static str,
    pub is_active: bool,
}

/// Pure view-model for one application playback stream (`sink-input`) in the Control Center.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioStreamView {
    pub index: u32,
    pub title: String,
    pub subtitle: Option<String>,
    pub volume_percent: u16,
    pub muted: bool,
    pub mute_icon: &'static str,
    pub value_text: String,
}

/// Pure view-model for the Control Center audio output selector and per-app stream mixer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPanelView {
    pub available: bool,
    pub has_output: bool,
    pub active_sink_label: String,
    pub active_sink_icon: &'static str,
    pub sinks: Vec<AudioSinkView>,
    pub streams: Vec<AudioStreamView>,
}

fn classify_sink_icon(sink: &AudioSink) -> &'static str {
    let name_lower = sink.name.to_ascii_lowercase();
    let desc_lower = sink.description.to_ascii_lowercase();
    if name_lower.contains("bluez")
        || desc_lower.contains("headset")
        || desc_lower.contains("headphone")
        || desc_lower.contains("earbud")
        || desc_lower.contains("airpods")
    {
        if desc_lower.contains("headset") {
            "audio-headset-symbolic"
        } else {
            "audio-headphones-symbolic"
        }
    } else if name_lower.contains("hdmi")
        || desc_lower.contains("hdmi")
        || desc_lower.contains("displayport")
    {
        "audio-card-symbolic"
    } else {
        "audio-speakers-symbolic"
    }
}

fn volume_level_icon(volume_percent: u16, muted: bool) -> &'static str {
    if muted || volume_percent == 0 {
        "audio-volume-muted-symbolic"
    } else if volume_percent <= 33 {
        "audio-volume-low-symbolic"
    } else if volume_percent <= 66 {
        "audio-volume-medium-symbolic"
    } else if volume_percent > 100 {
        "audio-volume-overamplified-symbolic"
    } else {
        "audio-volume-high-symbolic"
    }
}

fn project_stream(
    stream: &AudioStream,
    sinks_by_index: &HashMap<u32, &AudioSink>,
    max_volume_percent: u16,
) -> AudioStreamView {
    let upper = max_volume_percent.max(1);
    let volume_percent = stream.volume_percent.min(upper);
    let non_default_sink = stream
        .sink_index
        .and_then(|idx| sinks_by_index.get(&idx).copied())
        .filter(|sink| !sink.is_default)
        .map(|sink| format!("on {}", sink.description));

    let subtitle = match (stream.media_name.as_deref(), non_default_sink) {
        (Some(media), Some(route)) => Some(format!("{media} · {route}")),
        (Some(media), None) => Some(media.to_owned()),
        (None, Some(route)) => Some(route),
        (None, None) => None,
    };

    let value_text = if stream.muted {
        "Muted".to_owned()
    } else {
        format!("{volume_percent}%")
    };

    AudioStreamView {
        index: stream.index,
        title: stream.app_name.clone(),
        subtitle,
        volume_percent,
        muted: stream.muted,
        mute_icon: volume_level_icon(volume_percent, stream.muted),
        value_text,
    }
}

/// Shared by the bar and Control Center. Do not copy the full stream list for one label.
pub(crate) struct ActiveSink<'a> {
    pub has_output: bool,
    pub active_sink_label: &'a str,
    pub active_sink_icon: &'static str,
}

pub(crate) fn project_active_sink(audio: Option<&AudioState>) -> ActiveSink<'_> {
    let sink = audio.and_then(|a| {
        a.sinks
            .iter()
            .find(|s| s.is_default)
            .or_else(|| a.sinks.first())
    });
    let (has_output, active_sink_label, active_sink_icon) = match (sink, audio) {
        (Some(s), _) => (true, s.description.as_str(), classify_sink_icon(s)),
        (_, Some(a)) if !a.default_sink.trim().is_empty() => {
            (true, a.default_sink.as_str(), "audio-speakers-symbolic")
        }
        (_, Some(_)) => (false, "No output device", "audio-volume-muted-symbolic"),
        (_, None) => (false, "Audio unavailable", "audio-volume-muted-symbolic"),
    };
    ActiveSink {
        has_output,
        active_sink_label,
        active_sink_icon,
    }
}

/// Projects optional [`AudioState`] into a headless Control Center audio view-model.
///
/// Clearly distinguishes unavailable audio backend (`None`), all outputs unplugged
/// (`has_output == false`), active default sink selection, and per-app playback streams
/// (including streams playing on a non-default sink without auto-rerouting them).
#[must_use]
pub fn project_audio_panel(audio: Option<&AudioState>, max_volume_percent: u16) -> AudioPanelView {
    let active = project_active_sink(audio);
    let mut panel = AudioPanelView {
        available: audio.is_some(),
        has_output: active.has_output,
        active_sink_label: active.active_sink_label.to_owned(),
        active_sink_icon: active.active_sink_icon,
        sinks: Vec::new(),
        streams: Vec::new(),
    };
    let Some(audio) = audio else {
        return panel;
    };

    panel.sinks = audio
        .sinks
        .iter()
        .map(|sink| AudioSinkView {
            index: sink.index,
            name: sink.name.clone(),
            description: sink.description.clone(),
            icon_name: classify_sink_icon(sink),
            is_active: sink.is_default,
        })
        .collect();

    let sinks_by_index: HashMap<u32, &AudioSink> =
        audio.sinks.iter().map(|sink| (sink.index, sink)).collect();

    panel.streams = audio
        .streams
        .iter()
        .map(|stream| project_stream(stream, &sinks_by_index, max_volume_percent))
        .collect();

    panel
}

/// Pure view-model for one power profile action button in the Control Center.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerProfileButtonView {
    pub profile: PowerProfile,
    pub label: &'static str,
    pub tooltip: String,
    pub active: bool,
    pub supported: bool,
}

/// Pure view-model for the Control Center Power Profiles section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerProfilesPanelView {
    pub visible: bool,
    pub active: Option<PowerProfile>,
    pub degraded_note: Option<String>,
    pub buttons: Vec<PowerProfileButtonView>,
}

/// Projects optional [`PowerProfilesState`] into a headless Control Center view-model.
///
/// Hides the section completely when the power profiles service is absent or advertises
/// no supported profiles, and disables individual unsupported profiles while reflecting
/// external active-profile changes and degradation hints.
#[must_use]
pub fn project_power_profiles_panel(state: Option<&PowerProfilesState>) -> PowerProfilesPanelView {
    let Some(state) = state.filter(|s| !s.available.is_empty()) else {
        return PowerProfilesPanelView {
            visible: false,
            active: None,
            degraded_note: None,
            buttons: Vec::new(),
        };
    };

    let performance_supported = state.available.contains(&PowerProfile::Performance);
    let degraded_reason = performance_supported
        .then(|| {
            state
                .performance_degraded
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .flatten();
    let degraded_note = degraded_reason.map(|reason| format!("Performance limited: {reason}"));

    let buttons = [
        PowerProfile::PowerSaver,
        PowerProfile::Balanced,
        PowerProfile::Performance,
    ]
    .into_iter()
    .map(|profile| {
        let supported = state.available.contains(&profile);
        let active = supported && state.active == Some(profile);
        let tooltip = if !supported {
            format!("{} (unsupported on this device)", profile.full_label())
        } else if profile == PowerProfile::Performance
            && let Some(reason) = degraded_reason
        {
            if active {
                format!("{} (active, degraded: {reason})", profile.full_label())
            } else {
                format!("{} (degraded: {reason})", profile.full_label())
            }
        } else if active {
            format!("{} (active)", profile.full_label())
        } else {
            format!("Switch to {}", profile.full_label())
        };
        PowerProfileButtonView {
            profile,
            label: profile.short_label(),
            tooltip,
            active,
            supported,
        }
    })
    .collect();

    PowerProfilesPanelView {
        visible: true,
        active: state.active.filter(|p| state.available.contains(p)),
        degraded_note,
        buttons,
    }
}

/// Pure capability-checked view-model for the Control Center MPRIS media section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaControlsView {
    pub visible: bool,
    pub title: String,
    pub artist: Option<String>,
    pub play_icon: &'static str,
    pub prev_tooltip: &'static str,
    pub play_tooltip: &'static str,
    pub next_tooltip: &'static str,
    pub can_previous: bool,
    pub can_play_pause: bool,
    pub can_next: bool,
}

/// Projects optional [`MediaState`] into capability-aware Control Center controls.
///
/// Hides the section cleanly when no player is present and disables every action that
/// the active player does not explicitly advertise support for (including when
/// `CanControl == false`).
#[must_use]
pub fn project_media_controls(media: Option<&MediaState>) -> MediaControlsView {
    let Some(media) = media else {
        return MediaControlsView {
            visible: false,
            title: String::new(),
            artist: None,
            play_icon: "media-playback-start-symbolic",
            prev_tooltip: "Previous track (unsupported)",
            play_tooltip: "Play / Pause (unsupported)",
            next_tooltip: "Next track (unsupported)",
            can_previous: false,
            can_play_pause: false,
            can_next: false,
        };
    };

    let fallback_player = media
        .player_name
        .strip_prefix("org.mpris.MediaPlayer2.")
        .unwrap_or(media.player_name.as_str())
        .trim();
    let title = {
        let trimmed = media.title.trim();
        if trimmed.is_empty() {
            if fallback_player.is_empty() {
                "Media Player".to_owned()
            } else {
                fallback_player.to_owned()
            }
        } else {
            trimmed.to_owned()
        }
    };
    let artist = {
        let trimmed = media.artist.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };

    let can_previous = media.can_control && media.can_go_previous;
    let can_play_pause = media.can_control && media.can_play_pause;
    let can_next = media.can_control && media.can_go_next;

    let (play_icon, play_tooltip) = match (media.status, can_play_pause) {
        (PlaybackStatus::Playing, true) => ("media-playback-pause-symbolic", "Pause"),
        (PlaybackStatus::Playing, false) => (
            "media-playback-pause-symbolic",
            "Pause (unsupported by player)",
        ),
        (PlaybackStatus::Paused | PlaybackStatus::Stopped, true) => {
            ("media-playback-start-symbolic", "Play")
        }
        (PlaybackStatus::Paused | PlaybackStatus::Stopped, false) => (
            "media-playback-start-symbolic",
            "Play (unsupported by player)",
        ),
    };

    MediaControlsView {
        visible: media.status != PlaybackStatus::Stopped,
        title,
        artist,
        play_icon,
        prev_tooltip: if can_previous {
            "Previous track"
        } else {
            "Previous track (unsupported by player)"
        },
        play_tooltip,
        next_tooltip: if can_next {
            "Next track"
        } else {
            "Next track (unsupported by player)"
        },
        can_previous,
        can_play_pause,
        can_next,
    }
}

/// Read-only hardware docking state inferred from live physical Wayland outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockingProfile {
    /// Internal laptop panel active alongside one or more external physical displays.
    Docked { external_count: usize },
    /// Internal laptop panel present but disabled/unpowered while external display(s) are active.
    Clamshell { external_count: usize },
    /// Only external physical display(s) present (no internal laptop panel detected).
    ExternalOnly { external_count: usize },
    /// Internal laptop panel active with no external displays connected.
    Mobile,
    /// No active physical output metadata available (e.g. compositor disconnected or headless).
    Unavailable,
}

/// Honest laptop power, battery estimate, docking profile, and hardware-gated charge-limit
/// view-model rendered inside the Control Center.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaptopControlsView {
    /// `true` when a battery or hardware charge-limit interface is present; `false` on desktops.
    pub visible: bool,
    /// Compact battery percentage and status header (e.g. `"82% · Discharging"`).
    pub battery_summary: Option<String>,
    /// Remaining battery time or honest unavailability notice.
    pub time_estimate: Option<String>,
    /// Live power draw / charge rate or honest unavailability notice.
    pub power_draw: Option<String>,
    /// Classified read-only docking profile from connected physical outputs.
    pub docking_profile: DockingProfile,
    /// Human-readable docking profile status string.
    pub docking_label: String,
    /// Honest charge-limit status (unsupported, read-only, or current writable limit).
    pub charge_limit_label: String,
    /// Current hardware charge stop threshold when reported.
    pub charge_limit_current: Option<u8>,
    /// Clickable charge-limit presets offered **only** on writable supported hardware.
    pub charge_limit_presets: Vec<u8>,
}

pub(crate) fn is_virtual_output_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.is_empty()
        || lower.starts_with("headless")
        || lower.starts_with("wl-")
        || lower.starts_with("x11-")
        || lower.starts_with("wayland-")
        || lower.starts_with("virtual-")
        || lower.starts_with("writeback-")
}

pub(crate) fn is_internal_panel_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == "edp"
        || lower.starts_with("edp-")
        || lower == "lvds"
        || lower.starts_with("lvds-")
        || lower == "dsi"
        || lower.starts_with("dsi-")
}

/// Projects live Wayland [`rusti_umbriel::Output`] snapshots into a read-only [`DockingProfile`].
///
/// Virtual outputs (such as `HEADLESS-*`) are excluded so headless sessions honestly report
/// [`DockingProfile::Unavailable`] rather than pretending to be docked.
#[must_use]
pub fn project_docking_profile(outputs: &[rusti_umbriel::Output]) -> DockingProfile {
    let mut internal_present = 0usize;
    let mut internal_active = 0usize;
    let mut external_active = 0usize;

    for output in outputs {
        if is_virtual_output_name(&output.name) {
            continue;
        }
        let active = output.enabled && output.powered;
        if is_internal_panel_name(&output.name) {
            internal_present += 1;
            if active {
                internal_active += 1;
            }
        } else if active {
            external_active += 1;
        }
    }

    if internal_active > 0 && external_active > 0 {
        DockingProfile::Docked {
            external_count: external_active,
        }
    } else if internal_present > 0 && external_active > 0 {
        DockingProfile::Clamshell {
            external_count: external_active,
        }
    } else if external_active > 0 {
        DockingProfile::ExternalOnly {
            external_count: external_active,
        }
    } else if internal_active > 0 {
        DockingProfile::Mobile
    } else {
        DockingProfile::Unavailable
    }
}

/// Projects [`ServicesState`] and connected outputs into [`LaptopControlsView`].
///
/// Unavailable time/power estimates and docking profiles are reported honestly rather than
/// fabricated, and writable charge-limit presets are populated **only** when the underlying
/// sysfs threshold attribute is both present and writable by the current user.
#[must_use]
pub fn project_laptop_controls(
    state: &ServicesState,
    outputs: &[rusti_umbriel::Output],
) -> LaptopControlsView {
    let visible = state.battery.is_some() || state.charge_limit.is_some();
    let docking_profile = project_docking_profile(outputs);
    let docking_label = match docking_profile {
        DockingProfile::Docked { external_count: 1 } => {
            "Docking: Docked (internal + 1 external)".to_owned()
        }
        DockingProfile::Docked { external_count } => {
            format!("Docking: Docked (internal + {external_count} external)")
        }
        DockingProfile::Clamshell { external_count: 1 } => {
            "Docking: Clamshell (1 external)".to_owned()
        }
        DockingProfile::Clamshell { external_count } => {
            format!("Docking: Clamshell ({external_count} external)")
        }
        DockingProfile::ExternalOnly { external_count: 1 } => {
            "Docking: External display (1)".to_owned()
        }
        DockingProfile::ExternalOnly { external_count } => {
            format!("Docking: External displays ({external_count})")
        }
        DockingProfile::Mobile => "Docking: Mobile (internal display)".to_owned(),
        DockingProfile::Unavailable => "Docking: Profile unavailable".to_owned(),
    };

    let (battery_summary, time_estimate, power_draw) = match state.battery {
        Some(bat) => {
            let percent = bat.percent.min(100);
            let status_text = match bat.status {
                BatteryStatus::Charging => "Charging",
                BatteryStatus::Discharging => "Discharging",
                BatteryStatus::Empty => "Empty",
                BatteryStatus::Full => "Full",
                BatteryStatus::PendingCharge => "Pending charge",
                BatteryStatus::PendingDischarge => "Pending discharge",
                BatteryStatus::Unknown => "Unknown",
            };
            let summary = format!("{percent}% · {status_text}");

            let estimate = match bat.status {
                BatteryStatus::Discharging | BatteryStatus::PendingDischarge => {
                    match bat.time_to_empty_secs.filter(plausible_battery_time) {
                        Some(secs) => format!("{} remaining", format_duration_hm(secs)),
                        None => "Time remaining unavailable".to_owned(),
                    }
                }
                BatteryStatus::Charging | BatteryStatus::PendingCharge => {
                    match bat.time_to_full_secs.filter(plausible_battery_time) {
                        Some(secs) => format!("{} to full", format_duration_hm(secs)),
                        None => "Time to full unavailable".to_owned(),
                    }
                }
                BatteryStatus::Full => "Fully charged".to_owned(),
                BatteryStatus::Empty => "Battery empty".to_owned(),
                BatteryStatus::Unknown => "Time estimate unavailable".to_owned(),
            };

            let draw = match bat.energy_rate_milliwatts {
                Some(mw) => {
                    let watts = format_power_watts(mw);
                    match bat.status {
                        BatteryStatus::Charging => format!("Charging at {watts}"),
                        BatteryStatus::Discharging => format!("Drawing {watts}"),
                        _ => format!("Power rate: {watts}"),
                    }
                }
                None => "Power draw unavailable".to_owned(),
            };

            (Some(summary), Some(estimate), Some(draw))
        }
        None => (None, None, None),
    };

    let (charge_limit_label, charge_limit_current, charge_limit_presets) = match &state.charge_limit
    {
        Some(cl) if cl.writable => {
            let filtered: Vec<u8> = [80u8, 100u8]
                .into_iter()
                .filter(|&preset| {
                    cl.start_threshold_percent
                        .is_none_or(|start| preset > start)
                })
                .collect();
            let presets = if filtered.iter().any(|&p| p != cl.end_threshold_percent) {
                filtered
            } else {
                Vec::new()
            };
            let label = match cl.start_threshold_percent {
                Some(start) => {
                    format!(
                        "Charge limit: {}% (start {start}%)",
                        cl.end_threshold_percent
                    )
                }
                None => format!("Charge limit: {}%", cl.end_threshold_percent),
            };
            (label, Some(cl.end_threshold_percent), presets)
        }
        Some(cl) => {
            let label = match cl.start_threshold_percent {
                Some(start) => format!(
                    "Charge limit: {}% (start {start}%, read-only)",
                    cl.end_threshold_percent
                ),
                None => format!("Charge limit: {}% (read-only)", cl.end_threshold_percent),
            };
            (label, Some(cl.end_threshold_percent), Vec::new())
        }
        None => (
            "Charge limit: Not supported on this hardware".to_owned(),
            None,
            Vec::new(),
        ),
    };

    LaptopControlsView {
        visible,
        battery_summary,
        time_estimate,
        power_draw,
        docking_profile,
        docking_label,
        charge_limit_label,
        charge_limit_current,
        charge_limit_presets,
    }
}
