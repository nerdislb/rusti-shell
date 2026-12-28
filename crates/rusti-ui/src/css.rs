//! Stylesheet composition, resilient live reloading, and trailing-edge config directory watcher.
//!
//! This module avoids GTK initialization so all CSS composition, reload error recovery,
//! and filesystem watch debouncing can be unit- and integration-tested without a display.

use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

use notify::event::{AccessKind, AccessMode};
use notify::{EventKind, RecursiveMode, Watcher};
use rusti_core::config::{BarConfig, ConfigPaths, ThemeConfig};
use rusti_core::theme::generate_theme_css;
use tokio::sync::watch;

/// Trailing-edge debounce window for coalescing bursts of config/CSS file edits
/// (including editor truncate-then-write sequences).
pub const WATCH_DEBOUNCE_DURATION: Duration = Duration::from_millis(150);

const DEFAULT_OPACITY_PLACEHOLDER: &str = "alpha(@rusti_bg, 0.750)";

/// Built-in minimal dark bar stylesheet applied after generated `@define-color`
/// theme tokens and before optional user overrides in `style.css`.
///
/// Selectors avoid element-qualified prefixes (such as `window.rusti-bar`) so
/// user class overrides in `style.css` win cleanly at equal specificity.
pub const DEFAULT_BAR_CSS: &str = "\
.rusti-bar {\n\
    background-color: alpha(@rusti_bg, 0.750);\n\
    box-shadow: inset -1px 0 0 alpha(@rusti_border, 0.85);\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-bar .clock {\n\
    padding: 6px 2px;\n\
    font-size: 13px;\n\
    font-weight: 600;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-bar .clock-btn {\n\
    min-width: 26px;\n\
    min-height: 26px;\n\
    padding: 0;\n\
    margin: 0;\n\
    border-radius: 6px;\n\
    border: none;\n\
    background-image: none;\n\
    background-color: transparent;\n\
    box-shadow: none;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-bar .clock-btn:hover {\n\
    background-color: @rusti_surface_hover;\n\
}\n\
\n\
.rusti-bar .workspaces {\n\
    padding: 4px 2px;\n\
}\n\
\n\
.rusti-bar .workspace {\n\
    min-width: 22px;\n\
    min-height: 22px;\n\
    padding: 2px;\n\
    margin: 2px 0;\n\
    border-radius: 6px;\n\
    border: none;\n\
    background-image: none;\n\
    background-color: transparent;\n\
    box-shadow: none;\n\
    color: @rusti_muted;\n\
    font-size: 11px;\n\
    font-weight: 500;\n\
}\n\
\n\
.rusti-bar .workspace.occupied {\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-bar .workspace.active {\n\
    background-color: @rusti_surface;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-bar .workspace:hover {\n\
    background-color: @rusti_surface_hover;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-bar .workspace.focused {\n\
    background-color: @rusti_accent;\n\
    color: @rusti_bg;\n\
    font-weight: 700;\n\
    box-shadow: inset 0 1px 0 alpha(@rusti_fg, 0.26);\n\
}\n\
\n\
.rusti-bar .workspace.urgent {\n\
    background-color: alpha(@rusti_error, 0.28);\n\
    color: @rusti_error;\n\
    box-shadow: inset 2px 0 0 @rusti_error;\n\
}\n\
\n\
.rusti-bar .dock {\n\
    padding: 4px 2px;\n\
}\n\
\n\
.rusti-bar .dock-item {\n\
    min-width: 26px;\n\
    min-height: 26px;\n\
    padding: 3px;\n\
    margin: 2px 0;\n\
    border-radius: 6px;\n\
    border: none;\n\
    background-image: none;\n\
    background-color: transparent;\n\
    box-shadow: none;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-bar .dock-item.running {\n\
    background-color: alpha(@rusti_surface, 0.85);\n\
    box-shadow: inset 2px 0 0 alpha(@rusti_accent, 0.40);\n\
}\n\
\n\
.rusti-bar .dock-item.multi-window {\n\
    box-shadow: inset 2px 0 0 alpha(@rusti_accent, 0.70);\n\
}\n\
\n\
.rusti-bar .dock-item:hover {\n\
    background-color: @rusti_surface_hover;\n\
}\n\
\n\
.rusti-bar .dock-item.focused {\n\
    background-color: alpha(@rusti_accent, 0.25);\n\
    box-shadow: inset 2px 0 0 @rusti_accent;\n\
}\n\
\n\
.rusti-bar .dock-count-badge {\n\
    min-width: 11px;\n\
    min-height: 11px;\n\
    padding: 0 2px;\n\
    border-radius: 999px;\n\
    background-color: @rusti_accent;\n\
    color: @rusti_bg;\n\
    font-size: 9px;\n\
    font-weight: 700;\n\
}\n\
\n\
.rusti-bar .dock-item.missing-desktop {\n\
    opacity: 0.6;\n\
}\n\
\n\
.rusti-bar .dock-item.dragging {\n\
    opacity: 0.45;\n\
}\n\
\n\
.rusti-bar .dock.dock-dragging .dock-item.drop-before {\n\
    box-shadow: inset 0 2px 0 @rusti_accent;\n\
}\n\
\n\
.rusti-bar .dock.dock-dragging .dock-item.drop-after {\n\
    box-shadow: inset 0 -2px 0 @rusti_accent;\n\
}\n\
\n\
.rusti-bar .end-modules {\n\
    padding: 4px 2px;\n\
}\n\
\n\
.rusti-bar .bar-group {\n\
    padding: 2px 0;\n\
}\n\
\n\
.rusti-bar .group-content {\n\
    padding: 2px 0;\n\
}\n\
\n\
.rusti-bar .group-toggle {\n\
    min-width: 26px;\n\
    min-height: 20px;\n\
    padding: 2px;\n\
    margin: 1px 0;\n\
    border-radius: 6px;\n\
    border: none;\n\
    background-image: none;\n\
    background-color: transparent;\n\
    box-shadow: none;\n\
    color: @rusti_muted;\n\
}\n\
\n\
.rusti-bar .group-toggle:hover {\n\
    background-color: @rusti_surface_hover;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-bar .group-toggle.expanded {\n\
    background-color: alpha(@rusti_surface, 0.75);\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-bar .privacy-indicator { padding: 3px; border-radius: 8px; }\n\
.rusti-bar .privacy-mic { color: #ffbf78; background-color: alpha(#ffbf78, 0.14); }\n\
.rusti-bar .privacy-camera { color: #80e7b5; background-color: alpha(#80e7b5, 0.14); }\n\
.rusti-bar .privacy-screen { color: #c3adff; background-color: alpha(#c3adff, 0.14); }\n\
.rusti-bar .recording-indicator {\n\
    min-width: 26px;\n\
    min-height: 24px;\n\
    padding: 3px 1px;\n\
    border: none;\n\
    border-radius: 8px;\n\
    box-shadow: none;\n\
    background-image: none;\n\
    background-color: alpha(#ff5c5c, 0.18);\n\
    color: #ff6b6b;\n\
}\n\
.rusti-bar .recording-indicator:hover { background-color: alpha(#ff5c5c, 0.32); }\n\
.rusti-bar .recording-label { font-size: 10px; font-weight: 600; font-feature-settings: \"tnum\"; }\n\
\n\
.rusti-bar .status-module {\n\
    padding: 2px 0;\n\
}\n\
\n\
.rusti-bar .status-btn {\n\
    min-width: 26px;\n\
    min-height: 24px;\n\
    padding: 3px 1px;\n\
    margin: 1px 0;\n\
    border-radius: 6px;\n\
    border: none;\n\
    background-image: none;\n\
    background-color: transparent;\n\
    box-shadow: none;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-bar .status-btn:hover {\n\
    background-color: @rusti_surface_hover;\n\
}\n\
\n\
.rusti-bar .status-btn.muted,\n\
.rusti-bar .status-btn.disconnected {\n\
    color: @rusti_muted;\n\
}\n\
\n\
.rusti-bar .status-btn.active,\n\
.rusti-bar .status-btn.charging {\n\
    color: @rusti_accent;\n\
}\n\
\n\
.rusti-bar .status-btn.warning {\n\
    color: @rusti_warning;\n\
}\n\
\n\
.rusti-bar .status-btn.critical {\n\
    color: @rusti_error;\n\
}\n\
\n\
.rusti-bar .status-battery-label,\n\
.rusti-bar .status-bluetooth-label {\n\
    font-size: 9px;\n\
    font-weight: 600;\n\
    font-feature-settings: \"tnum\";\n\
    padding: 0;\n\
    margin: 0;\n\
}\n\
\n\
.rusti-bar .pill-btn {\n\
    min-width: 26px;\n\
    min-height: 24px;\n\
    padding: 3px 1px;\n\
    margin: 1px 0;\n\
    border-radius: 999px;\n\
    border: none;\n\
    background-image: none;\n\
    background-color: transparent;\n\
    box-shadow: none;\n\
    color: @rusti_muted;\n\
}\n\
\n\
.rusti-bar .custom-widget {\n\
    border-radius: 7px;\n\
    font-size: 11px;\n\
    font-weight: 600;\n\
    font-feature-settings: \"tnum\";\n\
    color: @rusti_fg;\n\
}\n\
.rusti-bar .custom-widget .widget-percent {\n\
    color: @rusti_muted;\n\
    font-size: 9px;\n\
}\n\
.rusti-bar .custom-widget.state-new {\n\
    color: @rusti_accent;\n\
    background-color: alpha(@rusti_accent, 0.14);\n\
}\n\
.rusti-bar .custom-widget.state-warning {\n\
    color: @rusti_warning;\n\
    background-color: alpha(@rusti_warning, 0.16);\n\
}\n\
.rusti-bar .custom-widget.state-critical {\n\
    color: @rusti_error;\n\
    background-color: alpha(@rusti_error, 0.22);\n\
}\n\
.rusti-bar .custom-widget.state-stale {\n\
    color: @rusti_muted;\n\
    opacity: 0.78;\n\
}\n\
.rusti-bar .custom-widget.state-unavailable {\n\
    color: @rusti_muted;\n\
    opacity: 0.62;\n\
}\n\
\n\
.rusti-bar .pill-btn:hover {\n\
    background-color: @rusti_surface_hover;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-bar .pill-btn.pill-active {\n\
    background-color: alpha(@rusti_accent, 0.22);\n\
    box-shadow: inset 2px 0 0 @rusti_accent;\n\
    color: @rusti_accent;\n\
}\n\
\n\
.rusti-bar .tray {\n\
    padding: 2px 0;\n\
}\n\
\n\
.rusti-bar .tray-btn {\n\
    min-width: 26px;\n\
    min-height: 24px;\n\
    padding: 3px 1px;\n\
    margin: 1px 0;\n\
    border-radius: 6px;\n\
    border: none;\n\
    background-image: none;\n\
    background-color: transparent;\n\
    box-shadow: none;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-bar .tray-btn:hover {\n\
    background-color: @rusti_surface_hover;\n\
}\n\
\n\
.rusti-bar .metrics-box {\n\
    min-width: 26px;\n\
    padding: 3px 1px;\n\
    margin: 1px 0;\n\
    border-radius: 6px;\n\
    background-color: alpha(@rusti_surface, 0.55);\n\
}\n\
\n\
.rusti-bar .metrics-tag {\n\
    font-size: 8px;\n\
    font-weight: 600;\n\
    color: @rusti_muted;\n\
    padding: 0;\n\
    margin: 0;\n\
}\n\
\n\
.rusti-bar .metrics-label {\n\
    font-size: 10px;\n\
    font-weight: 600;\n\
    font-feature-settings: \"tnum\";\n\
    color: @rusti_fg;\n\
    padding: 0;\n\
    margin: 0;\n\
}\n\
\n\
.rusti-control-center, .rusti-calendar, .rusti-osd-surface, .rusti-widget-dashboard { background: transparent; box-shadow: none; border: 0; }\n\
.rusti-popup-backdrop {\n\
    background-color: transparent;\n\
}\n\
\n\
.rusti-popup {\n\
    background-color: alpha(@rusti_bg, 0.90);\n\
    border: 1px solid alpha(@rusti_border, 0.9);\n\
    border-radius: 12px;\n\
    color: @rusti_fg;\n\
    box-shadow: 0 8px 24px alpha(#000000, 0.45);\n\
}\n\
\n\
.rusti-control-center .cc-heading {\n\
    font-size: 15px;\n\
    font-weight: 700;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-control-center .cc-overview .cc-slider {\n\
    padding: 6px;\n\
}\n\
\n\
.rusti-control-center .cc-root {\n\
    padding: 12px;\n\
}\n\
\n\
.rusti-control-center .cc-section {\n\
    padding: 8px;\n\
    border-radius: 10px;\n\
    background-color: alpha(@rusti_surface, 0.35);\n\
}\n\
\n\
.rusti-control-center .cc-section-title {\n\
    font-size: 11px;\n\
    font-weight: 600;\n\
    color: @rusti_muted;\n\
}\n\
\n\
.rusti-control-center .cc-value {\n\
    font-size: 11px;\n\
    font-weight: 600;\n\
    font-feature-settings: \"tnum\";\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-control-center .cc-toggle {\n\
    padding: 8px 6px;\n\
    border-radius: 8px;\n\
    border: none;\n\
    background-image: none;\n\
    background-color: alpha(@rusti_surface_hover, 0.45);\n\
    box-shadow: none;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-control-center .cc-toggle:hover {\n\
    background-color: @rusti_surface_hover;\n\
}\n\
\n\
.rusti-control-center .cc-toggle.active {\n\
    background-color: alpha(@rusti_accent, 0.24);\n\
    color: @rusti_accent;\n\
}\n\
\n\
.rusti-control-center .cc-toggle-title {\n\
    font-size: 11px;\n\
    font-weight: 600;\n\
}\n\
\n\
.rusti-control-center .cc-toggle-sub {\n\
    font-size: 10px;\n\
    color: @rusti_muted;\n\
}\n\
\n\
.rusti-control-center .cc-icon-btn,\n\
.rusti-control-center .cc-media-btn {\n\
    min-width: 28px;\n\
    min-height: 28px;\n\
    padding: 4px;\n\
    border-radius: 6px;\n\
    border: none;\n\
    background-image: none;\n\
    background-color: transparent;\n\
    box-shadow: none;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-control-center .cc-icon-btn:hover,\n\
.rusti-control-center .cc-media-btn:hover {\n\
    background-color: @rusti_surface_hover;\n\
}\n\
\n\
.rusti-control-center .cc-icon-btn.muted {\n\
    color: @rusti_muted;\n\
}\n\
\n\
.rusti-control-center .cc-slider trough {\n\
    min-height: 6px;\n\
    margin: 0;\n\
    border: none;\n\
    border-radius: 999px;\n\
    background-color: alpha(@rusti_border, 0.9);\n\
}\n\
\n\
.rusti-control-center .cc-slider highlight {\n\
    margin: 0;\n\
    border: none;\n\
    border-radius: 999px;\n\
    background-color: @rusti_accent;\n\
}\n\
\n\
.rusti-control-center .cc-slider slider {\n\
    min-width: 14px;\n\
    min-height: 14px;\n\
    margin: -4px;\n\
    border: none;\n\
    border-radius: 999px;\n\
    background-color: @rusti_fg;\n\
    box-shadow: 0 1px 3px alpha(#000000, 0.45);\n\
}\n\
\n\
.rusti-control-center .cc-sink-toggle,\n\
.rusti-control-center .cc-sink-item {\n\
    padding: 5px 8px;\n\
    border-radius: 6px;\n\
    border: none;\n\
    background-image: none;\n\
    background-color: transparent;\n\
    box-shadow: none;\n\
    color: @rusti_fg;\n\
    font-size: 11px;\n\
}\n\
\n\
.rusti-control-center .cc-sink-toggle:hover,\n\
.rusti-control-center .cc-sink-item:hover {\n\
    background-color: @rusti_surface_hover;\n\
}\n\
\n\
.rusti-control-center .cc-sink-item.active {\n\
    background-color: alpha(@rusti_accent, 0.18);\n\
    color: @rusti_accent;\n\
}\n\
\n\
.rusti-control-center .cc-sink-badge {\n\
    font-size: 9px;\n\
    font-weight: 700;\n\
    padding: 1px 6px;\n\
    border-radius: 999px;\n\
    background-color: alpha(@rusti_accent, 0.22);\n\
    color: @rusti_accent;\n\
}\n\
\n\
.rusti-control-center .cc-streams-section {\n\
    margin-top: 4px;\n\
    padding-top: 6px;\n\
    border-top: 1px solid alpha(@rusti_border, 0.6);\n\
}\n\
\n\
.rusti-control-center .cc-subsection-title {\n\
    font-size: 10px;\n\
    font-weight: 600;\n\
    color: @rusti_muted;\n\
}\n\
\n\
.rusti-control-center .cc-stream-row {\n\
    padding: 2px 0;\n\
}\n\
\n\
.rusti-control-center .cc-stream-title {\n\
    font-size: 11px;\n\
    font-weight: 600;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-control-center .cc-stream-sub {\n\
    font-size: 10px;\n\
    color: @rusti_muted;\n\
}\n\
\n\
.rusti-control-center .cc-stream-value {\n\
    font-size: 10px;\n\
    font-feature-settings: \"tnum\";\n\
    color: @rusti_muted;\n\
}\n\
\n\
.rusti-control-center .cc-media-btn:disabled {\n\
    opacity: 0.35;\n\
}\n\
\n\
.rusti-control-center .cc-profile-btn {\n\
    min-height: 28px;\n\
    padding: 4px 6px;\n\
    border-radius: 7px;\n\
    border: none;\n\
    background-image: none;\n\
    background-color: alpha(@rusti_surface_hover, 0.45);\n\
    box-shadow: none;\n\
    color: @rusti_fg;\n\
    font-size: 11px;\n\
    font-weight: 500;\n\
}\n\
\n\
.rusti-control-center .cc-profile-btn:hover {\n\
    background-color: @rusti_surface_hover;\n\
}\n\
\n\
.rusti-control-center .cc-profile-btn.active {\n\
    background-color: alpha(@rusti_accent, 0.22);\n\
    color: @rusti_accent;\n\
    font-weight: 600;\n\
}\n\
\n\
.rusti-control-center .cc-profile-btn:disabled {\n\
    opacity: 0.35;\n\
}\n\
\n\
.rusti-control-center .cc-profile-note {\n\
    font-size: 10px;\n\
    color: @rusti_warning;\n\
}\n\
\n\
.rusti-control-center .cc-media-title {\n\
    font-size: 12px;\n\
    font-weight: 600;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-control-center .cc-media-artist {\n\
    font-size: 11px;\n\
    color: @rusti_muted;\n\
}\n\
\n\
.rusti-control-center .cc-session-btn label { font-size: 12px; }\n\
.rusti-control-center .cc-session-btn {\n\
    min-height: 32px;\n\
    padding: 6px 2px;\n\
    border-radius: 8px;\n\
    border: none;\n\
    background-image: none;\n\
    background-color: alpha(@rusti_surface_hover, 0.45);\n\
    box-shadow: none;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-control-center .cc-session-btn:hover {\n\
    background-color: @rusti_surface_hover;\n\
}\n\
\n\
.rusti-control-center .cc-session-btn.destructive:hover {\n\
    background-color: alpha(@rusti_error, 0.2);\n\
    color: @rusti_error;\n\
}\n\
\n\
.rusti-control-center .cc-session-btn.confirm-armed {\n\
    background-color: @rusti_error;\n\
    color: @rusti_bg;\n\
}\n\
\n\
.rusti-control-center .cc-confirm-banner {\n\
    font-size: 11px;\n\
    font-weight: 600;\n\
    color: @rusti_warning;\n\
    padding: 2px 4px;\n\
}\n\
\n\
.rusti-calendar .calendar-root {\n\
    padding: 12px;\n\
}\n\
\n\
.rusti-calendar .calendar-date-header {\n\
    font-size: 13px;\n\
    font-weight: 600;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-calendar .calendar-today-btn {\n\
    padding: 3px 8px;\n\
    border-radius: 6px;\n\
    border: none;\n\
    background-image: none;\n\
    background-color: alpha(@rusti_surface, 0.8);\n\
    box-shadow: none;\n\
    color: @rusti_accent;\n\
    font-size: 11px;\n\
    font-weight: 600;\n\
}\n\
\n\
.rusti-calendar .calendar-today-btn:hover {\n\
    background-color: @rusti_surface_hover;\n\
}\n\
\n\
.rusti-calendar .rusti-calendar-widget {\n\
    background-color: transparent;\n\
    border: none;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-bar .notification-badge {\n\
    min-width: 24px;\n\
    min-height: 23px;\n\
    padding: 0;\n\
    border: none;\n\
    border-radius: 7px;\n\
    font-size: 11px;\n\
    font-weight: 600;\n\
    background: @rusti_surface;\n\
    color: @rusti_muted;\n\
    box-shadow: none;\n\
}\n\
.rusti-bar .notification-badge.active {\n\
    background: alpha(@rusti_accent, 0.18);\n\
    color: @rusti_accent;\n\
}\n\
.rusti-notification { background: transparent; box-shadow: none; }\n\
.notification-card {\n\
    background: alpha(@rusti_bg, 0.95);\n\
    color: @rusti_fg;\n\
    padding: 10px 13px 12px;\n\
    border-radius: 12px;\n\
    border: 1px solid alpha(@rusti_border, 0.85);\n\
}\n\
.rusti-control-center .notification-card { background: @rusti_surface; }\n\
.notification-source { color: @rusti_muted; font-size: 11px; font-weight: 600; }\n\
.notification-source.unread { color: @rusti_accent; }\n\
.notification-title { font-size: 14px; font-weight: 600; color: @rusti_fg; }\n\
.notification-body { font-size: 13px; color: @rusti_fg; }\n\
.notification-card button {\n\
    background: transparent;\n\
    box-shadow: none;\n\
    border: none;\n\
    min-height: 0;\n\
    min-width: 0;\n\
    padding: 0;\n\
    border-radius: 6px;\n\
    color: @rusti_fg;\n\
}\n\
.notification-card .notification-dismiss { padding: 3px; color: @rusti_muted; }\n\
.notification-card .notification-action {\n\
    background: alpha(@rusti_accent, 0.12);\n\
    padding: 5px 8px;\n\
    font-size: 12px;\n\
    color: @rusti_accent;\n\
}\n\
.notification-card button:hover, .rusti-bar .notification-badge:hover { background: @rusti_surface_hover; }\n\
.rusti-capture { background: linear-gradient(transparent, transparent); box-shadow: none; }\n\
.capture-card {\n\
    background: alpha(@rusti_bg, 0.96);\n\
    color: @rusti_fg;\n\
    padding: 11px 12px 12px;\n\
    border-radius: 12px;\n\
    border: 1px solid alpha(@rusti_border, 0.85);\n\
}\n\
.capture-card .capture-icon { color: @rusti_accent; }\n\
.capture-card.problem .capture-icon { color: @rusti_warning; }\n\
.capture-card .capture-status { font-size: 13px; font-weight: 600; }\n\
.capture-card .capture-thumbnail { border-radius: 7px; }\n\
.capture-card button {\n\
    min-width: 0;\n\
    min-height: 0;\n\
    border: none;\n\
    border-radius: 6px;\n\
    box-shadow: none;\n\
    background: transparent;\n\
    color: @rusti_muted;\n\
}\n\
.capture-card .capture-close { padding: 3px; }\n\
.capture-card .capture-action {\n\
    padding: 5px 8px;\n\
    font-size: 12px;\n\
    background: alpha(@rusti_accent, 0.12);\n\
    color: @rusti_accent;\n\
}\n\
.capture-card button:hover { background: @rusti_surface_hover; }\n\
.rusti-osd {\n\
    background: alpha(mix(@rusti_bg, @rusti_accent, 0.035), 0.92);\n\
    border: 1px solid alpha(@rusti_fg, 0.19);\n\
    border-radius: 14px;\n\
    color: @rusti_fg;\n\
    box-shadow: inset 0 1px alpha(@rusti_fg, 0.06);\n\
}\n\
\n\
.rusti-osd .osd-pill {\n\
    padding: 9px 15px 9px 10px;\n\
}\n\
\n\
.rusti-osd .osd-icon {\n\
    color: @rusti_accent;\n\
    background-color: alpha(@rusti_accent, 0.13);\n\
    border-radius: 9px;\n\
    padding: 7px;\n\
}\n\
\n\
.rusti-osd .osd-label {\n\
    font: bold 12px monospace;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-osd.muted .osd-icon {\n\
    color: @rusti_warning;\n\
    background-color: alpha(@rusti_warning, 0.14);\n\
}\n\
\n\
.rusti-osd .osd-progress trough,\n\
.rusti-osd .osd-progress progress {\n\
    margin: 0;\n\
    border: 0;\n\
    box-shadow: none;\n\
}\n\
\n\
.rusti-osd .osd-progress trough {\n\
    min-height: 6px;\n\
    border-radius: 999px;\n\
    background-color: alpha(@rusti_fg, 0.16);\n\
}\n\
\n\
.rusti-osd .osd-progress progress {\n\
    min-height: 6px;\n\
    border-radius: 999px;\n\
    background-color: @rusti_accent;\n\
}\n\
\n\
.rusti-osd.muted .osd-progress progress {\n\
    background-color: @rusti_muted;\n\
}\n\
\n\
.rusti-tray-menu contents {\n\
    background-color: alpha(@rusti_bg, 0.94);\n\
    border: 1px solid alpha(@rusti_border, 0.9);\n\
    border-radius: 10px;\n\
    padding: 6px;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-tray-menu .tray-menu-item {\n\
    padding: 6px 10px;\n\
    border-radius: 6px;\n\
    border: none;\n\
    background-image: none;\n\
    background-color: transparent;\n\
    box-shadow: none;\n\
    color: @rusti_fg;\n\
    font-size: 12px;\n\
}\n\
\n\
.rusti-tray-menu .tray-menu-item:hover {\n\
    background-color: @rusti_surface_hover;\n\
}\n\
\n\
.rusti-tray-menu .tray-menu-separator {\n\
    margin: 4px 2px;\n\
    background-color: alpha(@rusti_border, 0.75);\n\
}\n\
\n\
.rusti-tray-menu .tray-submenu-box {\n\
    padding: 2px 0 2px 12px;\n\
}\n\
\n\
.rusti-preview {\n\
    background-color: @rusti_bg;\n\
    border-radius: 7px;\n\
    box-shadow: inset 0 0 0 1px @rusti_border;\n\
}\n\
.preview-name { font-weight: 600; font-size: 12px; }\n\
.rusti-dock-menu contents {\n\
    background-color: alpha(@rusti_bg, 0.94);\n\
    border: 1px solid alpha(@rusti_border, 0.9);\n\
    border-radius: 10px;\n\
    padding: 6px;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-dock-menu .dock-menu-title {\n\
    padding: 4px 10px 2px 10px;\n\
    color: @rusti_fg;\n\
    font-size: 12px;\n\
    font-weight: 600;\n\
}\n\
\n\
.rusti-dock-menu .dock-menu-subtitle {\n\
    padding: 0 10px 4px 10px;\n\
    color: @rusti_muted;\n\
    font-size: 11px;\n\
}\n\
\n\
.rusti-dock-menu .dock-menu-item {\n\
    padding: 6px 10px;\n\
    border-radius: 6px;\n\
    border: none;\n\
    background-image: none;\n\
    background-color: transparent;\n\
    box-shadow: none;\n\
    color: @rusti_fg;\n\
    font-size: 12px;\n\
}\n\
\n\
.rusti-dock-menu .dock-menu-item:hover {\n\
    background-color: @rusti_surface_hover;\n\
}\n\
\n\
.rusti-dock-menu .dock-menu-item:disabled {\n\
    color: @rusti_muted;\n\
    opacity: 0.55;\n\
}\n\
\n\
.rusti-dock-menu .dock-menu-separator {\n\
    margin: 4px 2px;\n\
    background-color: alpha(@rusti_border, 0.75);\n\
}\n\
\n\
.rusti-dock-menu .dock-window-item {\n\
    padding: 6px 10px;\n\
    border-radius: 6px;\n\
    border: none;\n\
    background-image: none;\n\
    background-color: transparent;\n\
    box-shadow: none;\n\
    color: @rusti_fg;\n\
    font-size: 12px;\n\
}\n\
\n\
.rusti-dock-menu .dock-window-item:hover {\n\
    background-color: @rusti_surface_hover;\n\
}\n\
\n\
.rusti-dock-menu .dock-window-item.focused {\n\
    background-color: alpha(@rusti_accent, 0.18);\n\
    box-shadow: inset 2px 0 0 @rusti_accent;\n\
}\n\
\n\
.rusti-dock-menu .dock-window-item.urgent {\n\
    box-shadow: inset 2px 0 0 @rusti_error;\n\
}\n\
\n\
.rusti-dock-menu .dock-window-title {\n\
    color: @rusti_fg;\n\
    font-size: 12px;\n\
}\n\
\n\
.rusti-dock-menu .dock-window-meta {\n\
    color: @rusti_muted;\n\
    font-size: 11px;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-update-header { padding: 14px 12px 0; }\n\
.rusti-widget-dashboard .wd-update { background: @rusti_accent; color: @rusti_bg; border-radius: 9px; font-weight: 700; padding: 6px 16px; }\n\
.rusti-widget-dashboard .wd-update:hover { background: mix(@rusti_accent, @rusti_fg, 0.18); }\n\
.rusti-widget-dashboard .wd-columns { color: @rusti_muted; font-size: 11px; font-weight: 600; }\n\
.rusti-widget-dashboard .wd-package { padding: 7px 0; border-top: 1px solid alpha(@rusti_border, 0.6); font-size: 12px; }\n\
.rusti-widget-dashboard .wd-package label:first-child { font-weight: 600; }\n\
.rusti-widget-dashboard .wd-package label:nth-child(2) { color: @rusti_muted; }\n\
.rusti-widget-dashboard .wd-package label:last-child { color: @rusti_accent; }\n\
.rusti-widget-dashboard .wd-refresh { background: alpha(@rusti_accent, 0.13); color: @rusti_fg; border-radius: 9px; font-weight: 600; padding: 6px 12px; }\n\
.rusti-widget-dashboard .wd-refresh:hover { background: alpha(@rusti_accent, 0.23); }\n\
.rusti-widget-dashboard .wd-refresh:disabled, .rusti-widget-dashboard .wd-update:disabled { opacity: 0.55; }\n\
.rusti-widget-dashboard .wd-root {\n\
    padding: 12px;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-title {\n\
    font-size: 13px;\n\
    font-weight: 600;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-subtitle {\n\
    font-size: 11px;\n\
    color: @rusti_muted;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-badge {\n\
    padding: 2px 7px;\n\
    border-radius: 999px;\n\
    font-size: 10px;\n\
    font-weight: 600;\n\
    background-color: alpha(@rusti_surface_hover, 0.8);\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-badge.state-warning {\n\
    background-color: alpha(@rusti_warning, 0.22);\n\
    color: @rusti_warning;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-badge.state-critical {\n\
    background-color: alpha(@rusti_error, 0.24);\n\
    color: @rusti_error;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-badge.state-stale,\n\
.rusti-widget-dashboard .wd-badge.state-unavailable {\n\
    background-color: alpha(@rusti_muted, 0.20);\n\
    color: @rusti_muted;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-warning-banner {\n\
    padding: 7px 9px;\n\
    border-radius: 8px;\n\
    font-size: 11px;\n\
    font-weight: 600;\n\
    background-color: alpha(@rusti_warning, 0.16);\n\
    color: @rusti_warning;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-warning-banner.state-critical {\n\
    background-color: alpha(@rusti_error, 0.20);\n\
    color: @rusti_error;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-section {\n\
    padding: 9px 10px;\n\
    border-radius: 10px;\n\
    background-color: alpha(@rusti_surface, 0.65);\n\
}\n\
\n\
.rusti-widget-dashboard .wd-section.state-stale,\n\
.rusti-widget-dashboard .wd-section.state-unavailable {\n\
    opacity: 0.85;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-openai { background: white; border-radius: 50%; }\n\
.rusti-widget-dashboard .wd-section-title {\n\
    font-size: 12px;\n\
    font-weight: 600;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-section-summary,\n\
.rusti-widget-dashboard .wd-meter-detail,\n\
.rusti-widget-dashboard .wd-empty {\n\
    font-size: 11px;\n\
    color: @rusti_muted;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-meter-label {\n\
    font-size: 11px;\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-meter-value {\n\
    font-size: 11px;\n\
    font-weight: 600;\n\
    font-feature-settings: \"tnum\";\n\
    color: @rusti_fg;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-meter-value.state-warning {\n\
    color: @rusti_warning;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-meter-value.state-critical {\n\
    color: @rusti_error;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-meter-value.state-stale,\n\
.rusti-widget-dashboard .wd-meter-value.state-unavailable {\n\
    color: @rusti_muted;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-meter-bar trough {\n\
    min-height: 5px;\n\
    border-radius: 999px;\n\
    background-color: alpha(@rusti_border, 0.85);\n\
}\n\
\n\
.rusti-widget-dashboard .wd-meter-bar progress {\n\
    min-height: 5px;\n\
    border-radius: 999px;\n\
    background-color: @rusti_accent;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-meter-bar.state-warning progress {\n\
    background-color: @rusti_warning;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-meter-bar.state-critical progress {\n\
    background-color: @rusti_error;\n\
}\n\
\n\
.rusti-widget-dashboard .wd-meter-bar.state-stale progress {\n\
    background-color: @rusti_muted;\n\
}\n";

