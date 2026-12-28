//! `rustid` GTK4 application lifecycle, background Tokio runtime wiring,
//! `ServicesManager` integration, popups/OSD, monitor hotplug, minute-aligned
//! clock scheduling, and live reload.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use chrono::Local;
use gtk4::prelude::*;
use gtk4::{Application, CssProvider, gdk, gio, glib};
use rusti_core::ActiveThemeState;
use rusti_core::config::{ConfigPaths, ConfigStore, ThemeConfig};
use rusti_core::control::{
    ControlRequest, ControlResponse, StatusReport, bind_control_socket,
    default_control_socket_path, read_self_memory_kib, run_control_server,
};
use rusti_services::notifications::{NotificationClient, NotificationCommand};
use rusti_services::{
    ServiceCommand, ServiceEvent, ServicesHandle, ServicesManager, ServicesState, TrayMenuClient,
};
use rusti_umbriel::{
    CompositorState, UmbrielAction, UmbrielClient, UmbrielEvent, resolve_socket_path_from_env,
};
use tokio::sync::{Mutex as AsyncMutex, oneshot, watch};

use crate::bar::{BarWindow, DockPage, SystemLink, UiAction, ember::Kind};
use crate::css::{StyleManager, WATCH_DEBOUNCE_DURATION, run_config_watcher};
use crate::desktop::DesktopIndex;
use crate::dock::{
    DockAction, DockMenuHost, DockPinStore, build_dock_menu_model, build_dock_window_picker_model,
    default_state_path, resolve_live_window_focus,
};
use crate::model::{clock_view_from_config, next_minute_delay_secs, project_dock};
use crate::osd::{
    OsdOverlay, osd_action_matches_audio, osd_action_matches_backlight,
    osd_action_to_service_command, project_osd_payload,
};
use crate::popup::{CalendarPopup, ControlCenterPopup, PopupBackdrop, TrayMenuHost};
use crate::widget_dashboard::{WidgetClickOutcome, WidgetDashboardPopup, resolve_widget_click};

const APP_ID: &str = "dev.rusti.daemon";
const SUBSCRIBED_EVENTS: &[&str] = &["workspaces", "windows", "outputs", "overview"];
const CONTROL_SERVER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
const SERVICES_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

type ControlMessage = (ControlRequest, oneshot::Sender<ControlResponse>);

struct StartupContext {
    launcher_client: Option<UmbrielClient>,
    config_store: ConfigStore,
    action_tx: async_channel::Sender<UmbrielAction>,
    event_rx: async_channel::Receiver<UmbrielEvent>,
    service_event_rx: async_channel::Receiver<ServiceEvent>,
    service_cmd_tx: async_channel::Sender<ServiceCommand>,
    notification_client: NotificationClient,
    runtime: tokio::runtime::Handle,
    tray_menu_client: TrayMenuClient,
    services_handle: Rc<RefCell<Option<ServicesHandle>>>,
    control_rx: async_channel::Receiver<ControlMessage>,
    reload_rx: async_channel::Receiver<()>,
    signal_rx: async_channel::Receiver<()>,
    shutdown_tx: watch::Sender<bool>,
}

struct DaemonState {
    launcher: crate::launcher::Launcher,
    started_at: Instant,
    config_store: ConfigStore,
    active_theme: ActiveThemeState,
    active_theme_explicit: bool,
    config_transition: Rc<AsyncMutex<()>>,
    style_manager: StyleManager,
    css_provider: CssProvider,
    desktop_index: std::sync::Arc<DesktopIndex>,
    project_colors: crate::launcher::colors::Colors,
    project_monitor: Option<gio::FileMonitor>,
    dock_pins: DockPinStore,
    compositor: CompositorState,
    overview: crate::overview::Controller,
    services: ServicesState,
    laptop: crate::laptop::Controller,
    battery: crate::battery::Controller,
    laptop_mode: &'static str,
    service_cmd_tx: async_channel::Sender<ServiceCommand>,
    services_handle: Rc<RefCell<Option<ServicesHandle>>>,
    notification_client: NotificationClient,
    runtime: tokio::runtime::Handle,
    tray_menu_client: TrayMenuClient,
    widgets: crate::widget::Hub,
    extensions: crate::extensions::Extensions,
    agents: crate::agents::Hub,
    bars: Vec<(gdk::Monitor, BarWindow)>,
    sharing: bool,
    profiles: crate::profiles::Profiles,
    focus_timer: Option<glib::SourceId>,
    config_reloads: u64,
    export_error: Option<String>,
    ui_action_tx: async_channel::Sender<UiAction>,
    backdrop: PopupBackdrop,
    control_center: ControlCenterPopup,
    calendar: CalendarPopup,
    widget_dashboard: WidgetDashboardPopup,
    toasts: crate::notifications::Toasts,
    osd: OsdOverlay,
    tray_menu: TrayMenuHost,
    dock_menu: DockMenuHost,
    capture: crate::capture::Capture,
    clock_timer: Option<glib::SourceId>,
    wallpaper_rotation: crate::launcher::rotation::RotationSchedule,
    wallpaper_rotation_timer: Option<glib::SourceId>,
    wallpaper_rotation_task: Option<tokio::task::AbortHandle>,
    _hold_guard: gio::ApplicationHoldGuard,
}

impl DaemonState {
    // Transient wallpaper accent extraction/export errors are intentionally kept out of
    // `combined_last_error` so retaining the last valid theme does not fail `rustictl doctor`
    // or block exporting the active valid colors.
    fn combined_last_error(&self) -> Option<String> {
        match (
            self.config_store.last_error(),
            self.style_manager.last_error(),
        ) {
            (Some(cfg_err), Some(css_err)) => Some(format!("config: {cfg_err}; css: {css_err}")),
            (Some(cfg_err), None) => Some(cfg_err.to_owned()),
            (None, Some(css_err)) => Some(css_err.to_owned()),
            (None, None) => None,
        }
    }

    fn build_status_report(&self) -> StatusReport {
        let (rss_kib, pss_kib) = read_self_memory_kib();
        let outputs = self
            .bars
            .iter()
            .map(|(_, bar)| bar.output_name().to_owned())
            .collect();

        let notifications = &self.services.notifications;
        StatusReport {
            rss_kib,
            pss_kib,
            uptime_secs: self.started_at.elapsed().as_secs(),
            outputs,
            config_reloads: self.config_reloads,
            last_error: self
                .combined_last_error()
                .or_else(|| self.export_error.clone()),
            caffeine_active: self.services.inhibitors.caffeine,
            lid_awake_active: self.services.inhibitors.lid_awake,
            control_center_open: self.control_center.is_open(),
            overview_open: self.compositor.overview().open,
            launcher_mode: self.launcher.mode(),
            notifications_available: notifications.available,
            dnd_active: notifications.dnd,
            notification_count: notifications
                .entries
                .iter()
                .filter(|e| !e.transient)
                .count(),
            notification_unread: notifications.unread,
            notification_toasts: notifications.toasts.len(),
            wallpaper_accent_active: self.active_theme.is_derived(),
            wallpaper_rotation_active: self.wallpaper_rotation.is_active(),
            agents: self.agents.counts(),
            desktop: Some(
                self.profiles
                    .status(self.suppress_banners(), self.dock_menu.previews.allowed()),
            ),
        }
    }

    fn notification_request(
        &self,
        command: NotificationCommand,
        mut reply: oneshot::Sender<ControlResponse>,
    ) {
        if reply.is_closed() {
            return;
        }
        let pending = self.notification_client.command(command);
        self.runtime.spawn(async move {
            let response = tokio::select! {
                biased;
                _ = reply.closed() => return,
                result = tokio::time::timeout(Duration::from_secs(4),pending) => match result {
                    Ok(Ok(())) => ControlResponse::Ok,
                    Ok(Err(message)) => ControlResponse::Err(message),
                    Err(_) => ControlResponse::Err("notification command timed out".into()),
                }
            };
            let _ = reply.send(response);
        });
    }

    fn sync_metrics_active(&self) {
        let any_visible = self.bars.iter().any(|(_, bar)| bar.has_expanded_metrics());
        if !any_visible {
            self.control_center.set_cpu(None);
        }
        if let Some(handle) = self.services_handle.borrow().as_ref() {
            let changed = handle.metrics_active_tx.send_if_modified(|current| {
                if *current == any_visible {
                    false
                } else {
                    *current = any_visible;
                    true
                }
            });
            if changed {
                tracing::debug!(
                    any_visible,
                    "updated metrics_active_tx from bar visibility across monitors"
                );
            }
        }
    }

    fn show_widget_status(state: &Rc<RefCell<Self>>, id: &str) {
        let (dashboard, data) = {
            let mut st = state.borrow_mut();
            st.sync_extensions();
            for (_, bar) in &st.bars {
                bar.update_widgets(&st.widgets, Some(id));
            }
            (st.widget_dashboard.clone(), st.widgets.get(id).cloned())
        };
        dashboard.sync_widget(id, data.as_ref());
    }

    fn sync_battery(&mut self) {
        self.battery.sync(
            self.config_store.config().battery,
            &self.services,
            &self.notification_client,
            &self.service_cmd_tx,
        );
    }

    fn sync_laptop(&mut self) {
        self.laptop_mode = self.laptop.update(
            self.config_store.config().laptop,
            self.services.laptop_power,
            self.compositor.outputs(),
            &self.ui_action_tx,
        );
        self.control_center.set_laptop_mode(self.laptop_mode);
    }

    fn sync_agents(&self) {
        for (_, bar) in &self.bars {
            bar.update_agents(self.agents.list());
        }
        self.launcher
            .set_agents(self.agents.config(), self.agents.list());
    }

    /// Umbriel window configured as `agents.window`, preferring one that has focus.
    fn agent_window(&self) -> Option<UmbrielAction> {
        let app_id = &self.agents.config().window;
        let window = self
            .compositor
            .windows()
            .iter()
            .filter(|w| !app_id.is_empty() && w.app_id == *app_id)
            .max_by_key(|w| w.focused)?;
        Some(UmbrielAction::WindowFocus {
            window: window.id.clone(),
        })
    }

    fn send_service_command(&self, cmd: ServiceCommand) -> Result<(), String> {
        self.service_cmd_tx
            .try_send(cmd.clone())
            .map_err(|err| format!("failed to queue service command: {err}"))?;
        self.laptop.record(&cmd);
        self.battery.record(&cmd);
        Ok(())
    }

    fn focused_output(&self) -> Option<&str> {
        self.compositor
            .workspaces()
            .iter()
            .find(|ws| ws.focused)
            .map(|ws| ws.output.as_str())
            .or_else(|| {
                self.compositor
                    .outputs()
                    .iter()
                    .find(|output| output.focused)
                    .map(|output| output.name.as_str())
            })
    }

    fn active_monitor(&self) -> Option<gdk::Monitor> {
        if let Some(output_name) = self.focused_output()
            && let Some((monitor, _)) = self
                .bars
                .iter()
                .find(|(_, bar)| bar.output_name() == output_name)
        {
            return Some(monitor.clone());
        }

        self.bars.first().map(|(monitor, _)| monitor.clone())
    }

    fn checkpoint_settings(&self) {
        if self.config_store.using_fallback()
            || self.combined_last_error().is_some()
            || !self.config_store.config().recovery.automatic
        {
            return;
        }
        let config = self.config_store.config().clone();
        self.runtime.spawn_blocking(move || {
            use rusti_core::recovery::{Action, run};
            if let Err(reason) = run(Action::Automatic(&config)) {
                tracing::warn!(reason, "Could not save settings history");
            }
        });
    }

    fn refresh_projects(&mut self) {
        self.project_colors = self
            .launcher
            .refresh_projects(&self.config_store.config().launcher);
        for (_, bar) in &mut self.bars {
            bar.set_project_colors(&self.project_colors);
            bar.update_compositor(&self.compositor, &self.desktop_index);
        }
    }

    fn effective_config(&self) -> rusti_core::config::Config {
        let mut config = self.config_store.config().clone();
        config.dock.pinned = self.dock_pins.pinned().to_vec();
        config
    }

    fn close_backdrop_popups(&self) {
        self.control_center.hide();
        self.calendar.hide();
        self.widget_dashboard.hide();
        self.backdrop.hide();
        self.launcher.hide();
        self.backdrop.finish_exit();
    }

    fn release_bars(&self) {
        for (_, bar) in &self.bars {
            bar.release_bar();
        }
    }

    fn close_all_popups(&self) {
        self.release_bars();
        self.close_backdrop_popups();
        self.tray_menu.close();
        self.dock_menu.close();
    }

