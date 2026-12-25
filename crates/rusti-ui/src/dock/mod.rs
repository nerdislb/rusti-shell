//! Dock pin persistence, context menu, window picker, drag-reorder geometry, and click suppression.

mod menu;
mod picker;
mod pins;
pub(crate) mod previews;

use std::cmp::Ordering;

pub use menu::{DockMenuHost, DockMenuItem, DockMenuModel, build_dock_menu_model};
pub use picker::{
    DockPickerRefresh, DockPickerToggleGuard, DockPrimaryClick, DockWindowPickerItem,
    DockWindowPickerModel, PICKER_AUTOHIDE_DEBOUNCE, build_dock_window_picker_model,
    dock_entry_tooltip, dock_window_badge_text, picker_rows_reusable, reconcile_open_context_menu,
    reconcile_open_window_picker, resolve_dock_primary_click, resolve_live_window_focus,
};
pub use pins::{DockPinStore, default_state_path};

/// Minimum pointer travel in logical pixels before a dock press becomes a drag reorder.
pub const DRAG_THRESHOLD_PX: f64 = 6.0;

/// Interactive dock management actions emitted from the dock drag controller, context menu,
/// or multi-window picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockAction {
    /// Focus a specific live window by compositor window ID.
    FocusWindow { window_id: String },
    /// Pin an application to the dock.
    Pin { app_id: String },
    /// Unpin an application from the dock.
    Unpin { app_id: String },
    /// Move a pinned application to a specific index within the pinned list.
    MovePinned { app_id: String, target_index: usize },
    /// Shift a pinned application up (`-1`) or down (`+1`) within the pinned list.
    ShiftPinned { app_id: String, delta: isize },
    /// Remove saved dock pin overrides and restore `[dock].pinned` from `config.toml`.
    ResetPinned,
}

/// Vertical span of a pinned dock button within its parent dock container.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SlotSpan {
    pub top: f64,
    pub bottom: f64,
}

/// Visual drop-target indicator attached to a pinned dock button during drag reorder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropIndicator {
    Before(usize),
    After(usize),
}

/// Resolves the target pinned index and inset drop indicator for a vertical drag.
#[must_use]
pub fn compute_drop_target(
    from_idx: usize,
    pointer_y: f64,
    slots: &[SlotSpan],
) -> Option<(usize, Option<DropIndicator>)> {
    if slots.len() < 2 || from_idx >= slots.len() || !pointer_y.is_finite() {
        return None;
    }

    let mut best_idx = from_idx;
    let mut best_dist = f64::INFINITY;
    for (idx, span) in slots.iter().enumerate() {
        if !span.top.is_finite() || !span.bottom.is_finite() {
            continue;
        }
        let mid = (span.top + span.bottom) * 0.5;
        let dist = (pointer_y - mid).abs();
        if dist < best_dist {
            best_dist = dist;
            best_idx = idx;
        }
    }

    if !best_dist.is_finite() {
        return None;
    }

    let indicator = match best_idx.cmp(&from_idx) {
        Ordering::Less => Some(DropIndicator::Before(best_idx)),
        Ordering::Greater => Some(DropIndicator::After(best_idx)),
        Ordering::Equal => None,
    };
    Some((best_idx, indicator))
}

/// Guards dock launch/focus clicks so dragging a pinned icon or opening its context
/// menu never accidentally launches or focuses an application.
#[derive(Debug, Default)]
pub struct DockInteractionGuard {
    drag_active: bool,
    suppress_click: bool,
}

impl DockInteractionGuard {
    /// Marks a pointer drag reorder as active and suppresses any release click.
    pub fn begin_drag(&mut self) {
        self.drag_active = true;
        self.suppress_click = true;
    }

    /// Ends an active drag while keeping one-shot click suppression armed for release.
    pub fn end_drag(&mut self) {
        self.drag_active = false;
    }

    /// Cancels an active drag while keeping click suppression armed for release.
    pub fn cancel_drag(&mut self) {
        self.drag_active = false;
    }

    /// Notes that a dock context menu was opened, suppressing accidental launch clicks.
    pub fn note_context_menu_opened(&mut self) {
        self.drag_active = false;
        self.suppress_click = true;
    }

    /// Clears armed one-shot click suppression once a fresh press or idle tick runs.
    pub fn clear_click_suppression(&mut self) {
        self.suppress_click = false;
    }

    /// Returns `true` only when a dock button click is allowed to focus or launch an app.
    pub fn allow_launch_click(&mut self) -> bool {
        if self.drag_active {
            return false;
        }
        if self.suppress_click {
            self.suppress_click = false;
            return false;
        }
        true
    }
}