/// Composed GTK4 stylesheet bundle containing generated theme tokens, built-in
/// minimal bar rules, and optional user `style.css` overrides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyleBundle {
    theme_css: String,
    user_css: Option<String>,
    combined: String,
}

impl StyleBundle {
    /// Builds a fallback bundle using only generated theme tokens and built-in default rules.
    #[must_use]
    pub fn from_theme_defaults(theme: &ThemeConfig) -> Self {
        let theme_css = generate_theme_css(theme);
        let combined = compose_css(&theme_css, BarConfig::DEFAULT_OPACITY, None);
        Self {
            theme_css,
            user_css: None,
            combined,
        }
    }

    /// Returns the composed GTK4 CSS string with default bar opacity.
    #[must_use]
    pub fn combined_css(&self) -> &str {
        &self.combined
    }

    /// Returns the generated `@define-color` and base font/radius CSS block.
    #[must_use]
    pub fn theme_css(&self) -> &str {
        &self.theme_css
    }

    /// Returns the raw user `style.css` contents if a user stylesheet was loaded.
    #[must_use]
    pub fn user_css(&self) -> Option<&str> {
        self.user_css.as_deref()
    }

    /// Returns `true` when this bundle includes a user `style.css` file.
    #[must_use]
    pub fn has_user_css(&self) -> bool {
        self.user_css.is_some()
    }