    // The compositor may stop the frame clock as soon as the session
    // locks. Finish the exit synchronously, including any interrupted exit.
    fn dismiss_private_views(&self) {
        self.close_all_popups();
        for (_, bar) in &self.bars {
            bar.settle_ember();
        }
    }

    fn update_bar_visibility(&self) {
        let visible = self.profiles.bar_visible();
        for (_, bar) in &self.bars {
            bar.set_visible_bar(visible);
        }
        if !visible {
            self.close_all_popups();
        }
    }

    fn reload_profiles(&mut self) -> Result<(), &'static str> {
        let result = self.profiles.reload();
        // A failed load changes the policy too. Revoke existing previews now,
        // even if a subsequent config or CSS reload fails.
        self.sync_profiles();
        self.sync_toasts();
        result
    }

    fn sync_profiles(&mut self) {
        let before = self.profiles.bar_visible();
        self.profiles.update(&self.compositor);
        if before != self.profiles.bar_visible() {
            self.update_bar_visibility();
        }
        self.notification_client.set_fullscreen(
            self.profiles.effects.quiet
                || (self.config_store.config().notifications.fullscreen_dnd
                    && crate::notifications::focused_fullscreen(&self.compositor)),
        );
        if let Some(handle) = self.services_handle.borrow().as_ref() {
            let awake = self.profiles.effects.awake;
            handle
                .profile_awake
                .send_if_modified(|old| std::mem::replace(old, awake) != awake);
        }
        self.sync_focus_display();
    }

    fn sync_focus_display(&self) {
        for (_, bar) in &self.bars {
            bar.sync_ember_focus(&self.profiles);
        }
        self.control_center.sync_focus(
            self.profiles.focus,
            self.profiles.deadline,
            self.profiles.effects.count,
            self.config_store.using_fallback(),
            self.profiles.invalid(),
        );
    }

    fn focus(
        state: &Rc<RefCell<Self>>,
        enabled: Option<bool>,
        minutes: Option<u16>,
    ) -> Result<(), &'static str> {
        let mut st = state.borrow_mut();
        let duration = st.profiles.set_focus(enabled, minutes)?;
        if let Some(source) = st.focus_timer.take() {
            source.remove();
        }
        if let Some(delay) = duration {
            let weak = Rc::downgrade(state);
            st.focus_timer = Some(glib::timeout_add_local_once(delay, move || {
                if let Some(state) = weak.upgrade() {
                    state.borrow_mut().focus_timer.take();
                    let _ = Self::focus(&state, Some(false), None);
                }
            }));
        }
        st.notification_client.set_focus(st.profiles.focus);
        st.sync_profiles();
        st.sync_toasts();
        Ok(())
    }

    fn suppress_banners(&self) -> bool {
        // A locked compositor can hide pixels without removing the content
        // from the accessibility tree. Drop the surface and discard its toast.
        !self.services.session_unlocked
            || self.services.privacy.screen
            || self.capture.recording().is_some()
            || self.config_store.using_fallback()
            || self.profiles.invalid()
    }

    fn private_content_allowed(&self) -> bool {
        self.services.privacy.known && !self.suppress_banners() && !self.profiles.private()
    }

    fn sync_extensions(&mut self) {
        let allowed = self.private_content_allowed() && !self.capture.in_progress();
        self.calendar.reminders.allow_countdown(allowed);
        self.extensions.sync(
            allowed,
            &mut self.bars,
            &self.widgets,
            &self.runtime,
            &self.ui_action_tx,
        );
    }

    fn sync_toasts(&mut self) {
        // Only on entry. An explicit visit while already presenting is
        // intentional. A recording timer tick must not close it again.
        let sharing = self.services.privacy.screen || self.capture.recording().is_some();
        if sharing && !self.sharing {
            self.dismiss_private_views();
        }
        self.sharing = sharing;
        self.sync_extensions();
        let presenting = self.suppress_banners();
        for (_, bar) in &self.bars {
            bar.set_presenting(presenting || self.profiles.private());
        }
        self.dock_menu.previews.set_allowed(
            self.config_store.config().dock.live_previews && self.private_content_allowed(),
        );
        let allowed = self.dock_menu.previews.allowed();
        let overview = self.compositor.overview();
        self.overview.sync(overview, allowed);
        self.control_center.sync_overview(overview.open, allowed);
        for (_, bar) in &self.bars {
            bar.sync_overview(overview.open, allowed);
        }
        self.notification_client.set_presenting(presenting);
        // An unresolved connector is not permission to show a private title
        // on the first display. Reconcile again when GDK supplies its name.
        let monitor = self
            .focused_output()
            .filter(|_| !presenting)
            .and_then(|output| {
                let mut matches = self
                    .bars
                    .iter()
                    .filter(|(_, bar)| bar.output_name() == output);
                let (monitor, _) = matches.next()?;
                matches.next().is_none().then(|| monitor.clone())
            });
        self.toasts.sync(
            monitor,
            crate::bar::sidebar_width(self.config_store.config()) as i32,
            &self.services.notifications,
            &self.ui_action_tx,
        );
    }

    fn send_notification(&self, command: NotificationCommand) {
        let pending = self.notification_client.command(command);
        self.runtime.spawn(async move {
            if !matches!(
                tokio::time::timeout(Duration::from_secs(4), pending).await,
                Ok(Ok(()))
            ) {
                tracing::debug!("notification action unavailable");
            }
        });
    }

    fn toggle_overview(&self, reply: Option<oneshot::Sender<ControlResponse>>) {
        let open = self.compositor.overview().open;
        let allowed = self.dock_menu.previews.allowed();
        if !open && allowed {
            self.close_all_popups();
        }
        self.overview.toggle(open, allowed, reply);
    }

    // Resolve the source before releasing the keyboard or collapsing a card.
    // The focused application may still be on a different monitor.
    fn menu_source(&self) -> Option<(gdk::Monitor, Kind)> {
        self.bars
            .iter()
            .find_map(|(mon, bar)| Some((mon.clone(), bar.selected_card()?)))
    }

    fn toggle_launcher(
        &self,
        mode: rusti_core::control::LauncherMode,
        source: Option<(gdk::Monitor, Kind)>,
    ) -> ControlResponse {
        if self.launcher.mode() == Some(mode) {
            self.launcher.hide();
            return ControlResponse::Ok;
        }
        if self.launcher.busy() {
            return ControlResponse::Err("Launcher action in progress".into());
        }
        let Some(mon) = source
            .as_ref()
            .map(|(m, _)| m.clone())
            .or_else(|| self.active_monitor())
            .filter(|_| gtk4_layer_shell::is_supported())
        else {
            return ControlResponse::Err("No active monitor".into());
        };
        // The global app shortcut and the dock both enter the same page.
        // Preserve the centered launcher for a hidden or non-Ember bar.
        let origin = source
            .map(|(_, kind)| kind)
            .or_else(|| (mode == rusti_core::control::LauncherMode::Apps).then_some(Kind::Apps));
        let dock = origin.and_then(|kind| {
            self.bars
                .iter()
                .find(|(m, bar)| *m == mon && bar.can_anchor_menu())
                .map(|(_, b)| (b, kind))
        });
        if dock.is_some() && self.launcher.mode().is_some() {
            // A standalone palette cannot switch its anchor after mapping.
            self.launcher.hide();
        }
        if self.launcher.mode().is_none() {
            self.close_all_popups();
        }
        self.launcher.toggle(
            mode,
            &mon,
            &self.desktop_index,
            self.compositor.windows(),
            self.config_store.config().launcher.clone(),
            dock,
        );
        ControlResponse::Ok
    }

    fn toggle_control_center(&self, origin: Kind) {
        let monitor = self
            .menu_source()
            .map(|(m, _)| m)
            .or_else(|| self.active_monitor());
        self.control_center_on(origin, monitor);
    }

    fn control_center_on(&self, origin: Kind, monitor: Option<gdk::Monitor>) {
        self.release_bars();
        self.control_center
            .set_panel(&self.config_store.config().control_center);
        let opening = !self.control_center.is_open();
        self.launcher.hide();
        self.tray_menu.close();
        self.dock_menu.close();
        if self.calendar.is_open() {
            self.calendar.hide();
        }
        if self.widget_dashboard.is_open() {
            self.widget_dashboard.hide();
        }
        let max_vol = self.config_store.config().services.max_volume_percent;
        self.control_center
            .update_outputs(self.compositor.outputs(), &self.services);
        self.control_center
            .toggle(monitor.as_ref(), &self.services, max_vol);
        if let Some((_, bar)) = self.bars.iter().find(|(m, _)| Some(m) == monitor.as_ref()) {
            self.control_center.follow_dock(bar, origin);
        }
        if opening {
            self.sync_focus_display();
            self.control_center.set_laptop_mode(self.laptop_mode);
            let _ = self.send_service_command(ServiceCommand::RefreshChargeLimit);
        }
    }

    fn toggle_calendar(&self, instance: u64) {
        let Some((monitor, _)) = self.bars.iter().find(|(_, bar)| bar.instance == instance) else {
            // Discard clicks queued by a disconnected output.
            return;
        };
        if self.calendar.is_open() && self.calendar.open_monitor().as_ref() != Some(monitor) {
            self.calendar.hide();
        }
        self.launcher.hide();
        self.tray_menu.close();
        self.dock_menu.close();
        if self.control_center.is_open() {
            self.control_center.hide();
        }
        if self.widget_dashboard.is_open() {
            self.widget_dashboard.hide();
        }
        self.release_bars();
        self.calendar.toggle(Some(monitor));
        if let Some((_, bar)) = self.bars.iter().find(|(m, _)| m == monitor) {
            self.calendar.follow_dock(bar);
        }
    }

    fn reload_all(
        &mut self,
        index: Option<DesktopIndex>,
        catalog: crate::extensions::Catalog,
    ) -> Result<Option<(PathBuf, ThemeConfig)>, String> {
        let explicit = index.is_some();
        if explicit {
            if let Err(error) = self.reload_profiles() {
                tracing::warn!(
                    error,
                    "Keeping previous desktop profiles with privacy protection"
                );
            }
            self.calendar.reminders.refresh_schedule();
        }
        let was_exporting = self.config_store.config().launcher.export_umbriel_colors;
        let prev_profile = self.config_store.config().appearance.profile;
        let prev_wallpaper_accents = self.config_store.config().launcher.wallpaper_accents;
        let prev_effective = self.active_theme.effective().clone();
        // Keep the entire previously active pair until GTK accepts the new CSS.
        let previous = self.config_store.clone();
        let config_changed = self.config_store.reload().map_err(|err| err.to_string())?;
        let next_wallpaper_accents = self.config_store.config().launcher.wallpaper_accents;
        let turned_off = prev_wallpaper_accents && !next_wallpaper_accents;
        let profile_changed = prev_profile != self.config_store.config().appearance.profile;
        let keep_derived = next_wallpaper_accents
            || (self.active_theme_explicit && !turned_off && !profile_changed);

        let mut candidate_theme = self.active_theme.clone();
        candidate_theme.update_fixed(self.config_store.theme().clone(), keep_derived);

        let paths = self.config_store.paths().clone();
        let style_result = self.style_manager.reload_with_validator(
            &paths,
            candidate_theme.effective(),
            validate_gtk_css,
        );

        let style_changed = match style_result {
            Ok(changed) => changed,
            Err(err) => {
                self.config_store = previous;
                return Err(err);
            }
        };

        let theme_changed = candidate_theme.effective() != &prev_effective;
        self.active_theme = candidate_theme;
        if !self.active_theme.is_derived() {
            self.active_theme_explicit = false;
        }

        let exporting = self.config_store.config().launcher.export_umbriel_colors;
        if !exporting {
            self.export_error = None;
        }
        let pending_export = (exporting
            && (!was_exporting || theme_changed || self.export_error.is_some()))
        .then(|| (paths.dir, self.active_theme.effective().clone()));
        let extensions_changed = self.extensions.catalog != catalog;
        self.extensions.catalog = catalog;
        if config_changed || style_changed || explicit || theme_changed || extensions_changed {
            if let Some(index) = index {
                self.desktop_index = index.into();
            }
            self.apply_updated_config_and_css();
            self.config_reloads = self.config_reloads.saturating_add(1);
            tracing::info!(
                config_changed,
                style_changed,
                reloads = self.config_reloads,
                "reloaded rusti configuration and stylesheet"
            );
        }

        Ok(pending_export)
    }

    fn apply_live_theme_css(&mut self) {
        let css = self
            .style_manager
            .css_for_bar(&self.config_store.config().bar);
        self.css_provider.load_from_string(&crate::motion::apply(
            self.config_store.config().animations,
            css,
        ));
    }

    fn apply_updated_config_and_css(&mut self) {
        self.apply_live_theme_css();
        self.control_center.sync_motion();
        self.osd.sync_motion();

        self.launcher.hide();
        self.backdrop.finish_exit();
        self.tray_menu.close();
        self.dock_menu.close();

        self.dock_pins
            .sync_config(&self.config_store.config().dock.pinned, &self.desktop_index);
        let clock_view = clock_view_from_config(&self.config_store.config().clock, Local::now());
        let config = self.effective_config();
        let bar_width = crate::bar::sidebar_width(&config);
        let max_vol = config.services.max_volume_percent;
        self.calendar.reminders.configure_calendar(&config.calendar);
        self.project_colors = self.launcher.refresh_projects(&config.launcher);
        self.widgets.sync(&config);
        self.extensions.configure(&config);
        self.agents.sync(&config.agents);
        self.notification_client
            .set_muted_apps(config.muted_app_names());
        self.sync_profiles();
        self.sync_laptop();
        self.sync_battery();
        let source = self.menu_source();

        {
            let DaemonState {
                bars,
                compositor,
                desktop_index,
                services,
                ..
            } = self;

            for (_, bar) in bars.iter_mut() {
                bar.set_project_colors(&self.project_colors);
                bar.rebuild(&config, compositor, desktop_index);
                bar.bind_calendar(&self.calendar.reminders);
                bar.update_widgets(&self.widgets, None);
                bar.update_services(services);
                bar.update_clock(&clock_view);
            }
        }
        self.sync_agents();

        self.sync_focus_display();
        self.control_center.set_bar_width(bar_width);
        self.control_center.set_panel(&config.control_center);
        self.calendar.set_bar_width(bar_width);
        self.widget_dashboard.set_bar_width(bar_width);
        self.widget_dashboard.set_update_command(&config);
        if let Some(open_id) = self.widget_dashboard.open_widget_id() {
            self.widget_dashboard
                .sync_widget(&open_id, self.widgets.get(&open_id));
        }
        self.control_center.update_services(&self.services, max_vol);
        if bar_width == 0
            && let Some((monitor, origin)) = source
            && let Some((_, bar)) = self.bars.iter().find(|(m, _)| *m == monitor)
        {
            self.control_center.follow_dock(bar, origin);
            self.calendar.follow_dock(bar);
            self.widget_dashboard.follow_dock(bar);
        }
        self.sync_toasts();
        self.sync_metrics_active();

        if let Err(err) = self.send_service_command(ServiceCommand::UpdateConfig(config.services)) {
            tracing::warn!(
                error = %err,
                "failed to push reloaded ServicesConfig to ServicesManager"
            );
        }
    }

    fn take_shutdown_resources(
        &mut self,
    ) -> (
        Option<glib::SourceId>,
        Option<glib::SourceId>,
        Vec<BarWindow>,
    ) {
        self.widgets.clear();
        self.extensions = Default::default();
        self.agents.stop();
        if let Some(timer) = self.focus_timer.take() {
            timer.remove();
        }
        let clock_timer = self.clock_timer.take();
        self.wallpaper_rotation.stop();
        if let Some(task) = self.wallpaper_rotation_task.take() {
            task.abort();
        }
        let rotation_timer = self.wallpaper_rotation_timer.take();
        self.launcher.hide();
        self.tray_menu.close();
        self.dock_menu.close();
        self.control_center.shutdown();
        self.calendar.shutdown();
        self.widget_dashboard.shutdown();
        self.backdrop.shutdown();
        self.toasts.clear();
        self.osd.shutdown();
        self.capture.shutdown();
        let bars = self.bars.drain(..).map(|(_, bar)| bar).collect();
        (clock_timer, rotation_timer, bars)
    }
}

