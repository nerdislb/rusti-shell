//! Pure headless model and live reconciliation for multi-window dock selection.
//!
//! Umbriel's IPC protocol exposes window metadata and `window-focus`, without a
//! safe window thumbnail/preview stream, so the picker presents live titles and
//! workspace/state metadata rather than synthetic or unsafe previews.

use std::time::{Duration, Instant};

use rusti_umbriel::{CompositorState, UmbrielAction};

use crate::model::{DockEntry, DockWindow};

/// Debounce window during which a dock icon click immediately following an autohide
/// dismissal of that same app's window picker acts as a toggle-close rather than
/// reopening the picker.
pub const PICKER_AUTOHIDE_DEBOUNCE: Duration = Duration::from_millis(250);

/// Tracks autohide-initiated picker dismissals so clicking an open picker's own dock icon
/// toggles it closed even when Wayland emits `popup_done` before button release.
#[derive(Debug, Default)]
pub struct DockPickerToggleGuard {
    last_autohide: Option<(String, Instant)>,
}

impl DockPickerToggleGuard {
    /// Records that the window picker for `app_id` was dismissed by autohide at `now`.
    pub fn note_autohide_closed(&mut self, app_id: &str, now: Instant) {
        self.last_autohide = Some((app_id.to_owned(), now));
    }

    /// Clears any recorded autohide dismissal (e.g. after explicit close or window activation).
    pub fn clear(&mut self) {
        self.last_autohide = None;
    }

    /// Returns `true` (and consumes the record) if `app_id`'s picker just autohid within
    /// [`PICKER_AUTOHIDE_DEBOUNCE`], indicating the click should keep it closed.
    pub fn should_suppress_reopen(&mut self, app_id: &str, now: Instant) -> bool {
        let Some((closed_app, closed_at)) = self.last_autohide.take() else {
            return false;
        };
        closed_app.eq_ignore_ascii_case(app_id)
            && now.saturating_duration_since(closed_at) <= PICKER_AUTOHIDE_DEBOUNCE
    }
}

/// Action taken on a primary (left) click of a dock application icon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockPrimaryClick {
    /// Focus the single live window directly (preserves single-window behavior).
    FocusWindow { window_id: String },
    /// Open the window picker popover to select among multiple live windows.
    OpenWindowPicker { app_id: String },
    /// Launch a stopped pinned application via its resolved desktop command.
    Launch { command: String },
    /// Cannot focus or launch (for example, a pinned app with a missing desktop entry).
    Unavailable { app_id: String },
}

/// Single selectable live window row inside a dock window picker popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockWindowPickerItem {
    pub window_id: String,
    pub title: String,
    pub meta: Option<String>,
    pub focused: bool,
    pub urgent: bool,
    pub minimized: bool,
}

/// Pure headless view-model for a dock application's multi-window picker popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockWindowPickerModel {
    pub app_id: String,
    pub title: String,
    pub subtitle: String,
    pub windows: Vec<DockWindowPickerItem>,
}

/// Outcome of reconciling an open window picker against an updated dock snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockPickerRefresh {
    /// Keep the picker open and refresh its live window rows in place.
    Update(DockWindowPickerModel),
    /// Close the picker because no live windows remain for the application.
    Close,
}

/// Returns `true` when `next` has the exact same ordered live window IDs as `prev`,
/// allowing the UI to update titles, metadata, and focus/urgent classes in place without
/// destroying pressed row buttons or resetting scroll position.
#[must_use]
pub fn picker_rows_reusable(prev: &DockWindowPickerModel, next: &DockWindowPickerModel) -> bool {
    prev.windows.len() == next.windows.len()
        && prev
            .windows
            .iter()
            .zip(&next.windows)
            .all(|(a, b)| a.window_id == b.window_id)
}

/// Formats the compact multi-window count badge displayed on a dock icon.
///
/// Returns `None` for zero or one window so single-window icons stay uncluttered,
/// and caps counts at `"9+"` so the badge never widens the 36 logical px bar.
#[must_use]
pub fn dock_window_badge_text(window_count: usize) -> Option<String> {
    match window_count {
        0 | 1 => None,
        2..=9 => Some(window_count.to_string()),
        _ => Some("9+".to_owned()),
    }
}