    /// Returns `true` when this bundle includes non-blank user `style.css` content.
    #[must_use]
    pub fn has_non_empty_user_css(&self) -> bool {
        self.user_css
            .as_deref()
            .is_some_and(|contents| !contents.trim().is_empty())
    }

    /// Renders the full CSS cascade with the given bar surface opacity applied
    /// to the built-in default `.rusti-bar` background rule (user `.rusti-bar`
    /// overrides win at equal specificity because they appear last).
    #[must_use]
    pub fn css_with_bar_opacity(&self, opacity: f64) -> String {
        self.css_with_bar_opacity_for_gtk_minor(opacity, gtk4::minor_version())
    }

    /// Returns a new [`StyleBundle`] using `theme` tokens while preserving this bundle's
    /// already-loaded user `style.css` contents without reading from disk.
    #[must_use]
    pub fn with_theme(&self, theme: &ThemeConfig) -> Self {
        let theme_css = generate_theme_css(theme);
        let combined = compose_css(
            &theme_css,
            BarConfig::DEFAULT_OPACITY,
            self.user_css.as_deref(),
        );
        Self {
            theme_css,
            user_css: self.user_css.clone(),
            combined,
        }
    }

    /// Renders the stylesheet with `opacity` using an explicit GTK4 minor version.
    ///
    /// Built-in `backdrop-filter` rules are emitted only when `gtk_minor >= 24`,
    /// targeting visible panel surfaces while leaving `.rusti-popup-backdrop` and
    /// transparent wrapper windows unblurred.
    #[must_use]
    pub fn css_with_bar_opacity_for_gtk_minor(&self, opacity: f64, gtk_minor: u32) -> String {
        compose_css_for_gtk_minor(
            &self.theme_css,
            opacity,
            self.user_css.as_deref(),
            gtk_minor,
        )
    }
}