/// Runs the `rustid` GTK4 layer-shell daemon until `ControlRequest::Quit`, `SIGTERM`,
/// or `SIGINT` requests shutdown.
pub fn run_daemon() -> Result<(), String> {
    // Initialize GTK4 before binding the control socket or spawning worker threads so a
    // missing Wayland/X11 display fails cleanly without leaking a bound socket.
    gtk4::init().map_err(|err| format!("failed to initialize GTK4 display: {err}"))?;

    let config_paths = ConfigPaths::resolve();
    let config_store = ConfigStore::load_or_default(&config_paths);
    if let Some(err) = config_store.last_error() {
        tracing::warn!(error = %err, "initial load failed, using defaults with privacy protection");
    }

    let control_socket_path = default_control_socket_path().map_err(|err| err.to_string())?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("rustid-tokio")
        .enable_all()
        .build()
        .map_err(|err| format!("failed to create Tokio runtime: {err}"))?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (event_tx, event_rx) = async_channel::bounded::<UmbrielEvent>(256);
    let (action_tx, action_rx) = async_channel::bounded::<UmbrielAction>(64);
    let (control_tx, control_rx) = async_channel::bounded::<ControlMessage>(32);
    let (reload_tx, reload_rx) = async_channel::bounded::<()>(8);
    let (signal_tx, signal_rx) = async_channel::bounded::<()>(2);

    // bind_control_socket and ServicesManager::spawn both require an active Tokio runtime context.
    let (control_listener, services_handle) = {
        let _enter = runtime.enter();
        let listener = bind_control_socket(&control_socket_path).map_err(|err| err.to_string())?;
        let services = ServicesManager::spawn_with_muted_apps(
            config_store.config().services.clone(),
            action_tx.clone(),
            shutdown_rx.clone(),
            config_store.config().muted_app_names(),
        );
        (listener, services)
    };
    tracing::info!(
        socket = %control_socket_path.display(),
        config_dir = %config_paths.dir.display(),
        "bound rustid control socket"
    );

    let service_event_rx = services_handle.event_rx.clone();
    let service_cmd_tx = services_handle.cmd_tx.clone();
    let notification_client = services_handle.notification_client();
    let tray_menu_client = services_handle.tray_menu_client();
    let services_handle_slot = Rc::new(RefCell::new(Some(services_handle)));

    let umbriel_client = match resolve_socket_path_from_env() {
        Ok(path) => {
            tracing::info!(socket = %path.display(), "resolved Umbriel IPC socket");
            Some(UmbrielClient::new(path))
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "Umbriel IPC socket environment not set; running without compositor stream"
            );
            None
        }
    };

    let control_server_handle = runtime.spawn(run_control_server(
        control_listener,
        control_tx,
        shutdown_rx.clone(),
    ));

    if let Some(client) = umbriel_client.clone() {
        let sub_client = client.clone();
        let sub_shutdown = shutdown_rx.clone();
        runtime.spawn(async move {
            sub_client
                .subscribe_loop(SUBSCRIBED_EVENTS, event_tx, sub_shutdown)
                .await;
        });

        let mut act_shutdown = shutdown_rx.clone();
        runtime.spawn(async move {
            run_action_forwarder(client, action_rx, &mut act_shutdown).await;
        });
    }

    let watch_paths = config_paths;
    let watch_shutdown = shutdown_rx.clone();
    runtime.spawn(async move {
        if !watch_paths.dir.is_dir() {
            tracing::info!(
                dir = %watch_paths.dir.display(),
                "config directory does not exist; file watcher inactive"
            );
            return;
        }
        if let Err(err) = run_config_watcher(
            watch_paths,
            reload_tx,
            WATCH_DEBOUNCE_DURATION,
            watch_shutdown,
        )
        .await
        {
            tracing::warn!(error = %err, "config directory watcher exited with error");
        }
    });

    let sig_shutdown_tx = shutdown_tx.clone();
    let mut sig_shutdown_rx = shutdown_rx.clone();
    runtime.spawn(async move {
        run_signal_listener(sig_shutdown_tx, &mut sig_shutdown_rx, signal_tx).await;
    });

    let app = Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();

    let startup = Rc::new(RefCell::new(Some(StartupContext {
        launcher_client: umbriel_client,
        config_store,
        action_tx,
        event_rx,
        service_event_rx,
        service_cmd_tx,
        notification_client,
        runtime: runtime.handle().clone(),
        tray_menu_client,
        services_handle: Rc::clone(&services_handle_slot),
        control_rx,
        reload_rx,
        signal_rx,
        shutdown_tx: shutdown_tx.clone(),
    })));

    app.connect_activate(move |app| {
        let Some(ctx) = startup.borrow_mut().take() else {
            return;
        };
        activate_daemon(app, ctx);
    });

    let exit_code = app.run_with_args::<&str>(&[]);

    let _ = shutdown_tx.send(true);
    let services_to_join = services_handle_slot.borrow_mut().take();
    runtime.block_on(async {
        if tokio::time::timeout(CONTROL_SERVER_SHUTDOWN_TIMEOUT, control_server_handle)
            .await
            .is_err()
        {
            tracing::warn!("timed out waiting for control server to finish shutting down");
        }
        if let Some(handle) = services_to_join
            && tokio::time::timeout(SERVICES_SHUTDOWN_TIMEOUT, handle.join())
                .await
                .is_err()
        {
            tracing::warn!("timed out waiting for services manager to finish shutting down");
        }
        crate::displays::finish_pending().await;
        crate::capture::finish_pending().await;
    });
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);

    if exit_code == glib::ExitCode::SUCCESS {
        Ok(())
    } else {
        Err(format!(
            "GTK application exited with code {}",
            exit_code.get()
        ))
    }
}

