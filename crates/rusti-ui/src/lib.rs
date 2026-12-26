//! GTK4 layer-shell UI and headless view-models for rusti.

mod access;
mod agents;
pub mod app;
pub mod bar;
mod battery;
mod capture;
mod connectivity;
pub mod css;
pub mod desktop;
mod displays;
pub mod dock;
mod extensions;
mod laptop;
pub mod launcher;
pub mod model;
mod monitor;
pub mod motion;
pub mod notifications;
pub mod osd;
mod overview;
pub mod popup;
mod profiles;
mod reminders;
mod settings;
pub mod wallpaper_accent;
mod widget;
pub mod widget_dashboard;

pub use app::run_daemon;
pub use bar::{
    BarWindow, DockIconCache, MAX_DOCK_ICON_SIZE, MIN_DOCK_ICON_SIZE, ResolvedIcon, SectionEntry,
    UiAction, clamp_dock_icon_size, load_dock_texture, resolve_section_entries,
    resolve_section_modules,
};
pub use css::{
    DEFAULT_BAR_CSS, NATIVE_BLUR_CSS, StyleBundle, StyleManager, WATCH_DEBOUNCE_DURATION,
    is_relevant_notify_event, is_watched_config_path, load_style_bundle,
    native_blur_css_for_gtk_minor, run_config_watcher, run_trailing_debounce,
};
pub use desktop::{DesktopEntry, DesktopIndex, FALLBACK_ICON_NAME, IconSpec};
pub use model::{
    ClockView, DockEntry, DockWindow, DockingProfile, LaptopControlsView,
    MINUTE_BOUNDARY_BUFFER_MS, StatusIconsView, SystemMetricsView, TrayItemView, WorkspaceView,
    any_metrics_visible, clock_view_from_config, format_clock_view, is_valid_tray_pixmap,
    next_minute_delay_secs, project_dock, project_docking_profile, project_laptop_controls,
    project_status_icons, project_system_metrics, project_tray_items, project_workspaces,
    sync_group_expanded_state,
};
pub use osd::{
    OsdDomain, OsdOverlay, OsdPayload, OsdSessionState, OsdVisibility, ProgressPlan, ShowPlan,
    TickStep, osd_action_domain, osd_action_matches_audio, osd_action_matches_backlight,
    osd_action_to_service_command, project_osd_payload,
};
pub use popup::{
    CalendarDateSync, CalendarPopup, ConfirmGuard, ConfirmOutcome, ControlCenterPopup,
    DEFAULT_CONFIRM_WINDOW, PopupBackdrop, SliderSyncGuard, TrayMenuHost, strip_dbusmenu_mnemonic,
};
pub use widget_dashboard::{
    DashboardMeterView, DashboardSectionView, WidgetClickOutcome, WidgetDashboardPopup,
    WidgetDashboardView, project_widget_dashboard, resolve_widget_click,
};