/// Native GTK 4.24+ background blur rules for visible panel surfaces only.
///
/// Explicitly excludes `.rusti-popup-backdrop` and all transparent outer shell
/// windows so Wayland `ext_background_effect_v1` blurs only the panel regions.
pub const NATIVE_BLUR_CSS: &str = "\
.rusti-bar .bar-root { backdrop-filter: blur(12px); }\n\
.rusti-popup { backdrop-filter: blur(12px); }\n\
.rusti-launcher .palette { backdrop-filter: blur(12px); }\n\
.rusti-osd { backdrop-filter: blur(12px); }\n\
.rusti-notification .notification-card { backdrop-filter: blur(12px); }\n";

/// Returns the built-in native GTK4 `backdrop-filter` CSS rules for `gtk_minor`.
///
/// Returns an empty string on GTK < 4.24 so older CSS parsers emit zero warnings.
#[must_use]
pub const fn native_blur_css_for_gtk_minor(gtk_minor: u32) -> &'static str {
    if gtk_minor >= 24 { NATIVE_BLUR_CSS } else { "" }
}

/// Loads and composes a [`StyleBundle`] from `theme` and `paths.style_file`.
///
/// A missing `style.css` file succeeds with the built-in minimal default stylesheet.
/// Unreadable files, directories, invalid UTF-8, or broken symlinks return `Err`.
pub fn load_style_bundle(paths: &ConfigPaths, theme: &ThemeConfig) -> Result<StyleBundle, String> {
    let theme_css = generate_theme_css(theme);

    let user_css = match fs::read_to_string(&paths.style_file) {
        Ok(contents) => Some(contents),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if fs::symlink_metadata(&paths.style_file).is_ok() {
                return Err(format!(
                    "failed to read {}: broken symlink",
                    paths.style_file.display()
                ));
            }
            None
        }
        Err(err) => {
            return Err(format!(
                "failed to read {}: {err}",
                paths.style_file.display()
            ));
        }
    };

    let combined = compose_css(&theme_css, BarConfig::DEFAULT_OPACITY, user_css.as_deref());
    Ok(StyleBundle {
        theme_css,
        user_css,
        combined,
    })
}