fn activate_daemon(app: &Application, ctx: StartupContext) {
    let Some(display) = gdk::Display::default() else {
        tracing::error!("no default GDK display available; exiting rustid");
        let _ = ctx.shutdown_tx.send(true);
        app.quit();
        return;
    };

    let hold_guard = app.hold();
    let config_store = ctx.config_store;

    let active_theme = ActiveThemeState::new(config_store.theme().clone());
    let style_manager = StyleManager::load_or_default_with_validator(
        config_store.paths(),
        active_theme.effective(),
        validate_gtk_css,
    );
    if let Some(err) = style_manager.last_error() {
        tracing::warn!(error = %err, "initial stylesheet load reported error; using defaults");
    }

    let css_provider = CssProvider::new();
    css_provider.connect_parsing_error(|_provider, section, err| {
        tracing::warn!(
            section = %section.to_str(),
            error = %err,
            "GTK CSS parsing warning"
        );
    });
    css_provider.load_from_string(&crate::motion::apply(
        config_store.config().animations,
        style_manager.css_for_bar(&config_store.config().bar),
    ));
    gtk4::style_context_add_provider_for_display(
        &display,
        &css_provider,
        gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );

    let desktop_index = DesktopIndex::scan_dirs(&DesktopIndex::default_xdg_dirs());
    let dock_pins = DockPinStore::load(
        default_state_path(),
        &config_store.config().dock.pinned,
        &desktop_index,
    );
    let (ui_action_tx, ui_action_rx) = async_channel::bounded::<UiAction>(64);
    let initial_bar_width = crate::bar::sidebar_width(config_store.config());

    let backdrop = PopupBackdrop::new(app);
    let dock_menu = DockMenuHost::new();
    let overview =
        crate::overview::Controller::new(ctx.launcher_client.clone(), ctx.runtime.clone());
    let launcher = crate::launcher::Launcher::new(
        app,
        backdrop.clone(),
        ctx.runtime.clone(),
        ctx.launcher_client,
        Rc::clone(&dock_menu.previews),
        config_store.paths().config_file.clone(),
        ui_action_tx.clone(),
    );
    let control_center = ControlCenterPopup::new(
        app,
        backdrop.clone(),
        initial_bar_width,
        ui_action_tx.clone(),
        ctx.runtime.clone(),
    );
    let calendar = CalendarPopup::new(
        app,
        backdrop.clone(),
        initial_bar_width,
        ctx.runtime.clone(),
        ctx.notification_client.clone(),
    );
    calendar
        .reminders
        .configure_calendar(&config_store.config().calendar);
    let widget_dashboard = WidgetDashboardPopup::new(app, backdrop.clone(), initial_bar_width);
    widget_dashboard.set_update_command(config_store.config());
    let osd = OsdOverlay::new(app);
    let tray_menu = TrayMenuHost::new();
    let capture = crate::capture::Capture::new(
        app,
        ctx.runtime.clone(),
        ui_action_tx.clone(),
        Rc::clone(&dock_menu.previews),
    );

    let catalog = crate::extensions::Catalog::load(&config_store.paths().dir);
    let mut extensions = crate::extensions::Extensions::new(catalog);
    extensions.configure(config_store.config());
    let (widgets, widget_rx) = crate::widget::Hub::new(ctx.runtime.clone(), config_store.config());
    let (agents, agents_rx) = crate::agents::Hub::new(
        ctx.runtime.clone(),
        ctx.notification_client.clone(),
        &config_store.config().agents,
    );
    let last_wallpaper = crate::launcher::load_last_wallpaper();
    let wallpaper_rotation =
        crate::launcher::rotation::RotationSchedule::with_last_applied(last_wallpaper.clone());
    let state = Rc::new(RefCell::new(DaemonState {
        widgets,
        extensions,
        agents,
        project_monitor: crate::launcher::colors::monitor(),
        project_colors: launcher.refresh_projects(&config_store.config().launcher),
        launcher,
        started_at: Instant::now(),
        config_store,
        active_theme,
        active_theme_explicit: false,
        config_transition: Rc::new(AsyncMutex::new(())),
        style_manager,
        css_provider,
        desktop_index: desktop_index.into(),
        dock_pins,
        compositor: CompositorState::new(),
        overview,
        services: ServicesState::default(),
        laptop: Default::default(),
        battery: Default::default(),
        laptop_mode: "",
        service_cmd_tx: ctx.service_cmd_tx,
        services_handle: ctx.services_handle,
        notification_client: ctx.notification_client,
        runtime: ctx.runtime,
        tray_menu_client: ctx.tray_menu_client,
        bars: Vec::new(),
        sharing: false,
        profiles: crate::profiles::Profiles::new(),
        focus_timer: None,
        config_reloads: 0,
        export_error: None,
        ui_action_tx,
        backdrop,
        control_center,
        calendar,
        widget_dashboard,
        toasts: crate::notifications::Toasts::new(app),
        osd,
        tray_menu,
        dock_menu,
        capture,
        clock_timer: None,
        wallpaper_rotation,
        wallpaper_rotation_timer: None,
        wallpaper_rotation_task: None,
        _hold_guard: hold_guard,
    }));

    state.borrow().checkpoint_settings();
    if let Some(monitor) = &state.borrow().project_monitor {
        let weak = Rc::downgrade(&state);
        let pending = Rc::new(std::cell::Cell::new(false));
        monitor.connect_changed(move |_, _, _, _| {
            if pending.replace(true) {
                return;
            }
            let weak = weak.clone();
            let pending = pending.clone();
            glib::timeout_add_local_once(Duration::from_millis(80), move || {
                pending.set(false);
                if let Some(state) = weak.upgrade() {
                    state.borrow_mut().refresh_projects();
                }
            });
        });
    } else {
        tracing::warn!("Desk project monitoring unavailable, use rustictl reload");
    }

    {
        let weak = Rc::downgrade(&state);
        state.borrow().widget_dashboard.on_recheck(Rc::new(move || {
            let Some(state) = weak.upgrade() else { return };
            let generation = state.borrow_mut().widgets.recheck_updates();
            DaemonState::show_widget_status(&state, "updates");
            let Some(generation) = generation else { return };
            // The helper may wait 70 s for its lock, then 60 s + 3 s
            // for checkupdates. Allow retry even if the stream went silent.
            let weak = Rc::downgrade(&state);
            glib::timeout_add_local_once(Duration::from_secs(150), move || {
                let Some(state) = weak.upgrade() else { return };
                let expired = state.borrow_mut().widgets.expire_refresh(generation);
                if expired {
                    DaemonState::show_widget_status(&state, "updates");
                }
            });
        }));
    }

    {
        // Let the session apply its one-shot login defaults before detecting
        // the first profile. Later power/display changes need no warm-up.
        let weak = Rc::downgrade(&state);
        glib::timeout_add_local_once(Duration::from_secs(2), move || {
            if let Some(state) = weak.upgrade() {
                let mut st = state.borrow_mut();
                st.laptop.ready = true;
                st.sync_laptop();
            }
        });
    }

    {
        let weak_start = Rc::downgrade(&state);
        state
            .borrow()
            .launcher
            .register_wallpaper_start(Rc::new(move || {
                if let Some(state_rc) = weak_start.upgrade() {
                    let mut st = state_rc.borrow_mut();
                    if let Some(task) = st.wallpaper_rotation_task.take() {
                        task.abort();
                    }
                    st.wallpaper_rotation.bump_generation();
                }
            }));
    }

    // The wallpaper service restores the picture on login without a
    // WallpaperApplied event. Only sample it, through the same validated,
    // serialized theme transition as a manual pick. Never run the setter.
    if let Some(path) = last_wallpaper
        && state
            .borrow()
            .config_store
            .config()
            .launcher
            .wallpaper_accents
    {
        spawn_wallpaper_accent_update(&state, path, None, None);
    }
    sync_wallpaper_rotation(&state);

    let weak = Rc::downgrade(&state);
    glib::MainContext::default().spawn_local(async move {
        while let Ok(update) = widget_rx.recv().await {
            let Some(state) = weak.upgrade() else {
                break;
            };
            let dashboard_sync = {
                let mut st = state.borrow_mut();
                let id = update.id.clone();
                if st.widgets.receive(update) {
                    st.sync_extensions();
                    for (_, bar) in &st.bars {
                        bar.update_widgets(&st.widgets, Some(&id));
                    }
                    st.widget_dashboard.is_open().then(|| {
                        (
                            st.widget_dashboard.clone(),
                            id.clone(),
                            st.widgets.get(&id).cloned(),
                        )
                    })
                } else {
                    None
                }
            };
            if let Some((dashboard, id, latest)) = dashboard_sync {
                dashboard.sync_widget(&id, latest.as_ref());
            }
        }
    });

    state.borrow().sync_agents();
    let weak = Rc::downgrade(&state);
    glib::MainContext::default().spawn_local(async move {
        while let Ok(update) = agents_rx.recv().await {
            let Some(state) = weak.upgrade() else {
                break;
            };
            let mut st = state.borrow_mut();
            if st.agents.receive(update) {
                st.sync_agents();
            }
        }
    });

    // UI widget actions (Umbriel, Services, Popups, Metrics visibility, Tray DBusMenu, Dock)
    let state_for_ui_actions = Rc::clone(&state);
    let umbriel_action_tx = ctx.action_tx;
    glib::MainContext::default().spawn_local(async move {
        while let Ok(action) = ui_action_rx.recv().await {
            match action {
                UiAction::Umbriel(umbriel_action) => {
                    state_for_ui_actions.borrow().release_bars();
                    if let Err(err) = umbriel_action_tx.try_send(umbriel_action) {
                        tracing::warn!(error = %err, "failed to queue Umbriel action from UI");
                    }
                }
                UiAction::ExtensionTaskCount(generation, count) => {
                    let mut st = state_for_ui_actions.borrow_mut();
                    st.extensions.set_tasks(generation, count);
                    st.sync_extensions();
                }
                UiAction::DockPage(instance, page) => {
                    use rusti_core::control::LauncherMode;
                    let st = state_for_ui_actions.borrow();
                    let Some((monitor, bar)) = st.bars.iter().find(|(_, b)| b.instance == instance)
                    else {
                        continue;
                    };
                    let kind = match page {
                        DockPage::SystemLink(SystemLink::Monitor) => Kind::Monitor,
                        DockPage::Controls | DockPage::QuickCenter | DockPage::SystemLink(_) => {
                            Kind::System
                        }
                        DockPage::History
                        | DockPage::Badge
                        | DockPage::Apps
                        | DockPage::AppAgents
                        | DockPage::Search => Kind::Apps,
                        DockPage::Agents => Kind::Spaces,
                    };
                    // Shortcuts live on the compact face. Reject queued actions
                    // from discarded details or an unavailable dock.
                    let direct = matches!(
                        page,
                        DockPage::Badge | DockPage::Search | DockPage::QuickCenter
                    );
                    if !bar.can_anchor_menu() || (!direct && bar.selected_card() != Some(kind)) {
                        continue;
                    }
                    match page {
                        DockPage::Apps
                        | DockPage::Search
                        | DockPage::Agents
                        | DockPage::AppAgents => {
                            let mode = if matches!(page, DockPage::Apps | DockPage::Search) {
                                LauncherMode::Apps
                            } else {
                                LauncherMode::Agents
                            };
                            if let ControlResponse::Err(message) =
                                st.toggle_launcher(mode, Some((monitor.clone(), kind)))
                            {
                                tracing::warn!(%message, "failed to open the launcher");
                            }
                        }
                        DockPage::Controls
                        | DockPage::QuickCenter
                        | DockPage::SystemLink(_)
                        | DockPage::History
                        | DockPage::Badge => {
                            st.control_center_on(kind, Some(monitor.clone()));
                            match page {
                                DockPage::History | DockPage::Badge => {
                                    st.control_center.show_history(true, &st.services)
                                }
                                DockPage::SystemLink(link) => st.control_center.open_link(link),
                                _ => {}
                            }
                        }
                    }
                }
                UiAction::Widget(instance, id, action) => {
                    let toggle_dashboard = {
                        let mut st = state_for_ui_actions.borrow_mut();
                        if matches!(action, crate::widget::Action::Click) {
                            match resolve_widget_click(
                                st.widgets.has_click_command(&id),
                                st.widgets.get(&id),
                            ) {
                                WidgetClickOutcome::RunCommand => {
                                    st.widgets.activate(&id, action);
                                    None
                                }
                                WidgetClickOutcome::ToggleDashboard => {
                                    let Some((monitor, _)) =
                                        st.bars.iter().find(|(_, b)| b.instance == instance)
                                    else {
                                        continue;
                                    };
                                    let monitor = Some(monitor.clone());
                                    st.release_bars();
                                    st.launcher.hide();
                                    st.tray_menu.close();
                                    st.dock_menu.close();
                                    if st.control_center.is_open() {
                                        st.control_center.hide();
                                    }
                                    if st.calendar.is_open() {
                                        st.calendar.hide();
                                    }
                                    st.widgets
                                        .get(&id)
                                        .cloned()
                                        .map(|data| (st.widget_dashboard.clone(), monitor, data))
                                }
                                WidgetClickOutcome::Noop => None,
                            }
                        } else {
                            st.widgets.activate(&id, action);
                            None
                        }
                    };
                    if let Some((dashboard, monitor, data)) = toggle_dashboard {
                        dashboard.toggle(&id, monitor.as_ref(), &data);
                        if let Some((_, bar)) = state_for_ui_actions
                            .borrow()
                            .bars
                            .iter()
                            .find(|(m, _)| Some(m) == monitor.as_ref())
                        {
                            dashboard.follow_dock(bar);
                        }
                    }
                }
                UiAction::SettleLaptop(generation) => {
                    let mut state = state_for_ui_actions.borrow_mut();
                    let DaemonState {
                        laptop,
                        config_store,
                        services,
                        service_cmd_tx,
                        ..
                    } = &mut *state;
                    laptop.settle(
                        generation,
                        config_store.config().laptop,
                        services,
                        service_cmd_tx,
                    );
                }
                UiAction::Service(cmd) => {
                    if let Err(err) = state_for_ui_actions.borrow().send_service_command(cmd) {
                        tracing::warn!(error = %err, "failed to forward UI service command");
                    }
                }
                UiAction::History(show) => {
                    let st = state_for_ui_actions.borrow();
                    if show && !st.control_center.is_open() {
                        st.toggle_control_center(Kind::Apps);
                    }
                    st.control_center.show_history(show, &st.services);
                }
                UiAction::Notification(cmd) => state_for_ui_actions.borrow().send_notification(cmd),
                UiAction::Desk(page) => {
                    let st = state_for_ui_actions.borrow();
                    st.release_bars();
                    if st.control_center.is_open() {
                        st.toggle_control_center(Kind::System);
                    }
                    st.runtime.spawn(async move {
                        if !tokio::process::Command::new("rusti-desk")
                            .args(page)
                            .stderr(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .status()
                            .await
                            .is_ok_and(|s| s.success())
                        {
                            tracing::warn!("Rusti Desk unavailable");
                        }
                    });
                }
                UiAction::ToggleOverview => {
                    state_for_ui_actions.borrow().toggle_overview(None);
                }
                UiAction::DismissCard(source) => {
                    let st = state_for_ui_actions.borrow();
                    if let Some((_, bar)) = st.bars.iter().find(|(_, b)| b.window() == &source) {
                        bar.collapse_ember();
                    }
                }
                UiAction::FocusBar(source, last) => {
                    let st = state_for_ui_actions.borrow();
                    if let Some(target) = st.control_center.keyboard_target(&source) {
                        st.release_bars();
                        if st
                            .bars
                            .iter()
                            .any(|(m, b)| *m == target && b.focus_bar(last))
                        {
                            st.control_center.hide();
                            st.backdrop.finish_exit();
                        } else {
                            source.announce(
                                "No bar controls available",
                                gtk4::AccessibleAnnouncementPriority::Medium,
                            );
                        }
                    }
                }
                UiAction::ToggleControlCenter => {
                    state_for_ui_actions
                        .borrow()
                        .toggle_control_center(Kind::System);
                }
                UiAction::Focus(enabled, minutes) => {
                    let _ = DaemonState::focus(&state_for_ui_actions, enabled, minutes);
                }
                UiAction::ToggleCalendar(instance) => {
                    state_for_ui_actions.borrow().toggle_calendar(instance);
                }
                UiAction::MetricsVisibilityChanged => {
                    state_for_ui_actions.borrow().sync_metrics_active();
                }
                UiAction::OpenTrayMenu {
                    item_id,
                    anchor_widget,
                } => {
                    handle_open_tray_menu(&state_for_ui_actions, item_id, anchor_widget);
                }
                UiAction::OpenDockMenu {
                    app_id,
                    anchor_widget,
                } => {
                    handle_open_dock_menu(&state_for_ui_actions, &app_id, &anchor_widget);
                }
                UiAction::OpenDockWindowPicker {
                    app_id,
                    anchor_widget,
                } => {
                    handle_open_dock_window_picker(
                        &state_for_ui_actions,
                        &app_id,
                        &anchor_widget,
                        &umbriel_action_tx,
                    );
                }
                UiAction::CloseDockMenu => {
                    let dock_menu = state_for_ui_actions.borrow().dock_menu.clone();
                    dock_menu.close();
                }
                UiAction::Dock(DockAction::FocusWindow { window_id }) => {
                    state_for_ui_actions.borrow().release_bars();
                    let (dock_menu, focus_action) = {
                        let st = state_for_ui_actions.borrow();
                        (
                            st.dock_menu.clone(),
                            resolve_live_window_focus(&st.compositor, &window_id),
                        )
                    };
                    dock_menu.close();
                    if let Some(umbriel_action) = focus_action {
                        if let Err(err) = umbriel_action_tx.try_send(umbriel_action) {
                            tracing::warn!(
                                error = %err,
                                "failed to queue Umbriel focus action from dock"
                            );
                        }
                    } else {
                        tracing::debug!(
                            window_id = %window_id,
                            "ignoring dock focus request for window that is no longer open"
                        );
                    }
                }
                UiAction::Dock(dock_action) => {
                    state_for_ui_actions.borrow().dock_menu.close();
                    spawn_config_transition(&state_for_ui_actions, async move |state| {
                        let (runtime, mut pins, index) = {
                            let st = state.borrow();
                            (
                                st.runtime.clone(),
                                st.dock_pins.clone(),
                                st.desktop_index.clone(),
                            )
                        };
                        let result = runtime
                            .spawn_blocking(move || {
                                pins.apply(dock_action, &index)
                                    .map(|changed| (pins, changed))
                            })
                            .await;
                        match result {
                            Ok(Ok((pins, changed))) => {
                                let mut st = state.borrow_mut();
                                st.dock_pins = pins;
                                if changed {
                                    let pinned = st.dock_pins.pinned().to_vec();
                                    let DaemonState {
                                        bars,
                                        compositor,
                                        desktop_index,
                                        ..
                                    } = &mut *st;
                                    for (_, bar) in bars.iter_mut() {
                                        bar.set_pinned_apps(
                                            pinned.clone(),
                                            compositor,
                                            desktop_index,
                                        );
                                    }
                                }
                            }
                            Ok(Err(err)) => tracing::warn!(error = %err, "dock pin update failed"),
                            Err(err) => tracing::warn!(error = %err, "dock pin worker failed"),
                        }
                    });
                }
                UiAction::WallpaperApplied(path) => {
                    {
                        let mut st = state_for_ui_actions.borrow_mut();
                        if let Some(task) = st.wallpaper_rotation_task.take() {
                            task.abort();
                        }
                        st.wallpaper_rotation.record_manual_selection(path.clone());
                    }
                    reset_wallpaper_rotation_timer(&state_for_ui_actions);
                    spawn_wallpaper_accent_update(&state_for_ui_actions, path, None, None);
                }
                UiAction::ReloadConfig => spawn_reload(&state_for_ui_actions, true, None),
                UiAction::OpenLauncher(mode) => {
                    let st = state_for_ui_actions.borrow();
                    if let ControlResponse::Err(message) =
                        st.toggle_launcher(mode, st.menu_source())
                    {
                        tracing::warn!(%message, "failed to open the launcher");
                    }
                }
                UiAction::FocusAgentWindow => {
                    let focus = state_for_ui_actions.borrow().agent_window();
                    if let Some(focus) = focus
                        && umbriel_action_tx.try_send(focus).is_err()
                    {
                        tracing::warn!("failed to queue agent window focus");
                    }
                }
                UiAction::RecordingChanged => {
                    let mut st = state_for_ui_actions.borrow_mut();
                    st.sync_toasts();
                    let recording = st.capture.recording();
                    for (_, bar) in &st.bars {
                        bar.set_recording(recording);
                    }
                }
                UiAction::StopRecording => {
                    let _ = state_for_ui_actions.borrow().capture.stop();
                }
                UiAction::SettingsSaved(reply) => {
                    let (tx, rx) = oneshot::channel();
                    spawn_reload(&state_for_ui_actions, false, Some(tx));
                    glib::MainContext::default().spawn_local(async move {
                        let _ = reply.try_send(matches!(rx.await, Ok(ControlResponse::Ok)));
                    });
                }
            }
        }
    });

    let monitors = display.monitors();
    sync_monitors(&state, app, &monitors);

    let state_for_monitors = Rc::clone(&state);
    let app_for_monitors = app.clone();
    monitors.connect_items_changed(move |list, _pos, _removed, _added| {
        sync_monitors(&state_for_monitors, &app_for_monitors, list);
    });

    reschedule_clock_tick(Rc::clone(&state));

    // Umbriel compositor events
    let state_for_events = Rc::clone(&state);
    glib::MainContext::default().spawn_local(async move {
        while let Ok(event) = ctx.event_rx.recv().await {
            let dock_sync = {
                let mut st = state_for_events.borrow_mut();
                let windows = matches!(&event, UmbrielEvent::Windows(_));
                let outputs_changed = matches!(&event, UmbrielEvent::Outputs(_));
                let dock_relevant = matches!(
                    &event,
                    UmbrielEvent::Windows(_) | UmbrielEvent::Workspaces(_)
                );
                st.compositor.apply_event(event);
                if dock_relevant && !windows {
                    st.launcher.sync_workspaces(st.compositor.ambiguous_names());
                }
                if dock_relevant {
                    st.sync_profiles();
                }
                if windows {
                    st.launcher
                        .refresh(&st.desktop_index, st.compositor.windows())
                }
                if outputs_changed {
                    st.sync_laptop();
                    st.control_center
                        .update_outputs(st.compositor.outputs(), &st.services);
                }
                st.sync_toasts();
                let DaemonState {
                    bars,
                    compositor,
                    desktop_index,
                    ..
                } = &mut *st;
                for (_, bar) in bars.iter_mut() {
                    bar.update_compositor(compositor, desktop_index);
                }
                (dock_relevant && st.dock_menu.is_open()).then(|| {
                    let effective_dock = rusti_core::config::DockConfig {
                        pinned: st.dock_pins.pinned().to_vec(),
                        ..st.config_store.config().dock.clone()
                    };
                    (
                        st.dock_menu.clone(),
                        project_dock(&st.compositor, &effective_dock, &st.desktop_index),
                        st.ui_action_tx.clone(),
                    )
                })
            };
            if let Some((dock_menu, entries, tx)) = dock_sync {
                dock_menu.sync_entries(&entries, &tx);
            }
        }
    });

    // System service events (Audio, Battery, Network, Bluetooth, MPRIS, Tray, Backlight, Metrics, Inhibitors, Sleep resume)
    let state_for_services = Rc::clone(&state);
    glib::MainContext::default().spawn_local(async move {
        while let Ok(event) = ctx.service_event_rx.recv().await {
            if matches!(event, ServiceEvent::ResumedFromSleep) {
                tracing::info!(
                    "system resumed from sleep; refreshing clocks and rescheduling minute timer"
                );
                reschedule_clock_tick(Rc::clone(&state_for_services));
                let st = state_for_services.borrow();
                let _ = st.send_service_command(ServiceCommand::RefreshChargeLimit);
                continue;
            }

            if let ServiceEvent::ShowAgent(address) = event {
                let (worker, tx) = {
                    let st = state_for_services.borrow();
                    let config = st.agents.config().clone();
                    (
                        st.runtime
                            .spawn(rusti_services::agents::show(config, address)),
                        st.ui_action_tx.clone(),
                    )
                };
                glib::MainContext::default().spawn_local(async move {
                    match worker.await {
                        Ok(Ok(())) => {
                            let _ = tx.send(UiAction::FocusAgentWindow).await;
                        }
                        Ok(Err(error)) => tracing::warn!(error, "could not show agent"),
                        Err(_) => {}
                    }
                });
                continue;
            }

            let notifications = matches!(event, ServiceEvent::Notifications(_));
            let changed_page = match &event {
                ServiceEvent::Network(_) => Some(crate::connectivity::Page::Wifi),
                ServiceEvent::Bluetooth(_) => Some(crate::connectivity::Page::Bluetooth),
                _ => None,
            };
            let is_audio = matches!(event, ServiceEvent::Audio(_));
            let is_backlight = matches!(event, ServiceEvent::Backlight(_));

            let mut st = state_for_services.borrow_mut();
            if let ServiceEvent::Metrics(sample) = &event
                && st.bars.iter().any(|(_, bar)| bar.has_expanded_metrics())
            {
                st.control_center
                    .set_cpu(sample.cpu_valid.then_some(sample.cpu_percent));
                // Record each observation, even if integer percentages have not changed.
                for (_, bar) in &st.bars {
                    bar.ember_sample(*sample);
                }
            }
            let power_changed = matches!(event, ServiceEvent::LaptopPower(_));
            if let ServiceEvent::BatteryReading(reading) = event {
                st.battery.reading = reading;
                st.sync_battery();
                continue;
            }
            let profiles = matches!(event, ServiceEvent::PowerProfiles(_));
            let privacy_update = matches!(
                event,
                ServiceEvent::Privacy(_) | ServiceEvent::SessionUnlocked(_)
            );
            let locked = matches!(event, ServiceEvent::SessionUnlocked(false));
            let changed = st.services.apply_event(event);
            if locked && changed {
                st.dismiss_private_views();
            }
            if privacy_update && changed {
                st.sync_toasts();
            }
            if (profiles || notifications) && changed {
                st.sync_battery();
            }
            if power_changed && changed {
                st.sync_laptop();
            }
            if notifications && changed {
                st.sync_toasts();
                st.calendar
                    .reminders
                    .set_available(st.services.notifications.available);
            }
            let max_vol = st.config_store.config().services.max_volume_percent;
            let timeout_ms = st.config_store.config().services.osd_timeout_ms;

            if changed {
                let DaemonState {
                    bars,
                    services,
                    control_center,
                    ..
                } = &mut *st;
                for (_, bar) in bars.iter_mut() {
                    bar.update_services(services);
                }
                control_center.update_services(services, max_vol);
                if let Some(page) = changed_page {
                    control_center.refresh_connections(page);
                }

                if is_audio
                    && let Some(action) = st.osd.active_action()
                    && osd_action_matches_audio(action)
                {
                    let monitor = st.active_monitor();
                    let payload = project_osd_payload(action, &st.services, max_vol);
                    st.osd
                        .show_for_action(action, payload, timeout_ms, monitor.as_ref());
                } else if is_backlight
                    && let Some(action) = st.osd.active_action()
                    && osd_action_matches_backlight(action)
                {
                    let monitor = st.active_monitor();
                    let payload = project_osd_payload(action, &st.services, max_vol);
                    st.osd
                        .show_for_action(action, payload, timeout_ms, monitor.as_ref());
                }
            }
        }
    });

    // Live config & CSS file watcher
    let state_for_reload = Rc::clone(&state);
    glib::MainContext::default().spawn_local(async move {
        while ctx.reload_rx.recv().await.is_ok() {
            spawn_reload(&state_for_reload, false, None);
        }
    });

    // Control socket requests (`rustictl`)
    let state_for_control = Rc::clone(&state);
    let app_for_control = app.clone();
    let shutdown_tx_for_control = ctx.shutdown_tx;
    glib::MainContext::default().spawn_local(async move {
        while let Ok((request, reply_tx)) = ctx.control_rx.recv().await {
            match request {
                ControlRequest::OpenSpace { workspace, expect } => {
                    let st = state_for_control.borrow();
                    st.launcher.open_space(
                        &workspace,
                        expect.as_deref(),
                        &st.config_store.config().launcher,
                        move |result| {
                            let _ = reply_tx.send(result.map_or_else(
                                |e| ControlResponse::Err(e.into()),
                                |_| ControlResponse::Ok,
                            ));
                        },
                    );
                }
                ControlRequest::ToggleLauncher { mode } => {
                    let _ = reply_tx.send(state_for_control.borrow().toggle_launcher(mode, None));
                }
                ControlRequest::ToggleDnd => state_for_control
                    .borrow()
                    .notification_request(NotificationCommand::ToggleDnd, reply_tx),
                ControlRequest::NotificationInvokeLatest => state_for_control
                    .borrow()
                    .notification_request(NotificationCommand::InvokeLatest, reply_tx),
                ControlRequest::NotificationDismissLatest => state_for_control
                    .borrow()
                    .notification_request(NotificationCommand::DismissLatest, reply_tx),
                ControlRequest::NotificationClear => state_for_control
                    .borrow()
                    .notification_request(NotificationCommand::Clear, reply_tx),
                ControlRequest::Focus { enabled, minutes } => {
                    let result = DaemonState::focus(&state_for_control, enabled, minutes);
                    let _ =
                        reply_tx.send(result.map_or_else(
                            |e| ControlResponse::Err(e.into()),
                            |_| ControlResponse::Ok,
                        ));
                }
                ControlRequest::ReloadProfiles => {
                    let mut st = state_for_control.borrow_mut();
                    let response = match st.reload_profiles() {
                        Ok(()) => ControlResponse::Ok,
                        Err(e) => ControlResponse::Err(e.into()),
                    };
                    let _ = reply_tx.send(response);
                }
                ControlRequest::ToggleBar => {
                    let mut st = state_for_control.borrow_mut();
                    st.profiles.toggle_bar();
                    st.update_bar_visibility();
                    st.sync_extensions();
                    let _ = reply_tx.send(ControlResponse::Ok);
                }
                ControlRequest::ToggleOverview => {
                    state_for_control.borrow().toggle_overview(Some(reply_tx));
                }
                ControlRequest::ToggleControlCenter => {
                    state_for_control
                        .borrow()
                        .toggle_control_center(Kind::System);
                    let _ = reply_tx.send(ControlResponse::Ok);
                }
                ControlRequest::ToggleCaffeine => {
                    let response = match state_for_control
                        .borrow()
                        .send_service_command(ServiceCommand::ToggleCaffeine)
                    {
                        Ok(()) => ControlResponse::Ok,
                        Err(err) => ControlResponse::Err(err),
                    };
                    let _ = reply_tx.send(response);
                }
                ControlRequest::ToggleLidAwake => {
                    let response = match state_for_control
                        .borrow()
                        .send_service_command(ServiceCommand::ToggleLidAwake)
                    {
                        Ok(()) => ControlResponse::Ok,
                        Err(err) => ControlResponse::Err(err),
                    };
                    let _ = reply_tx.send(response);
                }
                ControlRequest::Osd { action } => {
                    let mut st = state_for_control.borrow_mut();
                    let services_cfg = st.config_store.config().services.clone();
                    let cmd = osd_action_to_service_command(
                        action,
                        services_cfg.audio_step_percent,
                        services_cfg.brightness_step_percent,
                    );
                    let response = match st.send_service_command(cmd) {
                        Ok(()) => {
                            let monitor = st.active_monitor();
                            let payload = project_osd_payload(
                                action,
                                &st.services,
                                services_cfg.max_volume_percent,
                            );
                            st.osd.show_for_action(
                                action,
                                payload,
                                services_cfg.osd_timeout_ms,
                                monitor.as_ref(),
                            );
                            ControlResponse::Ok
                        }
                        Err(err) => ControlResponse::Err(err),
                    };
                    let _ = reply_tx.send(response);
                }
                ControlRequest::Capture { action } => {
                    let mut st = state_for_control.borrow_mut();
                    let config = &st.config_store.config().capture;
                    let response = match st.capture.request(action, config, st.active_monitor()) {
                        Ok(()) => ControlResponse::Ok,
                        Err(err) => ControlResponse::Err(err),
                    };
                    st.sync_extensions();
                    let _ = reply_tx.send(response);
                }
                ControlRequest::WidgetSet { id, data } => {
                    let (response, dashboard_sync) = {
                        let mut st = state_for_control.borrow_mut();
                        if let Some(result) = st.extensions.push(&id, &data) {
                            st.sync_extensions();
                            let _ = reply_tx.send(result.map_or_else(
                                |e| ControlResponse::Err(e.into()),
                                |_| ControlResponse::Ok,
                            ));
                            continue;
                        }
                        match st.widgets.set(&id, data) {
                            Ok(()) => {
                                st.sync_extensions();
                                for (_, bar) in &st.bars {
                                    bar.update_widgets(&st.widgets, Some(&id));
                                }
                                let sync = st.widget_dashboard.is_open().then(|| {
                                    (
                                        st.widget_dashboard.clone(),
                                        id.clone(),
                                        st.widgets.get(&id).cloned(),
                                    )
                                });
                                (ControlResponse::Ok, sync)
                            }
                            Err(err) => (ControlResponse::Err(err.to_owned()), None),
                        }
                    };
                    if let Some((dashboard, id, latest)) = dashboard_sync {
                        dashboard.sync_widget(&id, latest.as_ref());
                    }
                    let _ = reply_tx.send(response);
                }
                ControlRequest::ExportTheme => {
                    spawn_config_transition(&state_for_control, async move |state| {
                        let (runtime, dir, theme) = {
                            let st = state.borrow();
                            if let Some(err) = st.combined_last_error() {
                                let _ = reply_tx.send(ControlResponse::Err(err));
                                return;
                            }
                            (
                                st.runtime.clone(),
                                st.config_store.paths().dir.clone(),
                                st.active_theme.effective().clone(),
                            )
                        };
                        let response = match export_umbriel(runtime, dir, theme).await {
                            Ok(()) => ControlResponse::Ok,
                            Err(err) => ControlResponse::Err(err),
                        };
                        let _ = reply_tx.send(response);
                    });
                }
                ControlRequest::ApplyWallpaperAccent { path, export } => {
                    spawn_wallpaper_accent_update(
                        &state_for_control,
                        path,
                        Some(export),
                        Some(reply_tx),
                    );
                }
                ControlRequest::RestoreFixedTheme { export } => {
                    spawn_restore_fixed_theme(&state_for_control, export, reply_tx);
                }
                ControlRequest::WallpaperNext => {
                    spawn_wallpaper_rotation_step(Rc::clone(&state_for_control), Some(reply_tx));
                }
                ControlRequest::WallpaperFavoriteToggle { path } => {
                    let runtime = state_for_control.borrow().runtime.clone();
                    glib::MainContext::default().spawn_local(async move {
                        let response = match runtime
                            .spawn_blocking(move || {
                                crate::launcher::rotation::Favorites::toggle(
                                    &crate::launcher::rotation::favorites_file(),
                                    &path,
                                )
                            })
                            .await
                        {
                            Ok(Ok(_)) => ControlResponse::Ok,
                            Ok(Err(err)) => ControlResponse::Err(err.to_owned()),
                            Err(_) => {
                                ControlResponse::Err("wallpaper favorite worker failed".to_owned())
                            }
                        };
                        let _ = reply_tx.send(response);
                    });
                }
                ControlRequest::Reload => {
                    spawn_reload(&state_for_control, true, Some(reply_tx));
                }
                ControlRequest::Status => {
                    let st = state_for_control.borrow();
                    let report = st.build_status_report();
                    let _ = reply_tx.send(ControlResponse::Status(report));
                }
                ControlRequest::Quit => {
                    tracing::info!("received control quit request; shutting down rustid");
                    shutdown_daemon_ui(&state_for_control);
                    let _ = shutdown_tx_for_control.send(true);
                    let _ = reply_tx.send(ControlResponse::Ok);
                    app_for_control.quit();
                    break;
                }
            }
        }
    });

    // SIGTERM / SIGINT handler
    let state_for_signal = Rc::clone(&state);
    let app_for_signal = app.clone();
    glib::MainContext::default().spawn_local(async move {
        if ctx.signal_rx.recv().await.is_ok() {
            shutdown_daemon_ui(&state_for_signal);
            app_for_signal.quit();
        }
    });
}

fn sanitize_theme_export_error(err: &str) -> String {
    if err.starts_with("use a hex color for ") {
        err.to_owned()
    } else {
        "failed to export umbriel-colors.toml".to_owned()
    }
}

// Serialize config, theme and dock changes in FIFO order. Take snapshots inside the
// transition and keep the lock through the worker write and GTK commit.
fn spawn_config_transition(
    state: &Rc<RefCell<DaemonState>>,
    run: impl AsyncFnOnce(Rc<RefCell<DaemonState>>) + 'static,
) {
    let lock = Rc::clone(&state.borrow().config_transition);
    let state = Rc::clone(state);
    glib::MainContext::default().spawn_local(async move {
        let _guard = lock.lock().await;
        run(state).await;
    });
}

async fn export_umbriel(
    runtime: tokio::runtime::Handle,
    dir: PathBuf,
    theme: ThemeConfig,
) -> Result<(), String> {
    match runtime
        .spawn_blocking(move || rusti_core::theme::export_umbriel_colors(&dir, &theme))
        .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(sanitize_theme_export_error(&err)),
        Err(_) => Err("theme export worker failed".to_owned()),
    }
}