/// Formats the plain-text tooltip for a dock application button.
#[must_use]
pub fn dock_entry_tooltip(entry: &DockEntry) -> String {
    if entry.pinned && !entry.running && !entry.has_desktop_entry {
        format!("{} (desktop entry missing)", entry.display_name)
    } else if entry.has_multiple_windows() {
        format!("{} ({} windows)", entry.display_name, entry.window_count())
    } else {
        entry.display_name.clone()
    }
}

/// Resolves what a primary (left) click on `entry` should do.
#[must_use]
pub fn resolve_dock_primary_click(entry: &DockEntry) -> DockPrimaryClick {
    if entry.windows.len() > 1 {
        DockPrimaryClick::OpenWindowPicker {
            app_id: entry.app_id.clone(),
        }
    } else if let Some(window) = entry.windows.first() {
        DockPrimaryClick::FocusWindow {
            window_id: window.id.clone(),
        }
    } else if let Some(command) = &entry.launch_command {
        DockPrimaryClick::Launch {
            command: command.clone(),
        }
    } else {
        DockPrimaryClick::Unavailable {
            app_id: entry.app_id.clone(),
        }
    }
}

/// Builds the window picker view-model for `entry`, or `None` when no live windows exist.
#[must_use]
pub fn build_dock_window_picker_model(entry: &DockEntry) -> Option<DockWindowPickerModel> {
    if entry.windows.is_empty() {
        return None;
    }

    let count = entry.windows.len();
    let subtitle = if count == 1 {
        "1 open window".to_owned()
    } else {
        format!("{count} open windows")
    };

    let windows = entry
        .windows
        .iter()
        .map(|window| DockWindowPickerItem {
            window_id: window.id.clone(),
            title: window.title.clone(),
            meta: format_window_meta(window),
            focused: window.focused,
            urgent: window.urgent,
            minimized: window.minimized,
        })
        .collect();

    Some(DockWindowPickerModel {
        app_id: entry.app_id.clone(),
        title: entry.display_name.clone(),
        subtitle,
        windows,
    })
}

/// Reconciles an open window picker for `open_app_id` against the latest dock projection.
#[must_use]
pub fn reconcile_open_window_picker(open_app_id: &str, entries: &[DockEntry]) -> DockPickerRefresh {
    entries
        .iter()
        .find(|entry| entry.app_id.eq_ignore_ascii_case(open_app_id))
        .and_then(build_dock_window_picker_model)
        .map_or(DockPickerRefresh::Close, DockPickerRefresh::Update)
}

/// Returns `true` if an open dock context menu for `open_app_id` still has a matching dock entry.
#[must_use]
pub fn reconcile_open_context_menu(open_app_id: &str, entries: &[DockEntry]) -> bool {
    entries
        .iter()
        .any(|entry| entry.app_id.eq_ignore_ascii_case(open_app_id))
}

/// Resolves a window focus request only when `window_id` still exists in the latest
/// compositor snapshot, preserving the exact compositor window ID and avoiding stale
/// focus actions if the window just closed.
#[must_use]
pub fn resolve_live_window_focus(
    state: &CompositorState,
    window_id: &str,
) -> Option<UmbrielAction> {
    if window_id.trim().is_empty() {
        return None;
    }
    state
        .windows()
        .iter()
        .find(|window| window.id == window_id)
        .map(|window| UmbrielAction::WindowFocus {
            window: window.id.clone(),
        })
}

fn format_window_meta(window: &DockWindow) -> Option<String> {
    let mut parts: Vec<String> = Vec::with_capacity(4);
    if let Some(ws) = &window.workspace_label {
        if ws.eq_ignore_ascii_case("scratchpad") {
            parts.push(ws.clone());
        } else {
            parts.push(format!("WS {ws}"));
        }
    }
    if window.focused {
        parts.push("Active".to_owned());
    }
    if window.urgent {
        parts.push("Urgent".to_owned());
    }
    if window.minimized {
        parts.push("Minimized".to_owned());
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}