fn compose_css(theme_css: &str, bar_opacity: f64, user_css: Option<&str>) -> String {
    compose_css_for_gtk_minor(theme_css, bar_opacity, user_css, gtk4::minor_version())
}

fn compose_css_for_gtk_minor(
    theme_css: &str,
    bar_opacity: f64,
    user_css: Option<&str>,
    gtk_minor: u32,
) -> String {
    let clamped_opacity = if bar_opacity.is_finite() {
        bar_opacity.clamp(0.0, 1.0)
    } else {
        BarConfig::DEFAULT_OPACITY
    };
    let default_rules = DEFAULT_BAR_CSS.replacen(
        DEFAULT_OPACITY_PLACEHOLDER,
        &format!("alpha(@rusti_bg, {clamped_opacity:.3})"),
        1,
    );
    let palette_css = include_str!("launcher/palette.css");
    let overview_css = include_str!("popup/overview.css");
    let blur_css = native_blur_css_for_gtk_minor(gtk_minor);

    let mut out = String::with_capacity(
        theme_css.len()
            + default_rules.len()
            + palette_css.len()
            + overview_css.len()
            + blur_css.len()
            + user_css.map_or(0, str::len)
            + 8,
    );
    out.push_str(theme_css);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push('\n');
    out.push_str(&default_rules);
    out.push('\n');
    out.push_str(palette_css);
    out.push('\n');
    out.push_str(overview_css);
    crate::launcher::colors::css(&mut out);
    out.push_str(include_str!("extensions/style.css"));
    out.push_str(include_str!("access.css"));
    crate::bar::ember::append_css(&mut out, clamped_opacity);
    // A layer rule alone is not enough on GTK 4.24+: GTK must also mark each
    // panel's Wayland background-effect region. Emit after built-in panel rules
    // and strictly before user overrides, while keeping older CSS parsers clean.
    if !blur_css.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(blur_css);
        out.push_str(".ember-card, .ember-menu-body { backdrop-filter: blur(18px); }\n");
        // With Cairo, recomputing a backdrop for each sliding card
        // costs more than a frame. Restore native blur at the endpoint.
        out.push_str(".ember-stage.in-motion .ember-card { backdrop-filter: none; }\n");
        // The dock already blurs this rectangle. A second compositor blur
        // on the transparent content layer washes out the thin outline.
        out.push_str("window.ember-attached .rusti-popup, window.ember-attached .palette { backdrop-filter: none; }\n");
    }
    if let Some(user) = user_css
        && !user.is_empty()
    {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
        out.push_str(user);
    }
    out
}