fn spawn_reload(
    state: &Rc<RefCell<DaemonState>>,
    explicit: bool,
    reply_tx: Option<oneshot::Sender<ControlResponse>>,
) {
    spawn_config_transition(state, async move |state| {
        // Settings edits never change XDG application directories. Only an
        // explicit reload requests a fresh index. GTK remains responsive.
        let runtime = state.borrow().runtime.clone();
        let dir = state.borrow().config_store.paths().dir.clone();
        let Ok((index, catalog)) = runtime
            .spawn_blocking(move || {
                (
                    explicit.then(|| DesktopIndex::scan_dirs(&DesktopIndex::default_xdg_dirs())),
                    crate::extensions::Catalog::load(&dir),
                )
            })
            .await
        else {
            if let Some(tx) = reply_tx {
                let _ = tx.send(ControlResponse::Err(
                    "Application or extension scan failed".into(),
                ));
            }
            return;
        };
        let reload = state.borrow_mut().reload_all(index, catalog);
        let accepted = reload.is_ok();
        sync_wallpaper_rotation(&state);
        let response = match reload {
            Ok(Some((dir, theme))) => {
                let runtime = state.borrow().runtime.clone();
                let result = export_umbriel(runtime, dir, theme).await;
                state.borrow_mut().export_error = result.as_ref().err().cloned();
                match result {
                    Ok(()) => ControlResponse::Ok,
                    Err(err) => {
                        tracing::warn!(error = %err, "failed syncing umbriel-colors.toml after reload");
                        ControlResponse::Err(format!("Settings loaded. {err}. Retry reload."))
                    }
                }
            }
            Ok(None) => ControlResponse::Ok,
            Err(err) => {
                tracing::warn!(
                    error = %err, explicit,
                    "config/CSS reload failed; preserving previous valid state"
                );
                ControlResponse::Err(err)
            }
        };
        // A history checkpoint locks the same directory as the color export.
        if accepted {
            state.borrow().checkpoint_settings();
        }
        if let Some(tx) = reply_tx {
            let _ = tx.send(response);
        }
    });
}