/// Resilient holder of the latest valid [`StyleBundle`].
///
/// Failed reloads preserve the previously active valid CSS intact and record
/// the diagnostic message in [`Self::last_error`].
#[derive(Debug, Clone)]
pub struct StyleManager {
    current: StyleBundle,
    had_non_empty_user_css: bool,
    last_error: Option<String>,
}

impl StyleManager {
    /// Creates a new [`StyleManager`] initialized with a valid [`StyleBundle`].
    #[must_use]
    pub fn new(initial: StyleBundle) -> Self {
        let had_non_empty_user_css = initial.has_non_empty_user_css();
        Self {
            current: initial,
            had_non_empty_user_css,
            last_error: None,
        }
    }

    /// Loads the initial [`StyleBundle`] from `paths` and `theme`, falling back to
    /// built-in theme defaults and recording [`Self::last_error`] if `style.css` cannot be read.
    #[must_use]
    pub fn load_or_default(paths: &ConfigPaths, theme: &ThemeConfig) -> Self {
        Self::load_or_default_with_validator(paths, theme, |_| Ok(()))
    }

    /// Loads and validates the initial [`StyleBundle`] from `paths` and `theme`,
    /// falling back to built-in theme defaults and recording [`Self::last_error`]
    /// if `style.css` cannot be read or fails `validate`.
    #[must_use]
    pub fn load_or_default_with_validator<F>(
        paths: &ConfigPaths,
        theme: &ThemeConfig,
        validate: F,
    ) -> Self
    where
        F: FnOnce(&str) -> Result<(), String>,
    {
        match load_style_bundle(paths, theme) {
            Ok(bundle) => match validate(bundle.combined_css()) {
                Ok(()) => Self::new(bundle),
                Err(err) => Self {
                    current: StyleBundle::from_theme_defaults(theme),
                    had_non_empty_user_css: false,
                    last_error: Some(err),
                },
            },
            Err(err) => Self {
                current: StyleBundle::from_theme_defaults(theme),
                had_non_empty_user_css: false,
                last_error: Some(err),
            },
        }
    }

    /// Returns the active composed CSS string.
    #[must_use]
    pub fn current_css(&self) -> &str {
        self.current.combined_css()
    }

    /// Renders the active stylesheet with `bar.opacity` applied to the default bar background.
    #[must_use]
    pub fn css_for_bar(&self, bar: &BarConfig) -> String {
        self.current.css_with_bar_opacity(bar.opacity)
    }

    /// Returns the active [`StyleBundle`].
    #[must_use]
    pub fn bundle(&self) -> &StyleBundle {
        &self.current
    }

    /// Returns the most recent stylesheet load/reload error, if any.
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Reloads the stylesheet from `paths` and `theme`.
    ///
    /// Returns `Ok(true)` if the composed CSS changed, `Ok(false)` if unchanged,
    /// or `Err(message)` while preserving the previous valid stylesheet intact.
    pub fn reload(&mut self, paths: &ConfigPaths, theme: &ThemeConfig) -> Result<bool, String> {
        self.reload_with_validator(paths, theme, |_| Ok(()))
    }

    /// Reloads the stylesheet from `paths` and `theme`, validating the candidate
    /// composed CSS with `validate` before activating it.
    ///
    /// If `style.css` previously contained non-blank CSS and is now missing or
    /// empty/whitespace-only, or if `validate` returns `Err(message)`, the previous
    /// valid stylesheet is preserved intact and [`Self::last_error`] is updated.
    pub fn reload_with_validator<F>(
        &mut self,
        paths: &ConfigPaths,
        theme: &ThemeConfig,
        validate: F,
    ) -> Result<bool, String>
    where
        F: FnOnce(&str) -> Result<(), String>,
    {
        let next = match load_style_bundle(paths, theme) {
            Ok(bundle) => bundle,
            Err(err) => {
                self.last_error = Some(err.clone());
                return Err(err);
            }
        };

        if self.had_non_empty_user_css {
            match next.user_css() {
                None => {
                    let err = format!(
                        "stylesheet {} is missing during reload",
                        paths.style_file.display()
                    );
                    self.last_error = Some(err.clone());
                    return Err(err);
                }
                Some(contents) if contents.trim().is_empty() => {
                    let err = format!(
                        "stylesheet {} is empty during reload",
                        paths.style_file.display()
                    );
                    self.last_error = Some(err.clone());
                    return Err(err);
                }
                Some(_) => {}
            }
        }

        if let Err(err) = validate(next.combined_css()) {
            self.last_error = Some(err.clone());
            return Err(err);
        }

        let changed = next.combined != self.current.combined;
        self.had_non_empty_user_css = next.has_non_empty_user_css();
        self.current = next;
        self.last_error = None;
        Ok(changed)
    }