fn spawn_wallpaper_accent_update(
    state: &Rc<RefCell<DaemonState>>,
    path: PathBuf,
    explicit_export: Option<bool>,
    reply_tx: Option<oneshot::Sender<ControlResponse>>,
) {
    spawn_config_transition(state, async move |state| {
        let is_explicit = explicit_export.is_some();
        let (runtime, dir, export_needed) = {
            let st = state.borrow();
            let launcher = &st.config_store.config().launcher;
            if !is_explicit && !launcher.wallpaper_accents {
                return;
            }
            (
                st.runtime.clone(),
                st.config_store.paths().dir.clone(),
                explicit_export.unwrap_or(false) || launcher.export_umbriel_colors,
            )
        };
        let sampled = runtime
            .spawn_blocking(move || crate::wallpaper_accent::sample_wallpaper_file(&path))
            .await;

        let sample = match sampled {
            Ok(Ok(sample)) => sample,
            Ok(Err(err)) => {
                tracing::warn!(
                    error = %err,
                    "failed to derive wallpaper accent; retaining last valid colors"
                );
                state.borrow_mut().active_theme.record_error(err.clone());
                if let Some(tx) = reply_tx {
                    let _ = tx.send(ControlResponse::Err(err));
                }
                return;
            }
            Err(_) => {
                let err = "wallpaper accent worker failed".to_owned();
                tracing::warn!("wallpaper accent worker failed; retaining last valid colors");
                state.borrow_mut().active_theme.record_error(err.clone());
                if let Some(tx) = reply_tx {
                    let _ = tx.send(ControlResponse::Err(err));
                }
                return;
            }
        };

        let preview_theme = {
            let mut st = state.borrow_mut();
            let preview = st.active_theme.preview_sample(sample);
            if let Err(err) = st
                .style_manager
                .preview_theme_with_validator(&preview.theme, validate_gtk_css)
            {
                tracing::warn!(
                    error = %err,
                    "derived wallpaper stylesheet failed validation; retaining last valid colors"
                );
                st.active_theme.record_error(err.clone());
                if let Some(tx) = reply_tx {
                    let _ = tx.send(ControlResponse::Err(err));
                }
                return;
            }
            preview.theme
        };

        if export_needed && let Err(err) = export_umbriel(runtime, dir, preview_theme).await {
            tracing::warn!(
                error = %err,
                "failed exporting wallpaper accents for Umbriel; retaining last valid colors"
            );
            state.borrow_mut().active_theme.record_error(err.clone());
            if let Some(tx) = reply_tx {
                let _ = tx.send(ControlResponse::Err(err));
            }
            return;
        }

        let response = {
            let mut st = state.borrow_mut();
            let prev_theme = st.active_theme.clone();
            let prev_explicit = st.active_theme_explicit;
            st.active_theme.apply_sample(sample);
            st.active_theme_explicit = is_explicit;
            let effective = st.active_theme.effective().clone();
            match st
                .style_manager
                .apply_theme_with_validator(&effective, validate_gtk_css)
            {
                Ok(_) => {
                    st.apply_live_theme_css();
                    ControlResponse::Ok
                }
                Err(err) => {
                    st.active_theme = prev_theme;
                    st.active_theme_explicit = prev_explicit;
                    st.active_theme.record_error(err.clone());
                    tracing::warn!(
                        error = %err,
                        "failed activating wallpaper accent stylesheet; retaining last valid colors"
                    );
                    ControlResponse::Err(err)
                }
            }
        };

        if let Some(tx) = reply_tx {
            let _ = tx.send(response);
        }
    });
}

fn install_wallpaper_rotation_timer(state: &Rc<RefCell<DaemonState>>, interval: Duration) {
    let old_timer = state.borrow_mut().wallpaper_rotation_timer.take();
    if let Some(source_id) = old_timer {
        source_id.remove();
    }
    let weak = Rc::downgrade(state);
    let source_id = glib::timeout_add_local(interval, move || {
        let Some(state_rc) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        if !state_rc.borrow().wallpaper_rotation.is_active() {
            state_rc.borrow_mut().wallpaper_rotation_timer = None;
            return glib::ControlFlow::Break;
        }
        spawn_wallpaper_rotation_step(state_rc, None);
        glib::ControlFlow::Continue
    });
    state.borrow_mut().wallpaper_rotation_timer = Some(source_id);
}

fn reset_wallpaper_rotation_timer(state: &Rc<RefCell<DaemonState>>) {
    let interval = state.borrow().wallpaper_rotation.interval();
    if let Some(interval) = interval {
        install_wallpaper_rotation_timer(state, interval);
    }
}

fn sync_wallpaper_rotation(state: &Rc<RefCell<DaemonState>>) {
    use crate::launcher::rotation::RotationTransition;

    let (old_timer, transition) = {
        let mut st = state.borrow_mut();
        let prev_gen = st.wallpaper_rotation.generation();
        let launcher_cfg = st.config_store.config().launcher.clone();
        let transition = st.wallpaper_rotation.reconfigure(&launcher_cfg);
        if st.wallpaper_rotation.generation() != prev_gen
            && let Some(task) = st.wallpaper_rotation_task.take()
        {
            task.abort();
        }
        let old_timer = match transition {
            RotationTransition::Unchanged => None,
            RotationTransition::Stopped | RotationTransition::Scheduled(_) => {
                st.wallpaper_rotation_timer.take()
            }
        };
        (old_timer, transition)
    };

    if let Some(source_id) = old_timer {
        source_id.remove();
    }

    match transition {
        RotationTransition::Unchanged => {}
        RotationTransition::Stopped => {
            tracing::info!("stopped periodic wallpaper rotation");
        }
        RotationTransition::Scheduled(interval) => {
            install_wallpaper_rotation_timer(state, interval);
            tracing::info!(
                interval_secs = interval.as_secs(),
                "scheduled periodic wallpaper rotation"
            );
        }
    }
}

fn spawn_wallpaper_rotation_step(
    state: Rc<RefCell<DaemonState>>,
    reply_tx: Option<oneshot::Sender<ControlResponse>>,
) {
    let manual_trigger = reply_tx.is_some();
    let (generation, runtime, launcher_cfg, current_last) = {
        let mut st = state.borrow_mut();
        if st.launcher.busy() {
            if let Some(tx) = reply_tx {
                let _ = tx.send(ControlResponse::Err(
                    "Launcher action in progress".to_owned(),
                ));
            }
            return;
        }
        if !manual_trigger
            && (!st.wallpaper_rotation.is_active() || st.wallpaper_rotation_task.is_some())
        {
            return;
        }
        if manual_trigger {
            if let Some(task) = st.wallpaper_rotation_task.take() {
                task.abort();
            }
            st.wallpaper_rotation.bump_generation();
        }
        (
            st.wallpaper_rotation.generation(),
            st.runtime.clone(),
            st.config_store.config().launcher.clone(),
            st.wallpaper_rotation.last_applied().map(PathBuf::from),
        )
    };

    let folder_state = crate::launcher::folder_state_file();
    let favorites_state = crate::launcher::rotation::favorites_file();
    let worker = runtime.spawn(async move {
        crate::launcher::rotation::rotate_once(
            &launcher_cfg,
            &folder_state,
            &favorites_state,
            current_last.as_deref(),
        )
        .await
    });
    state.borrow_mut().wallpaper_rotation_task = Some(worker.abort_handle());

    glib::MainContext::default().spawn_local(async move {
        let result = worker.await;
        let mut reset_timer = false;
        let mut accent_path = None;
        let response = {
            let mut st = state.borrow_mut();
            let same_generation = st.wallpaper_rotation.generation() == generation;
            if same_generation {
                st.wallpaper_rotation_task = None;
            }
            match result {
                Ok(Ok(Some(applied))) => {
                    if st
                        .wallpaper_rotation
                        .record_rotated(generation, applied.clone())
                    {
                        accent_path = Some(applied.clone());
                        let seq = crate::launcher::next_wallpaper_seq();
                        let save_runtime = st.runtime.clone();
                        save_runtime.spawn_blocking(move || {
                            crate::launcher::record_last_wallpaper_if_latest(applied, seq);
                        });
                        if manual_trigger {
                            reset_timer = true;
                        }
                        ControlResponse::Ok
                    } else {
                        ControlResponse::Err("superseded by a newer wallpaper action".to_owned())
                    }
                }
                Ok(Ok(None)) => ControlResponse::Ok,
                Ok(Err(err)) => {
                    tracing::warn!(error = %err, "wallpaper rotation step skipped");
                    ControlResponse::Err(err.to_owned())
                }
                Err(_) => ControlResponse::Err("wallpaper rotation cancelled".to_owned()),
            }
        };
        if let Some(path) = accent_path {
            spawn_wallpaper_accent_update(&state, path, None, None);
        }
        if reset_timer {
            reset_wallpaper_rotation_timer(&state);
        }
        if let Some(tx) = reply_tx {
            let _ = tx.send(response);
        }
    });
}

fn spawn_restore_fixed_theme(
    state: &Rc<RefCell<DaemonState>>,
    export: bool,
    reply_tx: oneshot::Sender<ControlResponse>,
) {
    spawn_config_transition(state, async move |state| {
        let (runtime, dir, fixed_theme, export_needed) = {
            let mut st = state.borrow_mut();
            let fixed = st.active_theme.fixed().clone();
            if let Err(err) = st
                .style_manager
                .preview_theme_with_validator(&fixed, validate_gtk_css)
            {
                st.active_theme.record_error(err.clone());
                let _ = reply_tx.send(ControlResponse::Err(err));
                return;
            }
            let export_needed = export || st.config_store.config().launcher.export_umbriel_colors;
            (
                st.runtime.clone(),
                st.config_store.paths().dir.clone(),
                fixed,
                export_needed,
            )
        };

        if export_needed && let Err(err) = export_umbriel(runtime, dir, fixed_theme).await {
            tracing::warn!(
                error = %err,
                "failed exporting restored fixed theme for Umbriel; retaining last valid colors"
            );
            state.borrow_mut().active_theme.record_error(err.clone());
            let _ = reply_tx.send(ControlResponse::Err(err));
            return;
        }

        let response = {
            let mut st = state.borrow_mut();
            let prev_theme = st.active_theme.clone();
            let prev_explicit = st.active_theme_explicit;
            st.active_theme.restore_fixed();
            st.active_theme_explicit = false;
            let effective = st.active_theme.effective().clone();
            match st
                .style_manager
                .apply_theme_with_validator(&effective, validate_gtk_css)
            {
                Ok(_) => {
                    st.apply_live_theme_css();
                    ControlResponse::Ok
                }
                Err(err) => {
                    st.active_theme = prev_theme;
                    st.active_theme_explicit = prev_explicit;
                    st.active_theme.record_error(err.clone());
                    ControlResponse::Err(err)
                }
            }
        };

        let _ = reply_tx.send(response);
    });
}

fn shutdown_daemon_ui(state: &Rc<RefCell<DaemonState>>) {
    let (clock_timer, rotation_timer, bars) = state.borrow_mut().take_shutdown_resources();
    if let Some(source_id) = clock_timer {
        source_id.remove();
    }
    if let Some(source_id) = rotation_timer {
        source_id.remove();
    }
    for bar in bars {
        bar.window().destroy();
    }
}

fn handle_open_tray_menu(
    state: &Rc<RefCell<DaemonState>>,
    item_id: String,
    anchor_widget: gtk4::Widget,
) {
    let keyboard = anchor_widget.has_focus() && anchor_widget.has_css_class("bar-key-target");
    let (stable_parent, pointing_to, req_gen, client, ui_action_tx) = {
        let st = state.borrow();
        st.close_backdrop_popups();
        st.dock_menu.close();
        let req_gen = st.tray_menu.next_generation();

        let Some((parent, pointing_to)) = resolve_bar_menu_anchor(&st.bars, &anchor_widget) else {
            tracing::debug!(
                item_id = %item_id,
                "could not resolve stable bar root container for tray menu anchor"
            );
            return;
        };

        (
            parent,
            pointing_to,
            req_gen,
            st.tray_menu_client.clone(),
            st.ui_action_tx.clone(),
        )
    };

    let weak_state = Rc::downgrade(state);
    glib::MainContext::default().spawn_local(async move {
        match client.fetch_menu(&item_id).await {
            Ok(items) => {
                let Some(state_rc) = weak_state.upgrade() else {
                    return;
                };
                let st = state_rc.borrow();
                if st.tray_menu.current_generation() != req_gen {
                    return;
                }
                // An asynchronous menu must not take focus back after Esc.
                if keyboard && (!anchor_widget.has_focus() || !anchor_widget.is_mapped()) {
                    return;
                }
                if stable_parent.root().is_none() {
                    return;
                }
                st.tray_menu
                    .show(&stable_parent, pointing_to, &item_id, &items, &ui_action_tx);
            }
            Err(err) => {
                tracing::warn!(
                    item_id = %item_id,
                    error = %err,
                    "failed to fetch DBusMenu for tray item"
                );
            }
        }
    });
}

fn handle_open_dock_menu(
    state: &Rc<RefCell<DaemonState>>,
    app_id: &str,
    anchor_widget: &gtk4::Widget,
) {
    let prepared = {
        let st = state.borrow();
        // Preserve the requesting bar's temporary keyboard focus for its
        // native popover. A pointer press has already left keyboard mode.
        st.close_backdrop_popups();
        st.dock_menu.close();
        st.tray_menu.close();

        let Some((stable_parent, pointing_to)) = resolve_bar_menu_anchor(&st.bars, anchor_widget)
        else {
            tracing::debug!(
                app_id = %app_id,
                "could not resolve stable bar root container for dock menu anchor"
            );
            return;
        };

        let effective_dock = rusti_core::config::DockConfig {
            pinned: st.dock_pins.pinned().to_vec(),
            ..st.config_store.config().dock.clone()
        };
        let entries = project_dock(&st.compositor, &effective_dock, &st.desktop_index);
        let Some(entry) = entries
            .iter()
            .find(|entry| entry.app_id.eq_ignore_ascii_case(app_id))
        else {
            return;
        };

        let pinned_pos = st
            .dock_pins
            .pinned_position(&entry.app_id, &st.desktop_index);
        let model = build_dock_menu_model(entry, pinned_pos, st.dock_pins.has_override());
        (
            st.dock_menu.clone(),
            stable_parent,
            pointing_to,
            entry.app_id.clone(),
            model,
            st.ui_action_tx.clone(),
        )
    };

    let (dock_menu, stable_parent, pointing_to, canonical_app_id, model, tx) = prepared;
    dock_menu.show(&stable_parent, pointing_to, &canonical_app_id, &model, &tx);
}