    /// Validates a candidate stylesheet recomposed from `theme` and the currently active
    /// in-memory user CSS without reading `style.css` from disk or mutating [`Self::last_error`].
    pub fn preview_theme_with_validator<F>(
        &self,
        theme: &ThemeConfig,
        validate: F,
    ) -> Result<StyleBundle, String>
    where
        F: FnOnce(&str) -> Result<(), String>,
    {
        let next = self.current.with_theme(theme);
        validate(next.combined_css())?;
        Ok(next)
    }

    /// Applies `theme` against the currently active in-memory user CSS after passing `validate`,
    /// without reading `style.css` from disk or overwriting [`Self::last_error`].
    ///
    /// Returns `Ok(true)` if the composed CSS changed, or `Err` while retaining the previous
    /// valid bundle unchanged.
    pub fn apply_theme_with_validator<F>(
        &mut self,
        theme: &ThemeConfig,
        validate: F,
    ) -> Result<bool, String>
    where
        F: FnOnce(&str) -> Result<(), String>,
    {
        let next = self.preview_theme_with_validator(theme, validate)?;
        let changed = next.combined != self.current.combined;
        self.current = next;
        Ok(changed)
    }
}

/// Returns `true` when `candidate` refers to the configuration, extension catalog, theme or stylesheet
/// directly inside `paths.dir`.
#[must_use]
pub fn is_watched_config_path(paths: &ConfigPaths, candidate: &Path) -> bool {
    let Some(file_name) = candidate.file_name() else {
        return false;
    };

    let watched_names = [
        paths.config_file.file_name(),
        paths.theme_file.file_name(),
        paths.style_file.file_name(),
        Some(std::ffi::OsStr::new("extensions.toml")),
    ];
    if !watched_names.contains(&Some(file_name)) {
        return false;
    }

    match candidate.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            if parent == paths.dir {
                return true;
            }
            match (fs::canonicalize(parent), fs::canonicalize(&paths.dir)) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            }
        }
        _ => true,
    }
}

/// Returns `true` when a `notify` event reflects a relevant mutation of one of
/// the watched config/style files (ignoring read-only access events to avoid
/// self-triggered reload loops).
#[must_use]
pub fn is_relevant_notify_event(paths: &ConfigPaths, event: &notify::Event) -> bool {
    let relevant_kind = matches!(
        event.kind,
        EventKind::Create(_)
            | EventKind::Modify(_)
            | EventKind::Remove(_)
            | EventKind::Access(AccessKind::Close(AccessMode::Write))
            | EventKind::Any
    );
    relevant_kind
        && event
            .paths
            .iter()
            .any(|path| is_watched_config_path(paths, path))
}

/// Coalesces bursts of incoming ticks using a trailing-edge debounce timer.
///
/// Every event received on `raw_rx` resets the `debounce` deadline so multi-step
/// editor saves (such as truncate-then-write) settle completely before a single
/// reload notification is emitted on `out_tx`.
pub async fn run_trailing_debounce(
    raw_rx: async_channel::Receiver<()>,
    out_tx: async_channel::Sender<()>,
    debounce: Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut pending = false;
    let timer = tokio::time::sleep(debounce);
    tokio::pin!(timer);

    loop {
        if *shutdown.borrow_and_update() || out_tx.is_closed() {
            break;
        }

        if pending {
            tokio::select! {
                biased;
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow_and_update() {
                        break;
                    }
                }
                tick = raw_rx.recv() => {
                    match tick {
                        Ok(()) => {
                            timer.as_mut().reset(tokio::time::Instant::now() + debounce);
                        }
                        Err(_) => {
                            if !*shutdown.borrow_and_update() {
                                let _ = out_tx.send(()).await;
                            }
                            break;
                        }
                    }
                }
                () = &mut timer => {
                    pending = false;
                    if out_tx.send(()).await.is_err() {
                        break;
                    }
                }
            }
        } else {
            tokio::select! {
                biased;
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow_and_update() {
                        break;
                    }
                }
                tick = raw_rx.recv() => {
                    match tick {
                        Ok(()) => {
                            pending = true;
                            timer.as_mut().reset(tokio::time::Instant::now() + debounce);
                        }
                        Err(_) => break,
                    }
                }
            }
        }
    }
}

/// Watches `paths.dir` non-recursively for changes to `config.toml`, `theme.toml`,
/// and `style.css`, emitting coalesced reload ticks on `reload_tx` after a
/// trailing-edge `debounce` quiet window.
pub async fn run_config_watcher(
    paths: ConfigPaths,
    reload_tx: async_channel::Sender<()>,
    debounce: Duration,
    shutdown: watch::Receiver<bool>,
) -> Result<(), notify::Error> {
    let (raw_tx, raw_rx) = async_channel::bounded::<()>(64);
    let watch_paths = paths.clone();

    let mut watcher =
        notify::recommended_watcher(move |res: notify::Result<notify::Event>| match res {
            Ok(event) => {
                if is_relevant_notify_event(&watch_paths, &event) {
                    let _ = raw_tx.try_send(());
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "config directory watcher error");
            }
        })?;

    watcher.watch(&paths.dir, RecursiveMode::NonRecursive)?;
    run_trailing_debounce(raw_rx, reload_tx, debounce, shutdown).await;
    drop(watcher);
    Ok(())
}