fn handle_open_dock_window_picker(
    state: &Rc<RefCell<DaemonState>>,
    app_id: &str,
    anchor_widget: &gtk4::Widget,
    umbriel_action_tx: &async_channel::Sender<UmbrielAction>,
) {
    enum PickerOutcome {
        CloseOnly(DockMenuHost),
        FocusSingle {
            dock_menu: DockMenuHost,
            window_id: String,
        },
        ShowPicker {
            dock_menu: DockMenuHost,
            stable_parent: gtk4::Widget,
            pointing_to: Option<gdk::Rectangle>,
            model: crate::dock::DockWindowPickerModel,
            tx: async_channel::Sender<UiAction>,
        },
    }

    let outcome = {
        let st = state.borrow();
        let toggle_closed = st.dock_menu.should_toggle_closed_for(app_id);
        st.close_backdrop_popups();
        st.tray_menu.close();

        if toggle_closed {
            PickerOutcome::CloseOnly(st.dock_menu.clone())
        } else {
            let effective_dock = rusti_core::config::DockConfig {
                pinned: st.dock_pins.pinned().to_vec(),
                ..st.config_store.config().dock.clone()
            };
            let entries = project_dock(&st.compositor, &effective_dock, &st.desktop_index);
            if let Some(entry) = entries
                .iter()
                .find(|entry| entry.app_id.eq_ignore_ascii_case(app_id))
            {
                if let [only] = entry.windows.as_slice() {
                    PickerOutcome::FocusSingle {
                        dock_menu: st.dock_menu.clone(),
                        window_id: only.id.clone(),
                    }
                } else if let Some(model) = build_dock_window_picker_model(entry) {
                    if let Some((stable_parent, pointing_to)) =
                        resolve_bar_menu_anchor(&st.bars, anchor_widget)
                    {
                        PickerOutcome::ShowPicker {
                            dock_menu: st.dock_menu.clone(),
                            stable_parent,
                            pointing_to,
                            model,
                            tx: st.ui_action_tx.clone(),
                        }
                    } else {
                        tracing::debug!(
                            app_id = %app_id,
                            "could not resolve stable bar root container for dock window picker anchor"
                        );
                        PickerOutcome::CloseOnly(st.dock_menu.clone())
                    }
                } else {
                    PickerOutcome::CloseOnly(st.dock_menu.clone())
                }
            } else {
                PickerOutcome::CloseOnly(st.dock_menu.clone())
            }
        }
    };

    match outcome {
        PickerOutcome::CloseOnly(dock_menu) => dock_menu.close(),
        PickerOutcome::FocusSingle {
            dock_menu,
            window_id,
        } => {
            dock_menu.close();
            if let Err(err) =
                umbriel_action_tx.try_send(UmbrielAction::WindowFocus { window: window_id })
            {
                tracing::warn!(
                    error = %err,
                    "failed to queue Umbriel focus action from dock"
                );
            }
        }
        PickerOutcome::ShowPicker {
            dock_menu,
            stable_parent,
            pointing_to,
            model,
            tx,
        } => {
            dock_menu.show_window_picker(&stable_parent, pointing_to, &model, &tx);
        }
    }
}

fn resolve_bar_menu_anchor(
    bars: &[(gdk::Monitor, BarWindow)],
    anchor_widget: &gtk4::Widget,
) -> Option<(gtk4::Widget, Option<gdk::Rectangle>)> {
    let anchor_root = anchor_widget.root();
    let parent = bars.iter().find_map(|(_, bar)| {
        let matches_window = anchor_root
            .as_ref()
            .is_some_and(|root| root == bar.window().upcast_ref::<gtk4::Root>());
        matches_window.then(|| bar.window().child()).flatten()
    })?;

    let pointing_to = anchor_widget.compute_bounds(&parent).map(|rect| {
        gdk::Rectangle::new(
            rect.x().round() as i32,
            rect.y().round() as i32,
            rect.width().round().max(1.0) as i32,
            rect.height().round().max(1.0) as i32,
        )
    });

    Some((parent, pointing_to))
}

fn validate_gtk_css(css: &str) -> Result<(), String> {
    let scratch = CssProvider::new();
    let first_error: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let captured = Rc::clone(&first_error);

    scratch.connect_parsing_error(move |_provider, section, err| {
        if let Some(gtk4::CssParserWarning::Deprecated | gtk4::CssParserWarning::Unimplemented) =
            err.kind::<gtk4::CssParserWarning>()
        {
            tracing::debug!(
                section = %section.to_str(),
                error = %err,
                "ignoring non-fatal GTK CSS parser warning during validation"
            );
            return;
        }

        let mut slot = captured.borrow_mut();
        if slot.is_none() {
            let loc = section.start_location();
            let line = loc.lines().saturating_add(1);
            let col = loc.line_chars().saturating_add(1);
            *slot = Some(format!(
                "CSS parse error at line {line}, col {col}: {}",
                err.message()
            ));
        }
    });

    scratch.load_from_string(css);

    match first_error.borrow_mut().take() {
        Some(message) => Err(message),
        None => Ok(()),
    }
}

fn sync_monitors(state: &Rc<RefCell<DaemonState>>, app: &Application, monitors: &gio::ListModel) {
    let mut active_monitors = Vec::new();
    for idx in 0..monitors.n_items() {
        if let Some(obj) = monitors.item(idx)
            && let Ok(monitor) = obj.downcast::<gdk::Monitor>()
        {
            active_monitors.push((idx, monitor));
        }
    }

    let mut st = state.borrow_mut();

    let mut removed_bars = Vec::new();
    let mut idx = 0;
    while idx < st.bars.len() {
        let still_present = active_monitors
            .iter()
            .any(|(_, mon)| *mon == st.bars[idx].0);
        if still_present {
            idx += 1;
        } else {
            let (_, bar) = st.bars.remove(idx);
            tracing::info!(output = %bar.output_name(), "closing bar for disconnected monitor");
            removed_bars.push(bar);
        }
    }

    // Leave the calendar and its backdrop intact on an unaffected output.
    // Never transfer private agenda contents onto a different display automatically.
    if !removed_bars.is_empty()
        && !st
            .calendar
            .open_monitor()
            .is_some_and(|host| st.bars.iter().any(|(monitor, _)| *monitor == host))
    {
        st.close_all_popups();
    }

    let config = st.effective_config();
    let clock_view = clock_view_from_config(&config.clock, Local::now());
    let visible = st.profiles.bar_visible();
    let ui_action_tx = st.ui_action_tx.clone();

    let mut newly_added_monitors = Vec::new();
    for (slot_idx, monitor) in active_monitors {
        if st.bars.iter().any(|(existing, _)| *existing == monitor) {
            continue;
        }

        let output_name = monitor_output_name(&monitor, slot_idx);
        tracing::info!(output = %output_name, "creating bar for monitor");
        let mut bar = BarWindow::new(app, &monitor, output_name, &config, ui_action_tx.clone());
        bar.set_project_colors(&st.project_colors);
        bar.previews = Rc::clone(&st.dock_menu.previews);
        bar.bind_calendar(&st.calendar.reminders);
        bar.update_compositor(&st.compositor, &st.desktop_index);
        bar.update_services(&st.services);
        bar.update_widgets(&st.widgets, None);
        bar.update_agents(st.agents.list());
        bar.update_clock(&clock_view);
        bar.set_recording(st.capture.recording());
        bar.sync_ember_focus(&st.profiles);
        bar.set_visible_bar(visible);
        st.bars.push((monitor.clone(), bar));
        newly_added_monitors.push((slot_idx, monitor));
    }

    st.sync_toasts();
    st.sync_metrics_active();
    drop(st);

    for bar in removed_bars {
        bar.window().destroy();
    }

    for (slot_idx, monitor) in newly_added_monitors {
        let weak_state = Rc::downgrade(state);
        monitor.connect_connector_notify(move |mon| {
            let Some(state) = weak_state.upgrade() else {
                return;
            };
            let new_name = monitor_output_name(mon, slot_idx);
            let mut st = state.borrow_mut();
            let DaemonState {
                bars,
                compositor,
                desktop_index,
                ..
            } = &mut *st;
            if let Some((_, bar)) = bars.iter_mut().find(|(existing, _)| existing == mon) {
                bar.set_output_name(new_name);
                bar.update_compositor(compositor, desktop_index);
            }
            st.sync_toasts();
        });
    }
}

fn monitor_output_name(monitor: &gdk::Monitor, fallback_index: u32) -> String {
    monitor
        .connector()
        .map(|s| s.to_string())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            monitor
                .description()
                .map(|s| s.to_string())
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| format!("monitor-{fallback_index}"))
}

fn reschedule_clock_tick(state: Rc<RefCell<DaemonState>>) {
    let now = Local::now();
    let expired = state.borrow_mut().widgets.expire_ai_usage(now.timestamp());
    if expired {
        DaemonState::show_widget_status(&state, "ai-usage");
    }
    let (prev_timer, delay) = {
        let mut st = state.borrow_mut();
        let prev_timer = st.clock_timer.take();
        let view = clock_view_from_config(&st.config_store.config().clock, now);
        for (_, bar) in &st.bars {
            bar.update_clock(&view);
        }
        // Also runs on resume. Reproject awake-time deadlines after wall-clock changes.
        st.control_center.refresh_time(&st.services);
        st.sync_focus_display();
        st.calendar.refresh_clock_tick();
        st.calendar.reminders.tick();
        st.calendar.reminders.calendar_tick();
        st.launcher.refresh_agents();
        st.extensions.tick();
        st.sync_extensions();

        let unix_secs = u64::try_from(now.timestamp()).unwrap_or(0);
        let subsec_millis = now.timestamp_subsec_millis();
        (prev_timer, next_minute_delay_secs(unix_secs, subsec_millis))
    };

    if let Some(source_id) = prev_timer {
        source_id.remove();
    }

    let state_for_timer = Rc::clone(&state);
    let source_id = glib::timeout_add_local_once(delay, move || {
        // Clear the slot before rescheduling so remove() is never called on an already-fired SourceId.
        state_for_timer.borrow_mut().clock_timer = None;
        reschedule_clock_tick(state_for_timer);
    });
    state.borrow_mut().clock_timer = Some(source_id);
}

async fn run_action_forwarder(
    client: UmbrielClient,
    action_rx: async_channel::Receiver<UmbrielAction>,
    shutdown: &mut watch::Receiver<bool>,
) {
    loop {
        if *shutdown.borrow_and_update() {
            break;
        }
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow_and_update() {
                    break;
                }
            }
            res = action_rx.recv() => {
                match res {
                    Ok(action) => {
                        if let Err(err) = client.send_action(action).await {
                            tracing::warn!(error = %err, "failed to send action to Umbriel");
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }
}

async fn run_signal_listener(
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: &mut watch::Receiver<bool>,
    signal_tx: async_channel::Sender<()>,
) {
    let mut sigterm = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        Ok(sig) => Some(sig),
        Err(err) => {
            tracing::warn!(error = %err, "failed to register SIGTERM signal handler");
            None
        }
    };
    let mut sigint = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
    {
        Ok(sig) => Some(sig),
        Err(err) => {
            tracing::warn!(error = %err, "failed to register SIGINT signal handler");
            None
        }
    };

    tokio::select! {
        biased;
        () = wait_for_shutdown(shutdown_rx) => return,
        () = recv_optional_signal(&mut sigterm) => {
            tracing::info!("received SIGTERM; shutting down rustid");
        }
        () = recv_optional_signal(&mut sigint) => {
            tracing::info!("received SIGINT; shutting down rustid");
        }
    }

    let _ = shutdown_tx.send(true);
    let _ = signal_tx.send(()).await;
}

async fn recv_optional_signal(signal: &mut Option<tokio::signal::unix::Signal>) {
    match signal.as_mut() {
        Some(sig) => {
            let _ = sig.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow_and_update() {
        return;
    }
    loop {
        if shutdown.changed().await.is_err() {
            return;
        }
        if *shutdown.borrow_and_update() {
            return;
        }
    }
}
