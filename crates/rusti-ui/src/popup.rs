//! Lazy-created GTK4 layer-shell popups (Control Center, Calendar), shared transparent
//! click-outside backdrop, DBusMenu tray popover host, and pure headless UI guards.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::access;
use chrono::{Datelike, Local};
use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, Calendar, DrawingArea,
    EventControllerKey, EventSequenceState, GestureClick, Image, Label, Orientation, Popover,
    PositionType, Revealer, RevealerTransitionType, Scale, Separator, cairo, gdk, glib, pango,
};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use rusti_services::{
    ChargeLimitState, PowerProfile, ServiceCommand, ServicesState, SessionAction, TrayMenuItem,
};

use crate::bar::UiAction;
use crate::model::{
    AudioSinkView, AudioStreamView, project_audio_panel, project_media_controls,
    project_power_profiles_panel,
};

/// Default time window during which a second click confirms a destructive session action.
pub const DEFAULT_CONFIRM_WINDOW: Duration = Duration::from_secs(4);
const MIN_CONFIRM_DELAY: Duration = Duration::from_millis(500);

const POPUP_GAP_PX: i32 = 10;
const CONTROL_CENTER_BOTTOM_PX: i32 = 28;
// The stack adds a one-pixel border on each side.
const CONTROL_CENTER_WIDTH_PX: i32 = 394;
const CALENDAR_WIDTH_PX: i32 = 284;
const TRAY_MENU_MIN_WIDTH_PX: i32 = 176;
const TOGGLE_ICON_SIZE: i32 = 16;
const CONTROL_ICON_SIZE: i32 = 16;
const SESSION_ICON_SIZE: i32 = 16;
const MAX_MENU_RENDER_DEPTH: usize = 4;

/// Result of clicking a guarded session action button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmOutcome {
    /// The action is armed. Fast repeat clicks leave the original deadline intact.
    Armed,
    /// Action is confirmed and safe to dispatch to `rusti-services`.
    Confirmed,
}

/// Pure two-click confirmation guard for destructive session actions (`Logout`, `Reboot`, `PowerOff`).
#[derive(Debug, Clone)]
pub struct ConfirmGuard {
    window: Duration,
    armed: Option<(SessionAction, Instant)>,
}

impl Default for ConfirmGuard {
    fn default() -> Self {
        Self::new(DEFAULT_CONFIRM_WINDOW)
    }
}

impl ConfirmGuard {
    /// Creates a new [`ConfirmGuard`] with the specified confirmation `window`.
    #[must_use]
    pub const fn new(window: Duration) -> Self {
        Self {
            window,
            armed: None,
        }
    }

    /// Returns the confirmation window duration.
    #[must_use]
    pub const fn window(&self) -> Duration {
        self.window
    }

    /// Returns `true` for destructive actions that require a confirming second click.
    #[must_use]
    pub const fn requires_confirmation(action: SessionAction) -> bool {
        matches!(
            action,
            SessionAction::Logout | SessionAction::Reboot | SessionAction::PowerOff
        )
    }

    /// Processes a user click on `action` using the monotonic clock.
    pub fn click(&mut self, action: SessionAction) -> ConfirmOutcome {
        self.click_at(action, Instant::now())
    }

    /// Deterministic version of [`Self::click`] taking an explicit `now` timestamp for tests.
    pub fn click_at(&mut self, action: SessionAction, now: Instant) -> ConfirmOutcome {
        if !Self::requires_confirmation(action) {
            self.armed = None;
            return ConfirmOutcome::Confirmed;
        }

        if let Some((armed_action, armed_at)) = self.armed
            && armed_action == action
        {
            let elapsed = now.saturating_duration_since(armed_at);
            if elapsed <= self.window {
                if elapsed < MIN_CONFIRM_DELAY {
                    return ConfirmOutcome::Armed;
                }
                self.armed = None;
                return ConfirmOutcome::Confirmed;
            }
        }

        self.armed = Some((action, now));
        ConfirmOutcome::Armed
    }

    /// Returns the currently armed [`SessionAction`] if one is active and not yet expired at `now`.
    #[must_use]
    pub fn armed_action_at(&self, now: Instant) -> Option<SessionAction> {
        let (action, armed_at) = self.armed?;
        if now.saturating_duration_since(armed_at) <= self.window {
            Some(action)
        } else {
            None
        }
    }

    /// Clears any expired armed entry at `now`, returning `true` if an armed action expired.
    pub fn prune_expired(&mut self, now: Instant) -> bool {
        if let Some((_, armed_at)) = self.armed
            && now.saturating_duration_since(armed_at) > self.window
        {
            self.armed = None;
            return true;
        }
        false
    }

    /// Immediately disarms any pending confirmation.
    pub fn disarm(&mut self) {
        self.armed = None;
    }
}

/// Re-entrant-safe guard preventing programmatic widget updates (such as updating a
/// `gtk4::Scale` from a `ServicesState` snapshot) from firing feedback loops back into
/// `ServiceCommand`, and deferring asynchronous external updates while the user is actively
/// dragging the slider so it never rubber-bands under the pointer.
#[derive(Debug, Clone, Default)]
pub struct SliderSyncGuard {
    depth: Rc<Cell<u32>>,
    dragging: Rc<Cell<bool>>,
    pending: Rc<Cell<Option<f64>>>,
}

struct SyncScope<'a> {
    depth: &'a Cell<u32>,
}

impl<'a> SyncScope<'a> {
    fn enter(depth: &'a Cell<u32>) -> Self {
        depth.set(depth.get().saturating_add(1));
        Self { depth }
    }
}

impl Drop for SyncScope<'_> {
    fn drop(&mut self) {
        self.depth.set(self.depth.get().saturating_sub(1));
    }
}

impl SliderSyncGuard {
    /// Creates an inactive [`SliderSyncGuard`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            depth: Rc::new(Cell::new(0)),
            dragging: Rc::new(Cell::new(false)),
            pending: Rc::new(Cell::new(None)),
        }
    }

    /// Returns `true` while a programmatic sync scope is active.
    #[must_use]
    pub fn is_syncing(&self) -> bool {
        self.depth.get() > 0
    }

    /// Returns `true` while the user is actively dragging the slider.
    #[must_use]
    pub fn is_dragging(&self) -> bool {
        self.dragging.get()
    }

    /// Returns the most recent external snapshot value deferred during an active drag, if any.
    #[must_use]
    pub fn pending_value(&self) -> Option<f64> {
        self.pending.get()
    }

    /// Marks the start of a user drag gesture, deferring external snapshot updates until release.
    pub fn begin_drag(&self) {
        self.dragging.set(true);
        self.pending.set(None);
    }

    /// Applies an external snapshot `value` immediately under the programmatic guard when idle,
    /// or stashes it as the latest pending value while a user drag is in progress.
    ///
    /// Returns `true` if `apply` was invoked immediately, or `false` if deferred until drag end.
    pub fn apply_external_value(&self, value: f64, apply: impl FnOnce(f64)) -> bool {
        if self.dragging.get() {
            self.pending.set(Some(value));
            return false;
        }
        self.pending.set(None);
        self.run_programmatic(|| apply(value));
        true
    }

    /// Marks the end of a user drag gesture and flushes the latest deferred snapshot value (if any)
    /// under the programmatic guard so flushing never emits a feedback command.
    ///
    /// Idempotent when called multiple times.
    pub fn end_drag(&self, apply: impl FnOnce(f64)) -> Option<f64> {
        self.dragging.set(false);
        let deferred = self.pending.take();
        if let Some(value) = deferred {
            self.run_programmatic(|| apply(value));
        }
        deferred
    }

    /// Synchronizes drag state from `GtkRange`'s `"dragging"` CSS class transitions:
    /// - `false -> true`: starts drag (`begin_drag`)
    /// - `true -> true`: no-op (preserves any deferred snapshot value)
    /// - `true -> false`: ends drag and flushes the latest deferred snapshot under the guard
    /// - `false -> false`: no-op
    pub fn sync_dragging_class(
        &self,
        has_dragging_class: bool,
        apply: impl FnOnce(f64),
    ) -> Option<f64> {
        if has_dragging_class && !self.is_dragging() {
            self.begin_drag();
            None
        } else if !has_dragging_class && self.is_dragging() {
            self.end_drag(apply)
        } else {
            None
        }
    }

    /// Clears drag and deferred state without flushing (used when hiding or disabling a slider).
    pub fn cancel_drag(&self) {
        self.dragging.set(false);
        self.pending.set(None);
    }

    /// Executes `f` with the sync guard active, restoring it cleanly on return or unwind.
    pub fn run_programmatic<R>(&self, f: impl FnOnce() -> R) -> R {
        let _scope = SyncScope::enter(&self.depth);
        f()
    }

    /// Executes `f` only when no programmatic sync scope is active.
    ///
    /// Returns `true` if `f` ran (genuine user interaction), or `false` if suppressed.
    pub fn on_user_change(&self, f: impl FnOnce()) -> bool {
        if self.is_syncing() {
            return false;
        }
        f();
        true
    }
}

/// Tracks the last local calendar `(year, month, day)` synced to the calendar widget so
/// periodic 60-second clock ticks do not snap a user browsing another month back to today,
/// while midnight rollovers or wake-from-sleep date changes still advance the calendar.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CalendarDateSync {
    last_rendered_date: Option<(i32, u32, u32)>,
}

impl CalendarDateSync {
    /// Creates an empty [`CalendarDateSync`] with no rendered date recorded yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last_rendered_date: None,
        }
    }

    /// Returns the last `(year, month, day)` synced to the calendar widget, if any.
    #[must_use]
    pub const fn last_rendered_date(&self) -> Option<(i32, u32, u32)> {
        self.last_rendered_date
    }

    /// Evaluates a periodic minute-boundary clock tick for `today = (year, month, day)`.
    ///
    /// Returns `true` if the local date rolled over (or was never synced yet), indicating the
    /// caller should select `today` in `gtk4::Calendar`; returns `false` on same-day ticks.
    pub fn on_clock_tick(&mut self, today: (i32, u32, u32)) -> bool {
        if self.last_rendered_date == Some(today) {
            return false;
        }
        self.last_rendered_date = Some(today);
        true
    }

    /// Records `today` when explicitly resetting the calendar on open or `"Today"` click.
    pub fn reset_to_today(&mut self, today: (i32, u32, u32)) {
        self.last_rendered_date = Some(today);
    }
}

/// Strips GTK/DBusMenu `_` mnemonic markers from `raw` (`__` -> literal `_`, single `_` removed).
#[must_use]
pub fn strip_dbusmenu_mnemonic(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '_' {
            if chars.peek() == Some(&'_') {
                let _ = chars.next();
                out.push('_');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

struct FadingPopup {
    panel: ApplicationWindow,
    backdrop: Option<ApplicationWindow>,
}

impl FadingPopup {
    fn destroy(self) {
        self.panel.destroy();
        if let Some(backdrop) = self.backdrop {
            backdrop.destroy();
        }
    }
}

struct BackdropInner {
    app: Application,
    window: Option<ApplicationWindow>,
    closing: Option<(FadingPopup, glib::SourceId)>,
    dismiss_callbacks: Vec<Rc<dyn Fn()>>,
    dock: glib::WeakRef<ApplicationWindow>,
}

/// Shared lazy-created transparent full-output overlay backdrop (`namespace = "rusti-popup-backdrop"`).
///
/// Always presented BEFORE the active popup so the popup maps on top; clicking anywhere
/// outside the popup hits the backdrop and closes the active popup.
#[derive(Clone)]
pub struct PopupBackdrop {
    inner: Rc<RefCell<BackdropInner>>,
}

impl PopupBackdrop {
    /// Creates a new lazy [`PopupBackdrop`] without creating any GTK window until first use.
    #[must_use]
    pub fn new(app: &Application) -> Self {
        Self {
            inner: Rc::new(RefCell::new(BackdropInner {
                app: app.clone(),
                window: None,
                closing: None,
                dismiss_callbacks: Vec::new(),
                dock: glib::WeakRef::new(),
            })),
        }
    }

    /// Registers a closure invoked whenever the user clicks the transparent backdrop.
    pub fn register_dismiss(&self, callback: Rc<dyn Fn()>) {
        self.inner.borrow_mut().dismiss_callbacks.push(callback);
    }

    pub(crate) fn link_dock(&self, bar: &ApplicationWindow) {
        self.inner.borrow().dock.set(Some(bar));
    }

    /// Lazily creates (if needed) and presents the transparent backdrop on `monitor`.
    pub fn show(&self, monitor: Option<&gdk::Monitor>) {
        self.finish_exit();
        let window = {
            let mut inner = self.inner.borrow_mut();
            inner.dock.set(None);
            if inner.window.is_none() {
                let win = build_backdrop_window(&inner.app, Rc::clone(&self.inner));
                inner.window = Some(win);
            }
            inner.window.clone()
        };

        if let Some(win) = window {
            if let Some(mon) = monitor
                && win.is_layer_window()
                && !win.is_visible()
            {
                win.set_monitor(Some(mon));
            }
            win.present();
        }
    }

    /// Drop the entire backdrop on hide. GTK 4.24 cannot reuse its unfinished
    /// transparent frame, and keeping an unrealized window alive lets a pending
    /// pointer/tooltip query run against a missing native surface.
    pub fn hide(&self) {
        let window = self.inner.borrow_mut().window.take();
        if let Some(win) = window {
            win.destroy();
        }
    }

    // Drop logical state immediately. Wayland applies an empty input region
    // only on commit. Unmapping the backdrop before that commit can expose
    // an invisible click target during the very first frame of the fade.
    pub(crate) fn dismiss(&self, win: ApplicationWindow) {
        self.finish_exit();
        let ms = crate::motion::exit_duration();
        // The calm dock has already returned to its compact position.
        // Do not leave a full-screen click shield over the restored icons
        // while their glyphs fade in. Only the dock has a remaining fade.
        let instant_return = win.has_css_class("ember-attached") && crate::motion::calm();
        if instant_return || ms == 0 || !win.is_mapped() || !win.is_layer_window() {
            win.destroy();
            self.hide();
            return;
        }
        let backdrop = self.inner.borrow_mut().window.take();
        win.set_keyboard_mode(KeyboardMode::None);
        GtkWindowExt::set_focus(&win, gtk4::Widget::NONE);
        win.set_focusable(false);
        win.set_can_target(false);
        if let Some(surface) = win.surface() {
            surface.set_input_region(Some(&cairo::Region::create()));
            surface.connect_layout(|surf, _width, _height| {
                surf.set_input_region(Some(&cairo::Region::create()));
            });
            let state = Rc::downgrade(&self.inner);
            let panel = win.downgrade();
            surface.frame_clock().connect_after_paint(move |_| {
                let (Some(inner), Some(panel)) = (state.upgrade(), panel.upgrade()) else {
                    return;
                };
                let backdrop = inner
                    .borrow_mut()
                    .closing
                    .as_mut()
                    .filter(|(exit, _)| exit.panel == panel)
                    .and_then(|(exit, _)| exit.backdrop.take());
                if let Some(backdrop) = backdrop {
                    backdrop.destroy();
                }
            });
            surface.queue_render();
        }
        win.add_css_class("leaving");
        let weak = Rc::downgrade(&self.inner);
        let timer = glib::timeout_add_local_once(Duration::from_millis(ms.into()), move || {
            let pending = weak
                .upgrade()
                .and_then(|inner| inner.borrow_mut().closing.take());
            if let Some((window, _)) = pending {
                window.destroy();
            }
        });
        self.inner.borrow_mut().closing = Some((
            FadingPopup {
                panel: win,
                backdrop,
            },
            timer,
        ));
    }

    pub(crate) fn finish_exit(&self) {
        let pending = self.inner.borrow_mut().closing.take();
        if let Some((window, timer)) = pending {
            timer.remove();
            window.destroy();
        }
    }

    /// Destroys the lazily created backdrop window on daemon shutdown.
    pub fn shutdown(&self) {
        self.finish_exit();
        let window = {
            let mut inner = self.inner.borrow_mut();
            inner.dismiss_callbacks.clear();
            inner.window.take()
        };
        if let Some(win) = window {
            win.destroy();
        }
    }
}

fn build_backdrop_window(
    app: &Application,
    inner: Rc<RefCell<BackdropInner>>,
) -> ApplicationWindow {
    let window = ApplicationWindow::builder()
        .application(app)
        .decorated(false)
        .build();
    window.add_css_class("rusti-popup-backdrop");

    if gtk4_layer_shell::is_supported() {
        window.init_layer_shell();
        window.set_namespace(Some("rusti-popup-backdrop"));
        window.set_layer(Layer::Overlay);
        window.set_keyboard_mode(KeyboardMode::None);
        window.set_exclusive_zone(-1);
        window.set_anchor(Edge::Top, true);
        window.set_anchor(Edge::Bottom, true);
        window.set_anchor(Edge::Left, true);
        window.set_anchor(Edge::Right, true);
    }

    // GTK4/Cairo skips attaching a wl_buffer for an empty transparent window, which leaves
    // the layer surface unmapped in wlroots. An expanding DrawingArea that explicitly clears
    // its Cairo context guarantees a valid transparent buffer commit across the full output.
    let surface = DrawingArea::new();
    surface.set_hexpand(true);
    surface.set_vexpand(true);
    surface.set_draw_func(|_area, cr, _width, _height| {
        cr.set_operator(cairo::Operator::Clear);
        let _ = cr.paint();
    });
    window.set_child(Some(&surface));

    let click = GestureClick::new();
    click.set_button(0);
    // A close request and an outside click have identical semantics. Defer
    // disposal until signal dispatch finishes; a stale callback must not close
    // a newly presented popup. Both captures are weak to avoid a window cycle.
    let state = Rc::downgrade(&inner);
    let source = window.downgrade();
    let dismiss = Rc::new(move |next: Option<Button>| {
        let state = state.clone();
        let source = source.clone();
        glib::idle_add_local_once(move || {
            let (Some(inner), Some(win)) = (state.upgrade(), source.upgrade()) else {
                return;
            };
            if inner.borrow().window.as_ref() != Some(&win) {
                return;
            }
            let callbacks = inner.borrow().dismiss_callbacks.clone();
            for cb in callbacks {
                cb();
            }
            // A fading popup has already detached its own backdrop.
            if inner.borrow().window.as_ref() == Some(&win) {
                PopupBackdrop { inner }.hide();
            }
            if let Some(target) = next.filter(|b| b.is_mapped() && b.is_sensitive()) {
                target.emit_clicked();
            }
        });
    });
    let on_click = dismiss.clone();
    let state = Rc::downgrade(&inner);
    click.connect_pressed(move |gesture, _, x, y| {
        gesture.set_state(EventSequenceState::Claimed);
        // Only switch between visible menu openers. Never punch a hole in
        // the overlay, replay a click to a client, launch an app or skip a track.
        let next = if gesture.current_button() == 1 {
            state
                .upgrade()
                .and_then(|s| s.borrow().dock.upgrade())
                .and_then(|bar| crate::bar::ember::neighbor_at(&bar, x, y))
        } else {
            None
        };
        on_click(next);
    });
    window.add_controller(click);

    window.connect_close_request(move |_| {
        dismiss(None);
        glib::Propagation::Stop
    });

    window
}

struct StreamRowWidgets {
    container: GtkBox,
    title_label: Label,
    subtitle_label: Label,
    value_label: Label,
    mute_btn: Button,
    mute_icon: Image,
    scale: Scale,
    sync_guard: SliderSyncGuard,
    last_sent_volume: Rc<Cell<Option<u16>>>,
    muted_state: Rc<Cell<bool>>,
}

pub(crate) mod cover;
pub(crate) mod pages;
pub(crate) mod tiles;

struct ControlCenterWidgets {
    tiles: tiles::Tiles,
    time: Label,
    date: Label,
    window: ApplicationWindow,
    stack: gtk4::Stack,
    controls: gtk4::ScrolledWindow,
    displays: Rc<crate::displays::Displays>,
    history_count: Label,
    profile_summary: Label,
    display_summary: Label,
    cpu_summary: Label,
    battery_icon: Image,
    laptop_mode: Label,
    battery_level: Label,
    power_empty: Label,
    audio_empty: Label,
    mic_label: Label,
    picker: Rc<crate::connectivity::Picker>,
    networks: Button,
    devices: Button,
    wifi_tile: GtkBox,
    bt_tile: GtkBox,
    history: crate::notifications::History,
    recent_apps: crate::settings::RecentApps,
    history_button: Button,
    monitor_link: Button,
    settings_link: Button,
    displays_link: Button,
    session_link: Button,
    focus_btn: Button,
    focus_sub: Label,
    privacy_warning: Label,
    dnd_btn: Button,
    dnd_sub: Label,
    audio_sync_guard: SliderSyncGuard,
    brightness_sync_guard: SliderSyncGuard,
    wifi_btn: Button,
    wifi_icon: Image,
    wifi_sub: Label,
    wifi_enabled_state: Rc<Cell<bool>>,
    bt_btn: Button,
    bt_icon: Image,
    bt_sub: Label,
    bt_powered_state: Rc<Cell<bool>>,
    caffeine_btn: Button,
    caffeine_sub: Label,
    lid_awake_btn: Button,
    lid_awake_sub: Label,
    audio_value_label: Label,
    audio_mute_btn: Button,
    audio_mute_icon: Image,
    mic_mute_btn: Button,
    mic_mute_icon: Image,
    audio_scale: Scale,
    last_sent_volume: Rc<Cell<Option<u16>>>,
    audio_muted_state: Rc<Cell<bool>>,
    sink_toggle_btn: Button,
    sink_icon: Image,
    sink_toggle_label: Label,
    sink_chevron: Image,
    sink_revealer: Revealer,
    sink_list_box: GtkBox,
    last_sinks: Vec<AudioSinkView>,
    streams_section: GtkBox,
    streams_list_box: GtkBox,
    stream_rows: HashMap<u32, StreamRowWidgets>,
    last_stream_order: Vec<u32>,
    brightness_section: GtkBox,
    brightness_value_label: Label,
    brightness_scale: Scale,
    last_sent_brightness: Rc<Cell<Option<u8>>>,
    power_profile_section: GtkBox,
    power_profile_buttons: [(PowerProfile, Button); 3],
    power_profile_note: Label,
    power_profile_active: Rc<Cell<Option<PowerProfile>>>,
    laptop_section: GtkBox,
    laptop_summary_label: Label,
    laptop_time_label: Label,
    laptop_power_label: Label,
    laptop_docking_label: Label,
    laptop_charge_label: Label,
    laptop_charge_presets_box: GtkBox,
    last_charge_presets: Option<ChargeLimitState>,
    media_section: GtkBox,
    cover: Rc<cover::Cover>,
    media_title: Label,
    media_artist: Label,
    media_prev_btn: Button,
    media_play_btn: Button,
    media_play_icon: Image,
    media_next_btn: Button,
    logout_btn: Button,
    reboot_btn: Button,
    poweroff_btn: Button,
    confirm_banner: Label,
}

struct ControlCenterInner {
    panel: rusti_core::panel::Panel,
    overview: (bool, bool),
    runtime: tokio::runtime::Handle,
    app: Application,
    backdrop: PopupBackdrop,
    action_tx: async_channel::Sender<UiAction>,
    bar_width: u32,
    open: bool,
    confirm_guard: ConfirmGuard,
    confirm_timer: Option<glib::SourceId>,
    last_outputs: Vec<rusti_umbriel::Output>,
    cpu: Option<u8>,
    widgets: Option<ControlCenterWidgets>,
}

struct PopupHidePlan {
    confirm_timer: Option<glib::SourceId>,
    window: Option<ApplicationWindow>,
    backdrop: Option<PopupBackdrop>,
}

impl PopupHidePlan {
    fn execute(self) {
        if let Some(source_id) = self.confirm_timer {
            source_id.remove();
        }
        match (self.backdrop, self.window) {
            (Some(backdrop), Some(win)) => backdrop.dismiss(win),
            (Some(backdrop), None) => backdrop.hide(),
            (None, Some(win)) => win.destroy(),
            (None, None) => {}
        }
    }
}

fn hide_control_center_inner(inner: &Rc<RefCell<ControlCenterInner>>) {
    let plan = inner.borrow_mut().prepare_hide();
    plan.execute();
}

fn cancel_slider_drags(widgets: &ControlCenterWidgets) {
    widgets.audio_sync_guard.cancel_drag();
    widgets.brightness_sync_guard.cancel_drag();
    for row in widgets.stream_rows.values() {
        row.sync_guard.cancel_drag();
    }
}

impl ControlCenterInner {
    fn prepare_hide(&mut self) -> PopupHidePlan {
        let confirm_timer = self.confirm_timer.take();
        self.confirm_guard.disarm();
        self.sync_confirm_ui();
        // A hidden layer window can retain a pending frame and keyboard focus
        // on a disposed password entry. Rebuild the popup on its next map.
        let window = self.widgets.take().map(|widgets| {
            widgets.displays.close();
            cancel_slider_drags(&widgets);
            widgets.window
        });
        let backdrop = if std::mem::replace(&mut self.open, false) {
            Some(self.backdrop.clone())
        } else {
            None
        };
        PopupHidePlan {
            confirm_timer,
            window,
            backdrop,
        }
    }

    fn take_confirm_timer(&mut self) -> Option<glib::SourceId> {
        self.confirm_timer.take()
    }

    fn sync_confirm_ui(&self) {
        let Some(widgets) = &self.widgets else {
            return;
        };
        let armed = self.confirm_guard.armed_action_at(Instant::now());
        for (button, action) in [
            (&widgets.logout_btn, SessionAction::Logout),
            (&widgets.reboot_btn, SessionAction::Reboot),
            (&widgets.poweroff_btn, SessionAction::PowerOff),
        ] {
            let confirming = armed == Some(action);
            if confirming != button.has_css_class("confirm-armed") {
                let name = button.tooltip_text().unwrap_or_default();
                if confirming {
                    let prompt = format!("Activate {name} again to confirm");
                    access::label(button, &prompt);
                    button.announce(&prompt, gtk4::AccessibleAnnouncementPriority::High);
                } else {
                    access::label(button, &name);
                }
            }
            set_css_class_active(button, "confirm-armed", confirming);
        }
        let prompt = match armed {
            Some(SessionAction::Logout) => "Activate Log Out again to confirm",
            Some(SessionAction::Reboot) => "Activate Restart again to confirm",
            Some(SessionAction::PowerOff) => "Activate Power Off again to confirm",
            _ => "",
        };
        widgets.confirm_banner.set_text(prompt);
        widgets.confirm_banner.set_visible(!prompt.is_empty());
    }

    fn sync_cpu(&self) {
        if let Some(w) = &self.widgets {
            w.cpu_summary.set_text(
                &self
                    .cpu
                    .map(|p| format!("{}% CPU", p.min(100)))
                    .unwrap_or_default(),
            );
        }
    }

    fn apply_services(&mut self, state: &ServicesState, max_volume_percent: u16) {
        let Some(widgets) = self.widgets.as_mut() else {
            return;
        };

        let n = &state.notifications;
        widgets.recent_apps.update(n);
        widgets.dnd_btn.set_sensitive(n.available);
        widgets.sync_timers(state);
        widgets.dnd_btn.set_tooltip_text(Some(if !n.available {
            "Do Not Disturb unavailable"
        } else if n.automatic_dnd {
            "Do Not Disturb: automatic · Right-click for duration"
        } else if n.dnd {
            "Do Not Disturb: on · Right-click for duration"
        } else {
            "Do Not Disturb: off · Right-click for duration"
        }));
        widgets.history_button.set_sensitive(n.available);
        widgets.history_count.set_text(&if !n.available {
            "Unavailable".to_owned()
        } else if n.unread > 0 {
            format!("{} unread", n.unread)
        } else {
            format!("{} saved", crate::notifications::history(n).count())
        });
        if widgets.stack.visible_child_name().as_deref() == Some("history") {
            widgets.history.sync(n, &self.action_tx);
        }

        // Wi-Fi quick toggle
        widgets.wifi_enabled_state.set(state.network.wifi_enabled);
        widgets.wifi_btn.set_sensitive(state.network.available);
        widgets
            .networks
            .set_sensitive(state.network.available && state.network.wifi_enabled);
        widgets
            .devices
            .set_sensitive(state.bluetooth.as_ref().is_some_and(|b| b.powered));
        let wifi_active = state.network.available && state.network.wifi_enabled;
        set_css_class_active(&widgets.wifi_tile, "active", wifi_active);
        access::pressed(&widgets.wifi_btn, wifi_active);
        set_css_class_active(&widgets.wifi_btn, "active", wifi_active);
        if !state.network.available {
            widgets
                .wifi_icon
                .set_icon_name(Some("network-offline-symbolic"));
            widgets.wifi_sub.set_text("Unavailable");
            widgets
                .wifi_btn
                .set_tooltip_text(Some("NetworkManager unavailable"));
        } else if state.network.wifi_enabled {
            widgets
                .wifi_icon
                .set_icon_name(Some("network-wireless-symbolic"));
            let sub = state
                .network
                .ssid
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("On");
            widgets.wifi_sub.set_text(sub);
            widgets
                .wifi_btn
                .set_tooltip_text(Some(&format!("Wi-Fi: {sub}")));
        } else {
            widgets
                .wifi_icon
                .set_icon_name(Some("network-wireless-disabled-symbolic"));
            widgets.wifi_sub.set_text("Off");
            widgets.wifi_btn.set_tooltip_text(Some("Wi-Fi: Off"));
        }

        // Bluetooth quick toggle (hidden if no adapter present)
        match &state.bluetooth {
            Some(bt) => {
                widgets.bt_btn.set_visible(true);
                widgets.bt_powered_state.set(bt.powered);
                set_css_class_active(&widgets.bt_tile, "active", bt.powered);
                access::pressed(&widgets.bt_btn, bt.powered);
                set_css_class_active(&widgets.bt_btn, "active", bt.powered);
                let icon = if !bt.powered {
                    "bluetooth-disabled-symbolic"
                } else if !bt.connected_devices.is_empty() {
                    "bluetooth-active-symbolic"
                } else {
                    "bluetooth-symbolic"
                };
                widgets.bt_icon.set_icon_name(Some(icon));
                let (sub, details) = if !bt.powered {
                    ("Off".to_owned(), "Off".to_owned())
                } else if bt.connected_devices.is_empty() {
                    ("On".to_owned(), "On".to_owned())
                } else {
                    (
                        crate::model::bluetooth_toggle_label(&bt.connected_devices),
                        crate::model::format_bluetooth_devices_summary(&bt.connected_devices),
                    )
                };
                widgets.bt_sub.set_text(&sub);
                widgets
                    .bt_btn
                    .set_tooltip_text(Some(&format!("Bluetooth: {details}")));
            }
            None => {
                widgets.bt_btn.set_visible(false);
                widgets.bt_powered_state.set(false);
            }
        }

        // Reflect the held locks, including changes made outside the popup.
        let locks = state.inhibitors;
        widgets
            .caffeine_btn
            .set_tooltip_text(Some(if locks.caffeine_profile_only {
                "An app profile is preventing idle sleep. Right-click to set a timer."
            } else {
                "Prevent idle sleep. Right-click to set a timer."
            }));
        sync_toggle(
            &widgets.lid_awake_btn,
            &widgets.lid_awake_sub,
            locks.lid_awake,
            None,
            None,
        );

        // Audio slider, mute controls, output sink selector, and per-app stream mixer
        let upper_vol = f64::from(max_volume_percent.max(1));
        widgets.audio_sync_guard.run_programmatic(|| {
            if (widgets.audio_scale.adjustment().upper() - upper_vol).abs() > f64::EPSILON {
                widgets.audio_scale.set_range(0.0, upper_vol);
            }
        });
        let audio_panel = project_audio_panel(state.audio.as_ref(), max_volume_percent);
        widgets.tiles.sync_audio(state, audio_panel.has_output);
        widgets
            .audio_empty
            .set_visible(audio_panel.sinks.is_empty() && audio_panel.streams.is_empty());
        let mic = state.audio.as_ref().and_then(|audio| audio.mic_muted);
        widgets.mic_label.set_text(match mic {
            None => "Microphone unavailable",
            Some(true) => "Microphone muted",
            Some(false) => "Microphone unmuted",
        });
        access::pressed(&widgets.mic_mute_btn, mic == Some(true));
        access::pressed(
            &widgets.audio_mute_btn,
            audio_panel.has_output && state.audio.as_ref().is_some_and(|a| a.muted),
        );
        widgets.mic_mute_btn.set_sensitive(mic.is_some());
        widgets
            .mic_mute_icon
            .set_icon_name(Some(if mic == Some(false) {
                "audio-input-microphone-symbolic"
            } else {
                "microphone-sensitivity-muted-symbolic"
            }));
        set_css_class_active(&widgets.mic_mute_btn, "muted", mic == Some(true));
        widgets.mic_mute_btn.set_tooltip_text(Some(match mic {
            Some(true) => "Unmute microphone",
            Some(false) => "Mute microphone",
            None => "Microphone unavailable",
        }));
        match &state.audio {
            Some(audio) => {
                if audio_panel.has_output {
                    widgets.audio_scale.set_sensitive(true);
                    widgets.audio_mute_btn.set_sensitive(true);
                    widgets.audio_muted_state.set(audio.muted);

                    let clamped = f64::from(audio.volume_percent).clamp(0.0, upper_vol);
                    let applied_immediately =
                        widgets
                            .audio_sync_guard
                            .apply_external_value(clamped, |val| {
                                widgets.audio_scale.set_value(val);
                                widgets.last_sent_volume.set(Some(val.round() as u16));
                            });

                    if audio.muted {
                        widgets.audio_value_label.set_text("Muted");
                        widgets
                            .audio_mute_icon
                            .set_icon_name(Some("audio-volume-muted-symbolic"));
                    } else {
                        if applied_immediately {
                            widgets
                                .audio_value_label
                                .set_text(&format!("{}%", audio.volume_percent));
                        } else if widgets.audio_value_label.text() == "Muted" {
                            let pct =
                                widgets.audio_scale.value().round().clamp(0.0, upper_vol) as u16;
                            widgets.audio_value_label.set_text(&format!("{pct}%"));
                        }
                        let icon = if audio.volume_percent == 0 {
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
                        widgets.audio_mute_icon.set_icon_name(Some(icon));
                    }
                    set_css_class_active(&widgets.audio_mute_btn, "muted", audio.muted);
                    widgets
                        .audio_mute_btn
                        .set_tooltip_text(Some(if audio.muted {
                            "Unmute audio output"
                        } else {
                            "Mute audio output"
                        }));
                } else {
                    widgets.audio_sync_guard.cancel_drag();
                    widgets.audio_muted_state.set(true);
                    widgets.audio_sync_guard.run_programmatic(|| {
                        widgets.audio_scale.set_sensitive(false);
                        widgets.audio_scale.set_value(0.0);
                        widgets.last_sent_volume.set(None);
                    });
                    widgets.audio_mute_btn.set_sensitive(false);
                    set_css_class_active(&widgets.audio_mute_btn, "muted", true);
                    widgets.audio_value_label.set_text("No output");
                    widgets
                        .audio_mute_icon
                        .set_icon_name(Some("audio-volume-muted-symbolic"));
                    widgets
                        .audio_mute_btn
                        .set_tooltip_text(Some("No audio output device connected"));
                }

                if audio_panel.sinks.is_empty() {
                    widgets.sink_toggle_btn.set_visible(false);
                    widgets.sink_revealer.set_reveal_child(false);
                    widgets.sink_chevron.set_icon_name(Some("pan-end-symbolic"));
                    if !widgets.last_sinks.is_empty() {
                        rebuild_sink_list(&widgets.sink_list_box, &[], &self.action_tx);
                        widgets.last_sinks.clear();
                    }
                } else {
                    widgets.sink_toggle_btn.set_visible(true);
                    widgets
                        .sink_icon
                        .set_icon_name(Some(audio_panel.active_sink_icon));
                    widgets
                        .sink_toggle_label
                        .set_text(&audio_panel.active_sink_label);
                    access::label(
                        &widgets.sink_toggle_btn,
                        &format!("Output device · {}", audio_panel.active_sink_label),
                    );
                    widgets.sink_toggle_btn.set_tooltip_text(Some(&format!(
                        "Active output: {}",
                        audio_panel.active_sink_label
                    )));

                    if widgets.last_sinks != audio_panel.sinks {
                        rebuild_sink_list(
                            &widgets.sink_list_box,
                            &audio_panel.sinks,
                            &self.action_tx,
                        );
                        widgets.last_sinks = audio_panel.sinks;
                    }
                }

                sync_stream_rows(
                    &widgets.streams_section,
                    &widgets.streams_list_box,
                    &mut widgets.stream_rows,
                    &mut widgets.last_stream_order,
                    &audio_panel.streams,
                    upper_vol,
                    &self.action_tx,
                );
            }
            None => {
                widgets.audio_sync_guard.cancel_drag();
                widgets.audio_sync_guard.run_programmatic(|| {
                    widgets.audio_scale.set_sensitive(false);
                    widgets.audio_scale.set_value(0.0);
                    widgets.last_sent_volume.set(None);
                });
                widgets.audio_mute_btn.set_sensitive(false);
                widgets.audio_value_label.set_text("Unavailable");
                widgets
                    .audio_mute_icon
                    .set_icon_name(Some("audio-volume-muted-symbolic"));
                widgets.sink_toggle_btn.set_visible(false);
                widgets.sink_revealer.set_reveal_child(false);
                widgets.sink_chevron.set_icon_name(Some("pan-end-symbolic"));
                if !widgets.last_sinks.is_empty() {
                    rebuild_sink_list(&widgets.sink_list_box, &[], &self.action_tx);
                    widgets.last_sinks.clear();
                }
                sync_stream_rows(
                    &widgets.streams_section,
                    &widgets.streams_list_box,
                    &mut widgets.stream_rows,
                    &mut widgets.last_stream_order,
                    &[],
                    upper_vol,
                    &self.action_tx,
                );
            }
        }

        // Brightness section (hidden if no backlight hardware)
        match &state.backlight {
            Some(bl) => {
                let pct = bl.percent.clamp(1, 100);
                widgets.brightness_section.set_visible(true);
                let applied_immediately =
                    widgets
                        .brightness_sync_guard
                        .apply_external_value(f64::from(pct), |val| {
                            widgets.brightness_scale.set_value(val);
                            widgets.last_sent_brightness.set(Some(val.round() as u8));
                        });
                if applied_immediately {
                    widgets.brightness_value_label.set_text(&format!("{pct}%"));
                }
            }
            None => {
                widgets.brightness_sync_guard.cancel_drag();
                widgets.brightness_section.set_visible(false);
                widgets.last_sent_brightness.set(None);
            }
        }

        // Power profile section (hidden when power-profiles-daemon / tuned-ppd is absent)
        let power_view = project_power_profiles_panel(state.power_profiles.as_ref());
        widgets
            .power_profile_section
            .set_visible(power_view.visible);
        widgets.power_profile_active.set(power_view.active);
        widgets.profile_summary.set_text(
            power_view
                .active
                .map_or("Battery", PowerProfile::full_label),
        );
        if power_view.visible {
            for ((profile, btn), btn_view) in widgets
                .power_profile_buttons
                .iter()
                .zip(power_view.buttons.iter())
            {
                debug_assert_eq!(*profile, btn_view.profile);
                btn.set_sensitive(btn_view.supported);
                access::pressed(btn, btn_view.active);
                set_css_class_active(btn, "active", btn_view.active);
                btn.set_tooltip_text(Some(&btn_view.tooltip));
            }
            if let Some(note) = &power_view.degraded_note {
                widgets.power_profile_note.set_text(note);
                widgets.power_profile_note.set_visible(true);
            } else {
                widgets.power_profile_note.set_visible(false);
            }
        } else {
            widgets.power_profile_note.set_visible(false);
        }

        // MPRIS media controls (hidden if no active player; unsupported actions disabled)
        let media_view = project_media_controls(state.media.as_ref());
        widgets
            .cover
            .update(state.media.as_ref().filter(|_| media_view.visible));
        widgets.media_section.set_visible(media_view.visible);
        if media_view.visible {
            widgets.media_title.set_text(&media_view.title);
            widgets
                .media_title
                .set_tooltip_text(Some(&media_view.title));

            match &media_view.artist {
                Some(artist) => {
                    widgets.media_artist.set_visible(true);
                    widgets.media_artist.set_text(artist);
                    widgets.media_artist.set_tooltip_text(Some(artist));
                }
                None => {
                    widgets.media_artist.set_visible(false);
                }
            }

            widgets
                .media_prev_btn
                .set_sensitive(media_view.can_previous);
            widgets
                .media_prev_btn
                .set_tooltip_text(Some(media_view.prev_tooltip));
            widgets
                .media_play_btn
                .set_sensitive(media_view.can_play_pause);
            widgets
                .media_play_btn
                .set_tooltip_text(Some(media_view.play_tooltip));
            widgets.media_next_btn.set_sensitive(media_view.can_next);
            widgets
                .media_next_btn
                .set_tooltip_text(Some(media_view.next_tooltip));
            widgets
                .media_play_icon
                .set_icon_name(Some(media_view.play_icon));
        }

        self.apply_laptop_controls(state);
    }

    fn apply_laptop_controls(&mut self, state: &ServicesState) {
        let Some(widgets) = &mut self.widgets else {
            return;
        };
        let view = crate::model::project_laptop_controls(state, &self.last_outputs);
        use crate::model::DockingProfile;
        widgets
            .display_summary
            .set_text(match view.docking_profile {
                DockingProfile::Mobile => "Built-in",
                DockingProfile::Docked { .. } => "Docked",
                DockingProfile::Clamshell { .. } => "Clamshell",
                DockingProfile::ExternalOnly { .. } => "External",
                DockingProfile::Unavailable => "",
            });
        widgets.battery_icon.set_visible(state.battery.is_some());
        widgets.battery_level.set_visible(state.battery.is_some());
        if let Some(bat) = state.battery {
            widgets
                .battery_icon
                .set_icon_name(Some(&crate::model::battery_icon(bat)));
        }
        widgets
            .battery_icon
            .set_tooltip_text(view.battery_summary.as_deref());
        widgets.battery_level.set_text(
            &state
                .battery
                .as_ref()
                .map(|b| format!("{}%", b.percent))
                .unwrap_or_default(),
        );
        widgets
            .power_empty
            .set_visible(!view.visible && !widgets.power_profile_section.is_visible());
        widgets.laptop_docking_label.set_text(&view.docking_label);
        widgets.laptop_section.set_visible(view.visible);
        if !view.visible {
            return;
        }
        widgets
            .laptop_summary_label
            .set_text(view.battery_summary.as_deref().unwrap_or("Hardware"));
        if let Some(time_text) = &view.time_estimate {
            widgets.laptop_time_label.set_visible(true);
            widgets.laptop_time_label.set_text(time_text);
            widgets.laptop_time_label.set_tooltip_text(Some(time_text));
        } else {
            widgets.laptop_time_label.set_visible(false);
            widgets.laptop_time_label.set_tooltip_text(None);
        }
        if let Some(power_text) = &view.power_draw {
            widgets.laptop_power_label.set_visible(true);
            widgets.laptop_power_label.set_text(power_text);
            widgets
                .laptop_power_label
                .set_tooltip_text(Some(power_text));
        } else {
            widgets.laptop_power_label.set_visible(false);
            widgets.laptop_power_label.set_tooltip_text(None);
        }
        widgets
            .laptop_charge_label
            .set_text(&view.charge_limit_label);
        widgets
            .laptop_charge_label
            .set_tooltip_text(Some(&view.charge_limit_label));

        let next_key = &state.charge_limit;
        widgets
            .laptop_charge_presets_box
            .set_visible(!view.charge_limit_presets.is_empty());
        if &widgets.last_charge_presets != next_key {
            rebuild_charge_limit_presets(
                &widgets.laptop_charge_presets_box,
                &view.charge_limit_presets,
                next_key.as_ref(),
                &self.action_tx,
            );
            widgets.last_charge_presets.clone_from(next_key);
        }
    }
}

/// Anchored, lazy-created Control Center popup (`Left | Bottom`, `Layer::Overlay`).
#[derive(Clone)]
pub struct ControlCenterPopup {
    inner: Rc<RefCell<ControlCenterInner>>,
}

impl ControlCenterWidgets {
    fn sync_timers(&self, state: &ServicesState) {
        let n = &state.notifications;
        let locks = state.inhibitors;
        sync_toggle(
            &self.dnd_btn,
            &self.dnd_sub,
            n.available && n.dnd,
            n.dnd_until,
            if !n.available {
                Some("Unavailable")
            } else {
                n.automatic_dnd.then_some("Auto")
            },
        );
        sync_toggle(
            &self.caffeine_btn,
            &self.caffeine_sub,
            locks.caffeine,
            locks.caffeine_until,
            locks.caffeine_profile_only.then_some("On · App"),
        );
    }
    fn update_time(&self) {
        let now = Local::now();
        self.time.set_label(&now.format("%H:%M").to_string());
        self.date.set_label(&crate::reminders::local_date(
            now.date_naive(),
            "%a, %-d %b",
        ));
    }
}
impl ControlCenterPopup {
    pub(crate) fn refresh_time(&self, state: &ServicesState) {
        if let Some(w) = &self.inner.borrow().widgets {
            w.update_time();
            w.sync_timers(state);
        }
    }
    // Only mirror real samples from an already expanded metrics group.
    pub(crate) fn set_cpu(&self, percent: Option<u8>) {
        let mut inner = self.inner.borrow_mut();
        if inner.cpu != percent {
            inner.cpu = percent;
            if inner.open {
                inner.sync_cpu();
            }
        }
    }

    pub(crate) fn set_laptop_mode(&self, mode: &str) {
        if let Some(w) = &self.inner.borrow().widgets {
            w.laptop_mode.set_visible(!mode.is_empty());
            w.laptop_mode.set_text(mode);
        }
    }

    /// Creates a lazy [`ControlCenterPopup`] without allocating any GTK window until first open.
    #[must_use]
    pub fn new(
        app: &Application,
        backdrop: PopupBackdrop,
        bar_width: u32,
        action_tx: async_channel::Sender<UiAction>,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        let popup = Self {
            inner: Rc::new(RefCell::new(ControlCenterInner {
                panel: Default::default(),
                overview: (false, false),
                runtime,
                app: app.clone(),
                backdrop: backdrop.clone(),
                action_tx,
                bar_width,
                open: false,
                confirm_guard: ConfirmGuard::default(),
                confirm_timer: None,
                last_outputs: Vec::new(),
                cpu: None,
                widgets: None,
            })),
        };

        let weak_inner = Rc::downgrade(&popup.inner);
        backdrop.register_dismiss(Rc::new(move || {
            if let Some(inner) = weak_inner.upgrade() {
                hide_control_center_inner(&inner);
            }
        }));

        popup
    }

    pub(crate) fn keyboard_target(&self, source: &ApplicationWindow) -> Option<gdk::Monitor> {
        let inner = self.inner.borrow();
        let w = inner.widgets.as_ref()?;
        if inner.open
            && &w.window == source
            && w.stack.visible_child_name().as_deref() == Some("controls")
            && source.is_layer_window()
        {
            source.monitor()
        } else {
            None
        }
    }

    pub(crate) fn set_panel(&self, panel: &rusti_core::panel::Panel) {
        let mut inner = self.inner.borrow_mut();
        if &inner.panel != panel {
            inner.panel = panel.clone();
            if let Some(w) = &inner.widgets {
                w.tiles.arrange(panel);
            }
        }
    }

    pub(crate) fn sync_overview(&self, open: bool, allowed: bool) {
        let mut inner = self.inner.borrow_mut();
        if inner.overview != (open, allowed) {
            inner.overview = (open, allowed);
            if let Some(w) = &inner.widgets {
                w.tiles.sync_overview(open, allowed);
            }
        }
    }

    pub(crate) fn sync_focus(
        &self,
        active: bool,
        deadline: Option<Instant>,
        count: usize,
        config_fallback: bool,
        profiles_invalid: bool,
    ) {
        let inner = self.inner.borrow();
        let Some(w) = &inner.widgets else { return };
        let warning = match (config_fallback, profiles_invalid) {
            (true, true) => "Check configuration and profiles. Using default lock command.",
            (true, false) => "Check config.toml and theme.toml. Using default lock command.",
            (false, true) => "Check desktop profiles and file permissions.",
            _ => "",
        };
        w.privacy_warning.set_visible(!warning.is_empty());
        if !warning.is_empty() {
            w.privacy_warning.set_text(&format!(
                "{warning} Previews, clock titles and banners are hidden until reload succeeds."
            ));
        }
        sync_toggle(&w.focus_btn, &w.focus_sub, active, deadline, None);
        let mut hint = String::from(
            "Pause banners and hide calendar titles at the clock. Right-click to set a timer.",
        );
        if count > 0 {
            hint.push_str(&format!("\nActive app profiles: {count}"));
        }
        w.focus_btn.set_tooltip_text(Some(&hint));
    }

    /// Returns `true` when the Control Center popup is currently open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.inner.borrow().open
    }

    pub(crate) fn follow_dock(&self, bar: &crate::bar::BarWindow, origin: crate::bar::ember::Kind) {
        let inner = self.inner.borrow();
        if inner.open
            && inner.bar_width == 0
            && let Some(w) = &inner.widgets
        {
            bar.follow_dock(&w.window, origin, &inner.backdrop);
        }
    }

    /// Repositions the panel after the bar layout changes.
    pub fn set_bar_width(&self, bar_width: u32) {
        let mut inner = self.inner.borrow_mut();
        inner.bar_width = bar_width;
        if let Some(widgets) = &inner.widgets
            && widgets.window.is_layer_window()
        {
            anchor_panel(&widgets.window, bar_width, true);
            if let Some(monitor) = widgets.window.monitor() {
                widgets
                    .controls
                    .set_max_content_height(panel_height(&monitor, bar_width));
            }
        }
    }

    pub(crate) fn sync_motion(&self) {
        let targets = self
            .inner
            .borrow()
            .widgets
            .as_ref()
            .map(|w| (w.stack.clone(), w.sink_revealer.clone()));
        if let Some((stack, sink_revealer)) = targets {
            let ms = crate::motion::duration();
            stack.set_transition_duration(ms);
            sink_revealer.set_transition_duration(ms);
        }
    }

    /// Refreshes Control Center widgets from `state` if the popup has been lazily constructed.
    pub fn update_services(&self, state: &ServicesState, max_volume_percent: u16) {
        self.inner
            .borrow_mut()
            .apply_services(state, max_volume_percent);
    }

    /// Updates connected Wayland outputs used for the read-only docking profile display.
    pub fn update_outputs(&self, outputs: &[rusti_umbriel::Output], state: &ServicesState) {
        let mut inner = self.inner.borrow_mut();
        inner.last_outputs = outputs.to_vec();
        inner.apply_laptop_controls(state);
    }

    /// Toggles the Control Center popup, lazily constructing its window on first open
    /// and presenting the transparent backdrop BEFORE the popup surface.
    pub fn toggle(
        &self,
        monitor: Option<&gdk::Monitor>,
        state: &ServicesState,
        max_volume_percent: u16,
    ) {
        if self.is_open() {
            self.hide();
            return;
        }

        let (backdrop, window) = {
            let mut inner = self.inner.borrow_mut();
            if inner.widgets.is_none() {
                let widgets = build_control_center_widgets(
                    inner.runtime.clone(),
                    &inner.app,
                    inner.bar_width,
                    inner.action_tx.clone(),
                    Rc::clone(&self.inner),
                );
                widgets.tiles.arrange(&inner.panel);
                widgets
                    .tiles
                    .sync_overview(inner.overview.0, inner.overview.1);
                inner.widgets = Some(widgets);
            }
            if let Some(w) = &inner.widgets {
                w.update_time();
                let height = monitor.map_or(600, |m| panel_height(m, inner.bar_width));
                w.controls.set_max_content_height(height);
            }
            inner.apply_services(state, max_volume_percent);
            inner.sync_cpu();
            inner.sync_confirm_ui();
            inner.open = true;

            let win = inner.widgets.as_ref().map(|w| w.window.clone());
            if let Some(w) = &win
                && w.is_layer_window()
            {
                anchor_panel(w, inner.bar_width, true);
                if let Some(mon) = monitor
                    && !w.is_visible()
                {
                    w.set_monitor(Some(mon));
                }
            }
            (inner.backdrop.clone(), win)
        };

        // Present transparent backdrop BEFORE the popup so the popup always maps on top.
        backdrop.show(monitor);
        if let Some(win) = window {
            if self.inner.borrow().bar_width == 0 {
                crate::bar::ember::reveal::prepare_panel(&win);
            }
            win.present();
        }
    }

    pub(crate) fn refresh_connections(&self, page: crate::connectivity::Page) {
        if let Some(w) = &self.inner.borrow().widgets {
            w.picker.changed(page);
        }
    }

    // Use the ordinary links so lazy loading, Back focus and the session
    // confirmation guard remain identical for both entry points.
    pub(crate) fn open_link(&self, link: crate::bar::SystemLink) {
        use crate::bar::SystemLink;
        let button = {
            let inner = self.inner.borrow();
            let Some(w) = inner.widgets.as_ref().filter(|_| inner.open) else {
                return;
            };
            match link {
                SystemLink::Settings => &w.settings_link,
                SystemLink::Displays => &w.displays_link,
                SystemLink::Session => &w.session_link,
                SystemLink::Monitor => &w.monitor_link,
            }
            .clone()
        };
        button.emit_clicked();
    }

    pub(crate) fn show_history(&self, show: bool, state: &ServicesState) {
        let mut inner = self.inner.borrow_mut();
        if !inner.open {
            return;
        }
        let tx = inner.action_tx.clone();
        if let Some(w) = inner.widgets.as_mut() {
            w.picker.reset();
            if show {
                w.history.sync(&state.notifications, &tx);
                w.history.scroll.vadjustment().set_value(0.0);
            } else {
                w.history.reset();
            }
            let stack = w.stack.clone();
            let overview = w.focus_btn.clone();
            drop(inner);
            let page = if show { "history" } else { "controls" };
            if stack.visible_child_name().as_deref() != Some(page) {
                stack.set_visible_child_name(page);
                // Changing the stack may already focus Back. Advancing again
                // would put the next Return on Clear all.
                if show {
                    if let Some(back) = stack.visible_child().and_then(|p| pages::back_control(&p))
                    {
                        back.grab_focus();
                    }
                } else if !overview.grab_focus()
                    && let Some(page) = stack.visible_child()
                {
                    page.child_focus(gtk4::DirectionType::TabForward);
                }
            }
        }
    }

    /// Hides the Control Center popup and disarms any pending destructive confirmation.
    pub fn hide(&self) {
        hide_control_center_inner(&self.inner);
    }

    /// Cancels timers and destroys the lazily created GTK window on daemon shutdown.
    pub fn shutdown(&self) {
        let (timer, window) = {
            let mut inner = self.inner.borrow_mut();
            let timer = inner.take_confirm_timer();
            inner.confirm_guard.disarm();
            inner.open = false;
            (
                timer,
                inner.widgets.take().map(|w| {
                    w.displays.close();
                    cancel_slider_drags(&w);
                    w.window
                }),
            )
        };
        if let Some(source_id) = timer {
            source_id.remove();
        }
        if let Some(win) = window {
            win.destroy();
        }
    }
}

fn panel_height(monitor: &gdk::Monitor, sidebar_width: u32) -> i32 {
    let reserve = if sidebar_width == 0 {
        crate::bar::ember::ZONE + 2 * POPUP_GAP_PX + 2 // top, bottom and panel borders
    } else {
        44
    };
    (monitor.geometry().height() - reserve).max(1)
}

// A zero sidebar width places popups just above the bottom dock.
fn anchor_panel(win: &ApplicationWindow, width: u32, controls: bool) {
    let bottom = width == 0;
    win.set_anchor(Edge::Left, !bottom);
    win.set_anchor(Edge::Right, bottom);
    win.set_anchor(Edge::Top, !controls && !bottom);
    win.set_anchor(Edge::Bottom, controls || bottom);
    win.set_margin(
        Edge::Left,
        if bottom {
            0
        } else {
            width as i32 + POPUP_GAP_PX
        },
    );
    win.set_margin(Edge::Right, if bottom { POPUP_GAP_PX } else { 0 });
    win.set_margin(
        Edge::Top,
        if !controls && !bottom {
            POPUP_GAP_PX
        } else {
            0
        },
    );
    win.set_margin(
        Edge::Bottom,
        if bottom {
            crate::bar::ember::ZONE + POPUP_GAP_PX
        } else if controls {
            CONTROL_CENTER_BOTTOM_PX
        } else {
            0
        },
    );
}

fn build_control_center_widgets(
    runtime: tokio::runtime::Handle,
    app: &Application,
    bar_width: u32,
    action_tx: async_channel::Sender<UiAction>,
    inner: Rc<RefCell<ControlCenterInner>>,
) -> ControlCenterWidgets {
    let window = ApplicationWindow::builder()
        .application(app)
        .decorated(false)
        .resizable(false)
        .build();
    window.set_title(Some("Rusti Control Center"));
    window.add_css_class("rusti-control-center");
    window.set_default_size(CONTROL_CENTER_WIDTH_PX, -1);

    if gtk4_layer_shell::is_supported() {
        window.init_layer_shell();
        window.set_namespace(Some("rusti-popup"));
        window.set_layer(Layer::Overlay);
        window.set_keyboard_mode(KeyboardMode::OnDemand);
        window.set_exclusive_zone(-1);
        anchor_panel(&window, bar_width, true);
    }

    attach_escape_and_close_handlers(&window, {
        let weak = Rc::downgrade(&inner);
        move || {
            if let Some(rc) = weak.upgrade() {
                hide_control_center_inner(&rc);
            }
        }
    });

    let stack = gtk4::Stack::new();
    stack.add_css_class("rusti-popup");
    stack.set_transition_type(gtk4::StackTransitionType::SlideLeftRight);
    stack.set_transition_duration(crate::motion::duration());
    let root = GtkBox::new(Orientation::Vertical, 8);
    root.add_css_class("cc-overview");
    let controls = crate::notifications::scroll(&root, 600);
    stack.add_named(&controls, Some("controls"));
    let heading = GtkBox::new(Orientation::Horizontal, 8);
    let title = Label::new(None);
    title.add_css_class("ie-time");
    let date = Label::new(None);
    date.add_css_class("ie-date");
    date.set_halign(Align::Start);
    let clock = GtkBox::new(Orientation::Vertical, 0);
    clock.set_hexpand(true);
    clock.append(&title);
    clock.append(&date);
    title.add_css_class("cc-heading");
    title.set_halign(Align::Start);
    title.set_hexpand(true);
    let battery_level = Label::new(None);
    battery_level.add_css_class("cc-value");
    heading.append(&clock);
    let (focus_btn, _, focus_sub) = build_quick_tile("view-reveal-symbolic", "Focus", "Off", None);
    focus_btn.set_valign(Align::Center);
    focus_btn.set_hexpand(false);
    let tx = action_tx.clone();
    focus_btn.connect_clicked(move |_| send_ui_action(&tx, UiAction::Focus(None, None)));
    let tx = action_tx.clone();
    pages::duration_picker(&stack, "focus", "Focus", &focus_btn, move |duration| {
        send_ui_action(
            &tx,
            UiAction::Focus(Some(true), duration.map(|d| (d.as_secs() / 60) as u16)),
        );
    });
    heading.append(&focus_btn);
    let battery_icon = Image::new();
    battery_icon.set_visible(false);

    let settings = Button::from_icon_name("emblem-system-symbolic");
    settings.add_css_class("cc-icon-btn");
    settings.add_css_class("cc-settings-link");
    settings.set_tooltip_text(Some("Rusti Settings"));
    let desk = Button::from_icon_name("view-grid-symbolic");
    desk.add_css_class("cc-icon-btn");
    desk.add_css_class("cc-desk");
    desk.set_tooltip_text(Some("Rusti Desk · Today, agents, projects and shortcuts"));
    let tx = action_tx.clone();
    desk.connect_clicked(move |_| send_ui_action(&tx, UiAction::Desk(None)));
    let session = Button::from_icon_name("system-shutdown-symbolic");
    session.add_css_class("cc-session-link");
    session.add_css_class("cc-icon-btn");
    session.set_tooltip_text(Some("Session and devices"));
    let edit = Button::from_icon_name("document-edit-symbolic");
    edit.add_css_class("cc-icon-btn");
    edit.add_css_class("cc-customize-link");
    edit.set_tooltip_text(Some("Quick controls and project colors"));
    for b in [&edit, &settings, &session] {
        b.set_valign(Align::Center);
        b.add_css_class("ie-circle");
        heading.append(b);
    }
    let extra = pages::detail(&stack, "session", "Session and devices", &session);
    let desk_row = GtkBox::new(Orientation::Horizontal, 12);
    desk_row.append(&Image::from_icon_name("view-grid-symbolic"));
    let desk_title = Label::new(Some("Rusti Desk"));
    desk_title.set_hexpand(true);
    desk_title.set_xalign(0.);
    desk_row.append(&desk_title);
    desk_row.append(&Image::from_icon_name("go-next-symbolic"));
    desk.set_child(Some(&desk_row));
    let footer = GtkBox::new(Orientation::Horizontal, 8);
    let body = pages::detail_with_footer(
        &stack,
        "settings",
        "Rusti Settings",
        &settings,
        Some(&footer),
    );
    let recent_apps =
        crate::settings::attach(&settings, body, footer, runtime.clone(), action_tx.clone());
    let edit_footer = GtkBox::new(Orientation::Horizontal, 8);
    let edit_body =
        pages::detail_with_footer(&stack, "customize", "Customize", &edit, Some(&edit_footer));
    crate::settings::attach_panel(
        &edit,
        edit_body,
        edit_footer,
        runtime.clone(),
        action_tx.clone(),
    );
    root.append(&heading);
    let privacy_warning = Label::new(None);
    privacy_warning.add_css_class("warning");
    privacy_warning.set_wrap(true);
    privacy_warning.set_max_width_chars(40);
    privacy_warning.set_xalign(0.);
    privacy_warning.set_visible(false);
    root.append(&privacy_warning);
    root.add_css_class("cc-root");
    root.set_size_request(CONTROL_CENTER_WIDTH_PX, -1);

    let audio_sync_guard = SliderSyncGuard::new();
    let brightness_sync_guard = SliderSyncGuard::new();

    // 1. Quick toggles section (Wi-Fi, Bluetooth, DND, Caffeine, Lid-Awake)
    let toggles_box = GtkBox::new(Orientation::Vertical, 6);
    toggles_box.add_css_class("cc-section");

    let (wifi_btn, wifi_icon, wifi_sub) =
        build_quick_tile("network-wireless-symbolic", "Wi-Fi", "Off", None);
    let wifi_enabled_state = Rc::new(Cell::new(false));
    {
        let tx = action_tx.clone();
        let wifi_flag = Rc::clone(&wifi_enabled_state);
        wifi_btn.connect_clicked(move |_| {
            let next = !wifi_flag.get();
            send_ui_action(&tx, UiAction::Service(ServiceCommand::SetWifiEnabled(next)));
        });
    }

    let (bt_btn, bt_icon, bt_sub) =
        build_quick_tile("bluetooth-symbolic", "Bluetooth", "Off", None);
    bt_btn.set_visible(false);
    let bt_powered_state = Rc::new(Cell::new(false));
    {
        let tx = action_tx.clone();
        let bt_flag = Rc::clone(&bt_powered_state);
        bt_btn.connect_clicked(move |_| {
            let next = !bt_flag.get();
            send_ui_action(
                &tx,
                UiAction::Service(ServiceCommand::SetBluetoothPowered(next)),
            );
        });
    }
    let add_picker = |toggle: &Button, tooltip: &str| {
        let pair = GtkBox::new(Orientation::Horizontal, 0);
        pair.add_css_class("cc-radio");
        toggle.set_hexpand(true);
        pair.append(toggle);
        let open = Button::from_icon_name("go-next-symbolic");
        open.add_css_class("cc-sink-toggle");
        access::label(&open, tooltip);
        open.set_tooltip_text(Some(tooltip));
        pair.append(&open);
        toggle
            .bind_property("visible", &pair, "visible")
            .sync_create()
            .build();
        (pair, open)
    };
    let (wifi_tile, networks) = add_picker(&wifi_btn, "Choose Wi-Fi network");
    let (bt_tile, devices) = add_picker(&bt_btn, "Manage Bluetooth devices");

    let (dnd_btn, _, dnd_sub) =
        build_quick_tile("weather-clear-night-symbolic", "Quiet mode", "Off", None);
    dnd_btn.set_tooltip_text(Some("Do Not Disturb"));
    crate::notifications::bind(
        &dnd_btn,
        rusti_services::notifications::NotificationCommand::ToggleDnd,
        &action_tx,
    );

    let (caffeine_btn, _caf_icon, caffeine_sub) =
        build_quick_tile("weather-clear-symbolic", "Caffeine", "Off", None);
    {
        let tx = action_tx.clone();
        caffeine_btn.connect_clicked(move |_| {
            send_ui_action(&tx, UiAction::Service(ServiceCommand::ToggleCaffeine));
        });
    }

    let (lid_awake_btn, _, lid_awake_sub) =
        build_quick_tile("computer-symbolic", "Lid Awake", "Off", None);
    lid_awake_btn.add_css_class("cc-lid-awake");
    lid_awake_btn.set_tooltip_text(Some("Keep the laptop awake when the lid is closed."));
    {
        let tx = action_tx.clone();
        lid_awake_btn.connect_clicked(move |_| {
            send_ui_action(&tx, UiAction::Service(ServiceCommand::ToggleLidAwake));
        });
    }
    dnd_btn.add_css_class("cc-dnd");
    caffeine_btn.add_css_class("cc-caffeine");
    let tx = action_tx.clone();
    pages::duration_picker(
        &stack,
        "quiet",
        "Do Not Disturb",
        &dnd_btn,
        move |duration| {
            send_ui_action(
                &tx,
                UiAction::Notification(
                    rusti_services::notifications::NotificationCommand::EnableDnd(duration),
                ),
            );
        },
    );
    let tx = action_tx.clone();
    pages::duration_picker(
        &stack,
        "awake",
        "Caffeine",
        &caffeine_btn,
        move |duration| {
            let command = duration.map_or(
                ServiceCommand::SetCaffeine(true),
                ServiceCommand::CaffeineFor,
            );
            send_ui_action(&tx, UiAction::Service(command));
        },
    );
    let (power_link, _, profile_summary) = build_quick_tile(
        "power-profile-balanced-symbolic",
        "Power mode",
        "Battery",
        Some("go-next-symbolic"),
    );
    power_link.add_css_class("cc-power-link");
    power_link.set_tooltip_text(Some("Battery details and power profiles"));
    use rusti_core::panel::Control;
    let tiles = tiles::Tiles::new(
        &toggles_box,
        [
            (Control::Wifi, wifi_tile.clone().upcast()),
            (Control::Bluetooth, bt_tile.clone().upcast()),
            (Control::Quiet, dnd_btn.clone().upcast()),
            (Control::Power, power_link.clone().upcast()),
            (Control::Caffeine, caffeine_btn.clone().upcast()),
            (Control::LidAwake, lid_awake_btn.clone().upcast()),
        ],
        &action_tx,
    );
    root.append(&toggles_box);

    // Keep only the master controls on the overview.
    let audio_section = GtkBox::new(Orientation::Vertical, 2);
    audio_section.add_css_class("cc-section");
    let audio_value_label = Label::new(Some("0%"));
    audio_value_label.add_css_class("cc-value");

    let audio_row = GtkBox::new(Orientation::Horizontal, 6);
    let audio_mute_icon = Image::from_icon_name("audio-volume-muted-symbolic");
    audio_mute_icon.set_pixel_size(CONTROL_ICON_SIZE);
    let audio_mute_btn = build_icon_button(&audio_mute_icon, &["cc-icon-btn"]);
    {
        let tx = action_tx.clone();
        audio_mute_btn.connect_clicked(move |_| {
            send_ui_action(&tx, UiAction::Service(ServiceCommand::ToggleMute));
        });
    }

    let audio_scale = Scale::with_range(Orientation::Horizontal, 0.0, 100.0, 1.0);
    audio_scale.add_css_class("cc-slider");
    audio_scale.set_draw_value(false);
    audio_scale.set_hexpand(true);
    audio_scale.set_valign(Align::Center);
    let last_sent_volume = Rc::new(Cell::new(None::<u16>));
    let audio_muted_state = Rc::new(Cell::new(false));
    {
        let guard = audio_sync_guard.clone();
        let tx = action_tx.clone();
        let last_sent = Rc::clone(&last_sent_volume);
        let muted = Rc::clone(&audio_muted_state);
        let value_label = audio_value_label.clone();
        audio_scale.connect_value_changed(move |scale| {
            guard.on_user_change(|| {
                let pct = scale.value().round().clamp(0.0, f64::from(u16::MAX)) as u16;
                if !muted.get() {
                    value_label.set_text(&format!("{pct}%"));
                }
                if last_sent.get() != Some(pct) {
                    last_sent.set(Some(pct));
                    send_ui_action(&tx, UiAction::Service(ServiceCommand::SetVolume(pct)));
                }
            });
        });
    }
    attach_slider_drag_guard(&audio_scale, audio_sync_guard.clone(), {
        let scale_weak = audio_scale.downgrade();
        let last_sent = Rc::clone(&last_sent_volume);
        let muted = Rc::clone(&audio_muted_state);
        let value_label = audio_value_label.clone();
        move |deferred_value| {
            if let Some(scale) = scale_weak.upgrade() {
                let adj = scale.adjustment();
                let clamped = deferred_value.clamp(adj.lower(), adj.upper());
                let pct = clamped.round() as u16;
                scale.set_value(clamped);
                last_sent.set(Some(pct));
                if muted.get() {
                    value_label.set_text("Muted");
                } else {
                    value_label.set_text(&format!("{pct}%"));
                }
            }
        }
    });

    let mic_mute_icon = Image::from_icon_name("audio-input-microphone-symbolic");
    mic_mute_icon.set_pixel_size(CONTROL_ICON_SIZE);
    let mic_mute_btn = build_icon_button(&mic_mute_icon, &["cc-icon-btn"]);
    {
        let tx = action_tx.clone();
        mic_mute_btn.connect_clicked(move |_| {
            send_ui_action(&tx, UiAction::Service(ServiceCommand::ToggleMicMute));
        });
    }

    audio_row.append(&audio_mute_btn);
    audio_row.append(&audio_scale);
    audio_row.append(&audio_value_label);
    let audio_link = Button::from_icon_name("go-next-symbolic");
    audio_link.add_css_class("cc-icon-btn");
    audio_link.add_css_class("cc-audio-link");
    audio_link.set_tooltip_text(Some("Audio devices and app mixer"));
    audio_row.append(&audio_link);
    let audio_page = pages::detail(&stack, "audio", "Audio", &audio_link);
    let mic_row = GtkBox::new(Orientation::Horizontal, 8);
    mic_row.add_css_class("cc-section");
    let mic_label = build_section_label("Microphone");
    mic_label.set_hexpand(true);
    mic_row.append(&mic_label);
    mic_row.append(&mic_mute_btn);
    audio_page.append(&mic_row);

    let sink_toggle_row = GtkBox::new(Orientation::Horizontal, 6);
    let sink_icon = Image::from_icon_name("audio-speakers-symbolic");
    sink_icon.set_pixel_size(14);
    let sink_toggle_label = Label::new(Some("Default Output"));
    sink_toggle_label.add_css_class("cc-sink-current");
    sink_toggle_label.set_halign(Align::Start);
    sink_toggle_label.set_hexpand(true);
    sink_toggle_label.set_ellipsize(pango::EllipsizeMode::End);
    sink_toggle_label.set_max_width_chars(26);
    let sink_chevron = Image::from_icon_name("pan-end-symbolic");
    sink_chevron.set_pixel_size(14);
    sink_toggle_row.append(&sink_icon);
    sink_toggle_row.append(&sink_toggle_label);
    sink_toggle_row.append(&sink_chevron);

    let sink_toggle_btn = Button::new();
    sink_toggle_btn.set_child(Some(&sink_toggle_row));
    sink_toggle_btn.set_has_frame(false);
    sink_toggle_btn.add_css_class("cc-sink-toggle");
    sink_toggle_btn.set_visible(false);

    let sink_list_box = GtkBox::new(Orientation::Vertical, 3);
    sink_list_box.add_css_class("cc-sink-list");

    let sink_revealer = Revealer::new();
    sink_revealer.set_transition_type(RevealerTransitionType::SlideDown);
    sink_revealer.set_transition_duration(crate::motion::duration());
    sink_revealer.set_reveal_child(false);
    sink_revealer.set_child(Some(&sink_list_box));

    {
        let revealer = sink_revealer.clone();
        let chevron = sink_chevron.clone();
        let toggle = sink_toggle_btn.downgrade();
        sink_toggle_btn.update_state(&[gtk4::accessible::State::Expanded(Some(false))]);
        revealer.connect_reveal_child_notify(move |revealer| {
            if let Some(b) = toggle.upgrade() {
                b.update_state(&[gtk4::accessible::State::Expanded(Some(
                    revealer.reveals_child(),
                ))]);
            }
        });
        sink_toggle_btn.connect_clicked(move |_| {
            let next = !revealer.reveals_child();
            revealer.set_reveal_child(next);
            chevron.set_icon_name(Some(if next {
                "pan-down-symbolic"
            } else {
                "pan-end-symbolic"
            }));
        });
    }

    let streams_section = GtkBox::new(Orientation::Vertical, 6);
    streams_section.add_css_class("cc-streams-section");
    streams_section.set_visible(false);
    let streams_heading = Label::new(Some("Apps"));
    streams_heading.add_css_class("cc-subsection-title");
    streams_heading.set_halign(Align::Start);
    let streams_list_box = GtkBox::new(Orientation::Vertical, 6);
    streams_section.append(&streams_heading);
    streams_section.append(&streams_list_box);

    audio_section.append(&audio_row);
    audio_page.append(&sink_toggle_btn);
    audio_page.append(&sink_revealer);
    audio_page.append(&streams_section);
    let audio_empty = build_section_label("No outputs or active apps");
    audio_page.append(&audio_empty);
    root.append(&audio_section);

    // 3. Brightness section (hidden when backlight is absent)
    let brightness_section = GtkBox::new(Orientation::Horizontal, 6);
    brightness_section.set_visible(false);
    let brightness_value_label = Label::new(Some("100%"));
    brightness_value_label.add_css_class("cc-value");

    let brightness_icon = Image::from_icon_name("display-brightness-symbolic");
    brightness_icon.set_pixel_size(CONTROL_ICON_SIZE);
    let brightness_scale = Scale::with_range(Orientation::Horizontal, 1.0, 100.0, 1.0);
    brightness_scale.add_css_class("cc-slider");
    brightness_scale.set_draw_value(false);
    brightness_scale.set_hexpand(true);
    brightness_scale.set_valign(Align::Center);
    let last_sent_brightness = Rc::new(Cell::new(None::<u8>));
    {
        let guard = brightness_sync_guard.clone();
        let tx = action_tx.clone();
        let last_sent = Rc::clone(&last_sent_brightness);
        let value_label = brightness_value_label.clone();
        brightness_scale.connect_value_changed(move |scale| {
            guard.on_user_change(|| {
                let pct = scale.value().round().clamp(1.0, 100.0) as u8;
                value_label.set_text(&format!("{pct}%"));
                if last_sent.get() != Some(pct) {
                    last_sent.set(Some(pct));
                    send_ui_action(&tx, UiAction::Service(ServiceCommand::SetBrightness(pct)));
                }
            });
        });
    }
    attach_slider_drag_guard(&brightness_scale, brightness_sync_guard.clone(), {
        let scale_weak = brightness_scale.downgrade();
        let last_sent = Rc::clone(&last_sent_brightness);
        let value_label = brightness_value_label.clone();
        move |deferred_value| {
            if let Some(scale) = scale_weak.upgrade() {
                let clamped = deferred_value.clamp(1.0, 100.0);
                let pct = clamped.round() as u8;
                scale.set_value(clamped);
                last_sent.set(Some(pct));
                value_label.set_text(&format!("{pct}%"));
            }
        }
    });
    brightness_icon.set_size_request(36, -1);
    brightness_scale.set_tooltip_text(Some("Brightness"));
    brightness_section.append(&brightness_icon);
    brightness_section.append(&brightness_scale);
    brightness_value_label.set_margin_end(42);
    brightness_section.append(&brightness_value_label);
    audio_section.prepend(&brightness_section);

    let links = GtkBox::new(Orientation::Vertical, 2);
    links.add_css_class("cc-section");
    let (displays_link, display_summary) =
        pages::link("video-display-symbolic", "Displays", "cc-displays-link");
    let (history_button, history_count) = pages::link(
        "preferences-system-notifications-symbolic",
        "Notifications",
        "cc-history-link",
    );
    let tx = action_tx.clone();
    history_button.connect_clicked(move |_| send_ui_action(&tx, UiAction::History(true)));

    links.append(&displays_link);
    links.append(&history_button);
    let (monitor_link, cpu_summary) = pages::link(
        "power-profile-performance-symbolic",
        "System",
        "cc-monitor-link",
    );
    links.append(&monitor_link);
    let monitor = pages::detail(&stack, "monitor", "System Monitor", &monitor_link);
    crate::monitor::attach(&monitor, runtime.clone());
    let power_page = pages::detail(&stack, "power", "Battery & Power", &power_link);
    let laptop_mode = build_section_label("");
    laptop_mode.set_visible(false);
    power_page.append(&laptop_mode);
    let display_page = pages::detail(&stack, "displays", "Displays & Docking", &displays_link);

    // 3b. Optional laptop power, docking profile & explicit charge-limit controls
    //     (hidden on desktop systems without a battery or charge-limit interface).
    let laptop_section = GtkBox::new(Orientation::Vertical, 4);
    laptop_section.add_css_class("cc-section");
    laptop_section.set_visible(false);

    let laptop_header = GtkBox::new(Orientation::Horizontal, 6);
    let laptop_title = build_section_label("Battery");
    let laptop_summary_label = Label::new(None);
    laptop_summary_label.add_css_class("cc-value");
    laptop_summary_label.set_halign(Align::End);
    laptop_summary_label.set_hexpand(true);
    laptop_header.append(&laptop_title);
    laptop_header.append(&laptop_summary_label);

    let build_meta_label = || {
        let lbl = Label::new(None);
        lbl.add_css_class("cc-media-artist");
        lbl.set_halign(Align::Fill);
        lbl.set_xalign(0.0);
        lbl.set_hexpand(true);
        lbl.set_wrap(true);
        lbl.set_wrap_mode(pango::WrapMode::WordChar);
        lbl
    };
    let laptop_time_label = build_meta_label();
    let laptop_power_label = build_meta_label();
    let laptop_docking_label = build_meta_label();
    let laptop_charge_label = build_meta_label();

    let laptop_charge_presets_box = GtkBox::new(Orientation::Horizontal, 6);
    laptop_charge_presets_box.set_homogeneous(true);
    laptop_charge_presets_box.set_visible(false);

    laptop_section.append(&laptop_header);
    laptop_section.append(&laptop_time_label);
    laptop_section.append(&laptop_power_label);
    display_page.append(&laptop_docking_label);
    let displays = crate::displays::Displays::new(runtime.clone(), &display_page);
    laptop_section.append(&laptop_charge_label);
    laptop_section.append(&laptop_charge_presets_box);
    power_page.append(&laptop_section);

    // 4. Power profile section (hidden when power-profiles-daemon / tuned-ppd is absent)
    let power_profile_section = GtkBox::new(Orientation::Vertical, 6);
    power_profile_section.add_css_class("cc-section");
    power_profile_section.set_visible(false);

    let power_profile_header = build_section_label("Power Profile");
    let power_profile_row = GtkBox::new(Orientation::Horizontal, 6);
    power_profile_row.set_homogeneous(true);
    let power_profile_active = Rc::new(Cell::new(None::<PowerProfile>));

    let build_profile_button = |profile: PowerProfile| {
        let btn = Button::with_label(profile.short_label());
        btn.set_has_frame(false);
        btn.add_css_class("cc-profile-btn");
        btn.set_tooltip_text(Some(profile.full_label()));
        let tx = action_tx.clone();
        let active_cell = Rc::clone(&power_profile_active);
        btn.connect_clicked(move |_| {
            if active_cell.get() != Some(profile) {
                send_ui_action(
                    &tx,
                    UiAction::Service(ServiceCommand::SetPowerProfile(profile)),
                );
            }
        });
        power_profile_row.append(&btn);
        (profile, btn)
    };
    let power_profile_buttons = [
        build_profile_button(PowerProfile::PowerSaver),
        build_profile_button(PowerProfile::Balanced),
        build_profile_button(PowerProfile::Performance),
    ];

    let power_profile_note = Label::new(None);
    power_profile_note.add_css_class("cc-profile-note");
    power_profile_note.set_halign(Align::Start);
    power_profile_note.set_xalign(0.0);
    power_profile_note.set_wrap(true);
    power_profile_note.set_wrap_mode(pango::WrapMode::WordChar);
    power_profile_note.set_visible(false);

    power_profile_section.append(&power_profile_header);
    power_profile_section.append(&power_profile_row);
    power_profile_section.append(&power_profile_note);
    power_page.append(&power_profile_section);
    let power_empty = build_section_label("No battery or power profiles available");
    power_page.append(&power_empty);

    // 5. MPRIS media section (hidden when no player is active)
    let media_section = GtkBox::new(Orientation::Horizontal, 8);
    media_section.add_css_class("cc-player");
    media_section.add_css_class("cc-section");
    media_section.set_visible(false);

    let media_title = Label::new(None);
    media_title.add_css_class("cc-media-title");
    media_title.set_xalign(0.0);
    media_title.set_ellipsize(pango::EllipsizeMode::End);
    media_title.set_single_line_mode(true);
    media_title.set_max_width_chars(1);

    let media_artist = Label::new(None);
    media_artist.add_css_class("cc-media-artist");
    media_artist.set_xalign(0.0);
    media_artist.set_ellipsize(pango::EllipsizeMode::End);
    media_artist.set_single_line_mode(true);
    media_artist.set_max_width_chars(1);

    let media_controls = GtkBox::new(Orientation::Horizontal, 2);
    media_controls.set_valign(Align::Center);
    media_controls.set_halign(Align::Center);

    let prev_icon = Image::from_icon_name("media-skip-backward-symbolic");
    prev_icon.set_pixel_size(CONTROL_ICON_SIZE);
    let media_prev_btn = build_icon_button(&prev_icon, &["cc-media-btn"]);
    media_prev_btn.set_tooltip_text(Some("Previous track"));
    {
        let tx = action_tx.clone();
        media_prev_btn.connect_clicked(move |_| {
            send_ui_action(&tx, UiAction::Service(ServiceCommand::MediaPrevious));
        });
    }

    let media_play_icon = Image::from_icon_name("media-playback-start-symbolic");
    media_play_icon.set_pixel_size(CONTROL_ICON_SIZE);
    let media_play_btn = build_icon_button(&media_play_icon, &["cc-media-btn", "cc-media-play"]);
    media_play_btn.set_tooltip_text(Some("Play / Pause"));
    {
        let tx = action_tx.clone();
        media_play_btn.connect_clicked(move |_| {
            send_ui_action(&tx, UiAction::Service(ServiceCommand::MediaPlayPause));
        });
    }

    let next_icon = Image::from_icon_name("media-skip-forward-symbolic");
    next_icon.set_pixel_size(CONTROL_ICON_SIZE);
    let media_next_btn = build_icon_button(&next_icon, &["cc-media-btn"]);
    media_next_btn.set_tooltip_text(Some("Next track"));
    {
        let tx = action_tx.clone();
        media_next_btn.connect_clicked(move |_| {
            send_ui_action(&tx, UiAction::Service(ServiceCommand::MediaNext));
        });
    }

    media_controls.append(&media_prev_btn);
    media_controls.append(&media_play_btn);
    media_controls.append(&media_next_btn);
    let art = Image::from_icon_name("audio-x-generic-symbolic");
    art.add_css_class("cc-art");
    art.set_valign(Align::Center);
    art.set_pixel_size(22);
    let metadata = GtkBox::new(Orientation::Vertical, 2);
    metadata.set_hexpand(true);
    metadata.set_valign(Align::Center);
    metadata.append(&media_title);
    metadata.append(&media_artist);
    let cover = cover::Cover::attach(&media_section, &art, runtime.clone());
    media_section.append(&art);
    media_section.append(&metadata);
    metadata.append(&media_controls);
    root.append(&media_section);
    let battery = GtkBox::new(Orientation::Horizontal, 10);
    battery.add_css_class("ie-battery");
    battery_icon
        .bind_property("visible", &battery, "visible")
        .sync_create()
        .build();
    battery.append(&battery_icon);
    let caption = Label::new(Some("Battery"));
    caption.set_hexpand(true);
    caption.set_xalign(0.);
    battery.append(&caption);
    battery.append(&battery_level);
    root.append(&battery);
    root.append(&desk);

    // Keep the bottom row stationary when confirmation appears above it.
    let session_section = GtkBox::new(Orientation::Vertical, 6);
    session_section.add_css_class("cc-section");

    let session_row = GtkBox::new(Orientation::Horizontal, 2);
    session_row.set_homogeneous(true);

    let lock_btn = build_session_button(
        "system-lock-screen-symbolic",
        "Lock",
        SessionAction::Lock,
        Rc::clone(&inner),
    );
    let suspend_btn = build_session_button(
        "weather-clear-night-symbolic",
        "Sleep",
        SessionAction::Suspend,
        Rc::clone(&inner),
    );
    let logout_btn = build_session_button(
        "system-log-out-symbolic",
        "Log Out",
        SessionAction::Logout,
        Rc::clone(&inner),
    );
    let reboot_btn = build_session_button(
        "system-reboot-symbolic",
        "Restart",
        SessionAction::Reboot,
        Rc::clone(&inner),
    );
    reboot_btn.add_css_class("cc-restart");
    logout_btn.add_css_class("cc-logout");
    let poweroff_btn = build_session_button(
        "system-shutdown-symbolic",
        "Power Off",
        SessionAction::PowerOff,
        Rc::clone(&inner),
    );
    session_section.add_css_class("cc-session");
    for button in [
        &lock_btn,
        &suspend_btn,
        &logout_btn,
        &reboot_btn,
        &poweroff_btn,
    ] {
        session_row.append(button);
    }

    guard_session_keys(&window, [&logout_btn, &reboot_btn, &poweroff_btn]);

    let confirm_banner = Label::new(None);
    confirm_banner.add_css_class("cc-confirm-banner");
    confirm_banner.set_halign(Align::Center);
    confirm_banner.set_visible(false);

    session_section.append(&confirm_banner);
    session_section.append(&session_row);
    extra.append(&session_section);
    extra.append(&links);

    let history = crate::notifications::History::new(&action_tx);
    stack.add_named(&history.page, Some("history"));
    let weak = Rc::downgrade(&inner);
    let display_weak = Rc::downgrade(&displays);
    stack.connect_visible_child_name_notify(move |stack| {
        let Some(page) = stack.visible_child_name() else {
            return;
        };
        if let Some(displays) = display_weak.upgrade() {
            if page == "displays" {
                displays.open();
            } else {
                displays.close();
            }
        }
        if page != "session"
            && let Some(inner) = weak.upgrade()
        {
            let mut st = inner.borrow_mut();
            st.confirm_guard.disarm();
            if let Some(timer) = st.take_confirm_timer() {
                timer.remove();
            }
            st.sync_confirm_ui();
        }
    });
    let picker = crate::connectivity::Picker::new(runtime, &stack, &networks, &devices);
    for (b, name) in [
        (
            &edit,
            "Customize quick controls, project colors and widgets",
        ),
        (&settings, "Rusti Settings"),
        (&session, "Session and devices"),
        (&desk, "Rusti Desk"),
        (&audio_link, "Audio devices and app mixer"),
        (&audio_mute_btn, "Mute audio output"),
        (&mic_mute_btn, "Mute microphone"),
        (&media_prev_btn, "Previous track"),
        (&media_next_btn, "Next track"),
        (&media_play_btn, "Play or pause"),
    ] {
        access::label(b, name);
    }
    access::label(&audio_scale, "Output volume, percent");
    access::label(&brightness_scale, "Screen brightness, percent");
    pages::keyboard(
        &window,
        &stack,
        action_tx.clone(),
        [
            (&settings, gdk::Key::s),
            (&edit, gdk::Key::e),
            (&session, gdk::Key::p),
            (&audio_link, gdk::Key::a),
            (&desk, gdk::Key::d),
        ],
    );
    window.set_child(Some(&stack));
    GtkWindowExt::set_focus(&window, Some(&focus_btn));

    ControlCenterWidgets {
        tiles,
        time: title,
        date,
        window,
        stack,
        controls,
        picker,
        networks,
        devices,
        wifi_tile,
        bt_tile,
        displays,
        history_count,
        profile_summary,
        display_summary,
        cpu_summary,
        battery_icon,
        laptop_mode,
        battery_level,
        power_empty,
        audio_empty,
        mic_label,
        history,
        recent_apps,
        history_button,
        monitor_link,
        settings_link: settings,
        displays_link,
        session_link: session,
        focus_btn,
        focus_sub,
        privacy_warning,
        dnd_btn,
        dnd_sub,
        audio_sync_guard,
        brightness_sync_guard,
        wifi_btn,
        wifi_icon,
        wifi_sub,
        wifi_enabled_state,
        bt_btn,
        bt_icon,
        bt_sub,
        bt_powered_state,
        caffeine_btn,
        caffeine_sub,
        lid_awake_btn,
        lid_awake_sub,
        audio_value_label,
        audio_mute_btn,
        audio_mute_icon,
        mic_mute_btn,
        mic_mute_icon,
        audio_scale,
        last_sent_volume,
        audio_muted_state,
        sink_toggle_btn,
        sink_icon,
        sink_toggle_label,
        sink_chevron,
        sink_revealer,
        sink_list_box,
        last_sinks: Vec::new(),
        streams_section,
        streams_list_box,
        stream_rows: HashMap::new(),
        last_stream_order: Vec::new(),
        brightness_section,
        brightness_value_label,
        brightness_scale,
        last_sent_brightness,
        power_profile_section,
        power_profile_buttons,
        power_profile_note,
        power_profile_active,
        laptop_section,
        laptop_summary_label,
        laptop_time_label,
        laptop_power_label,
        laptop_docking_label,
        laptop_charge_label,
        laptop_charge_presets_box,
        last_charge_presets: None,
        media_section,
        cover,
        media_title,
        media_artist,
        media_prev_btn,
        media_play_btn,
        media_play_icon,
        media_next_btn,
        logout_btn,
        reboot_btn,
        poweroff_btn,
        confirm_banner,
    }
}

/// GTK repeats Button::activate while Enter is held. Time alone cannot tell
/// auto-repeat from a second confirmation. Track the physical key across
/// focus moves, but leave text entry, mouse and AT-SPI activation untouched.
fn guard_session_keys(window: &ApplicationWindow, actions: [&Button; 3]) {
    let actions = actions.map(|b| b.downgrade());
    let keys = EventControllerKey::new();
    keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
    let held = Rc::new(RefCell::new(HashSet::new()));
    let down = held.clone();
    keys.connect_key_pressed(move |_, key, code, mods| {
        use gdk::Key;
        use glib::Propagation::{Proceed, Stop};
        if !matches!(
            key,
            Key::Return | Key::KP_Enter | Key::space | Key::KP_Space
        ) {
            return Proceed;
        }
        let fresh = down.borrow_mut().insert(code);
        let Some(button) = actions
            .iter()
            .filter_map(|b| b.upgrade())
            .find(|b| b.has_focus())
        else {
            return Proceed;
        };
        if fresh
            && (mods & gtk4::accelerator_get_default_mod_mask()).is_empty()
            && button.is_mapped()
            && button.is_sensitive()
        {
            button.emit_clicked();
        }
        Stop
    });
    let up = held.clone();
    keys.connect_key_released(move |_, _, code, _| {
        up.borrow_mut().remove(&code);
    });
    window.connect_is_active_notify(move |w| {
        if !w.is_active() {
            held.borrow_mut().clear();
        }
    });
    window.add_controller(keys);
}

fn build_session_button(
    icon_name: &str,
    tooltip: &str,
    action: SessionAction,
    inner: Rc<RefCell<ControlCenterInner>>,
) -> Button {
    let content = GtkBox::new(Orientation::Vertical, 3);
    content.set_valign(Align::Center);
    let icon = Image::from_icon_name(icon_name);
    icon.set_pixel_size(SESSION_ICON_SIZE);
    content.append(&icon);
    let label = Label::new(Some(tooltip));
    label.set_ellipsize(pango::EllipsizeMode::End);
    label.set_max_width_chars(9);
    content.append(&label);
    let button = Button::new();
    button.set_child(Some(&content));
    button.add_css_class("cc-session-btn");
    if ConfirmGuard::requires_confirmation(action) {
        button.add_css_class("destructive");
    }
    button.set_has_frame(false);
    access::label(&button, tooltip);
    button.set_tooltip_text(Some(tooltip));

    let weak = Rc::downgrade(&inner);
    button.connect_clicked(move |_| {
        let Some(rc) = weak.upgrade() else {
            return;
        };
        let (prev_timer, hide_plan, dispatch) = {
            let mut st = rc.borrow_mut();
            let now = Instant::now();
            let already_armed = st.confirm_guard.armed_action_at(now) == Some(action);
            match st.confirm_guard.click_at(action, now) {
                // Ignore double-clicks without extending the banner's expiry timer.
                ConfirmOutcome::Armed if already_armed => return,
                ConfirmOutcome::Confirmed => {
                    let tx = st.action_tx.clone();
                    let plan = st.prepare_hide();
                    (None, Some(plan), Some(tx))
                }
                ConfirmOutcome::Armed => {
                    let prev = st.take_confirm_timer();
                    st.sync_confirm_ui();
                    let window = st.confirm_guard.window();
                    let weak_timer = Rc::downgrade(&rc);
                    let source_id = glib::timeout_add_local_once(window, move || {
                        if let Some(rc_inner) = weak_timer.upgrade() {
                            let mut inner_mut = rc_inner.borrow_mut();
                            inner_mut.confirm_timer = None;
                            inner_mut.confirm_guard.disarm();
                            inner_mut.sync_confirm_ui();
                        }
                    });
                    st.confirm_timer = Some(source_id);
                    (prev, None, None)
                }
            }
        };

        if let Some(source_id) = prev_timer {
            source_id.remove();
        }
        if let Some(plan) = hide_plan {
            plan.execute();
        }
        if let Some(tx) = dispatch {
            send_ui_action(&tx, UiAction::Service(ServiceCommand::Session(action)));
        }
    });

    button
}

fn timer_label(end: Instant, now: Instant, local: chrono::DateTime<Local>) -> String {
    let until = local + end.saturating_duration_since(now);
    format!("Until {}", until.format("%H:%M"))
}

fn sync_toggle(
    button: &Button,
    label: &Label,
    active: bool,
    deadline: Option<Instant>,
    detail: Option<&str>,
) {
    set_css_class_active(button, "active", active);
    let timer = deadline
        .filter(|_| active)
        .map(|end| timer_label(end, Instant::now(), Local::now()));
    let text = timer
        .as_deref()
        .or(detail)
        .unwrap_or(if active { "On" } else { "Off" });
    if label.text().as_str() != text {
        label.set_text(text);
        // Orca observes a Button's pressed state but does not speak this
        // change. Report only changes of the focused control, never ticks.
        if button.has_focus() && button.is_mapped() {
            button.announce(text, gtk4::AccessibleAnnouncementPriority::Medium);
        }
    }
    access::pressed(button, active);
}

fn build_quick_tile(
    icon_name: &str,
    title: &str,
    initial_sub: &str,
    end_icon: Option<&str>,
) -> (Button, Image, Label) {
    let content = GtkBox::new(Orientation::Horizontal, 6);
    content.add_css_class("cc-tile-content");
    content.set_valign(Align::Center);

    let icon = Image::from_icon_name(icon_name);
    icon.set_pixel_size(TOGGLE_ICON_SIZE);

    let title_label = Label::new(Some(title));
    title_label.add_css_class("cc-toggle-title");
    title_label.set_ellipsize(pango::EllipsizeMode::End);
    title_label.set_max_width_chars(14);

    let sub_label = Label::new(Some(initial_sub));
    sub_label.add_css_class("cc-toggle-sub");
    sub_label.set_ellipsize(pango::EllipsizeMode::End);
    sub_label.set_max_width_chars(12);
    sub_label.set_single_line_mode(true);

    content.append(&icon);
    let captions = GtkBox::new(Orientation::Vertical, 2);
    title_label.set_xalign(0.0);
    sub_label.set_halign(Align::Start);
    captions.set_hexpand(true);
    captions.append(&title_label);
    captions.append(&sub_label);
    content.append(&captions);
    if let Some(name) = end_icon {
        content.append(&Image::from_icon_name(name));
    }

    let button = Button::new();
    button.set_child(Some(&content));
    button.set_has_frame(false);
    button.add_css_class("cc-toggle");
    access::label(&button, title);
    button.update_relation(&[gtk4::accessible::Relation::DescribedBy(&[
        sub_label.upcast_ref()
    ])]);
    (button, icon, sub_label)
}

fn rebuild_sink_list(
    container: &GtkBox,
    sinks: &[AudioSinkView],
    action_tx: &async_channel::Sender<UiAction>,
) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }

    for sink in sinks {
        let row = GtkBox::new(Orientation::Horizontal, 6);
        let mark = Image::from_icon_name(if sink.is_active {
            "object-select-symbolic"
        } else {
            sink.icon_name
        });
        mark.set_pixel_size(14);
        mark.set_opacity(if sink.is_active { 1.0 } else { 0.65 });

        let label = Label::new(Some(&sink.description));
        label.set_halign(Align::Start);
        label.set_hexpand(true);
        label.set_single_line_mode(true);
        label.set_ellipsize(pango::EllipsizeMode::End);
        label.set_max_width_chars(24);

        row.append(&mark);
        row.append(&label);

        if sink.is_active {
            let badge = Label::new(Some("Active"));
            badge.add_css_class("cc-sink-badge");
            badge.set_halign(Align::End);
            badge.set_valign(Align::Center);
            badge.set_single_line_mode(true);
            row.append(&badge);
        }

        let btn = Button::new();
        btn.set_child(Some(&row));
        btn.set_has_frame(false);
        btn.add_css_class("cc-sink-item");
        set_css_class_active(&btn, "active", sink.is_active);
        access::label(&btn, &sink.description);
        access::pressed(&btn, sink.is_active);
        btn.set_tooltip_text(Some(&sink.description));

        let tx = action_tx.clone();
        let sink_name = sink.name.clone();
        let already_active = sink.is_active;
        btn.connect_clicked(move |_| {
            if !already_active {
                send_ui_action(
                    &tx,
                    UiAction::Service(ServiceCommand::SetDefaultSink(sink_name.clone())),
                );
            }
        });

        container.append(&btn);
    }
}

fn build_stream_row(
    stream: &AudioStreamView,
    upper_vol: f64,
    action_tx: &async_channel::Sender<UiAction>,
) -> StreamRowWidgets {
    let container = GtkBox::new(Orientation::Vertical, 2);
    container.add_css_class("cc-stream-row");

    let header = GtkBox::new(Orientation::Horizontal, 6);
    let titles = GtkBox::new(Orientation::Vertical, 0);
    titles.set_hexpand(true);

    let title_label = Label::new(Some(&stream.title));
    title_label.add_css_class("cc-stream-title");
    title_label.set_halign(Align::Start);
    title_label.set_xalign(0.0);
    title_label.set_single_line_mode(true);
    title_label.set_ellipsize(pango::EllipsizeMode::End);
    title_label.set_max_width_chars(24);
    title_label.set_tooltip_text(Some(&stream.title));
    titles.append(&title_label);

    let subtitle_label = Label::new(stream.subtitle.as_deref());
    subtitle_label.add_css_class("cc-stream-sub");
    subtitle_label.set_halign(Align::Start);
    subtitle_label.set_xalign(0.0);
    subtitle_label.set_single_line_mode(true);
    subtitle_label.set_ellipsize(pango::EllipsizeMode::End);
    subtitle_label.set_max_width_chars(26);
    subtitle_label.set_visible(stream.subtitle.is_some());
    subtitle_label.set_tooltip_text(stream.subtitle.as_deref());
    titles.append(&subtitle_label);

    let value_label = Label::new(Some(&stream.value_text));
    value_label.add_css_class("cc-stream-value");
    value_label.set_halign(Align::End);
    value_label.set_valign(Align::Center);
    value_label.set_single_line_mode(true);

    header.append(&titles);
    header.append(&value_label);

    let controls = GtkBox::new(Orientation::Horizontal, 6);
    let mute_icon = Image::from_icon_name(stream.mute_icon);
    mute_icon.set_pixel_size(14);
    let mute_btn = build_icon_button(&mute_icon, &["cc-icon-btn"]);
    access::label(&mute_btn, &format!("Mute {}", stream.title));
    access::pressed(&mute_btn, stream.muted);
    set_css_class_active(&mute_btn, "muted", stream.muted);
    mute_btn.set_tooltip_text(Some(if stream.muted {
        "Unmute application"
    } else {
        "Mute application"
    }));
    {
        let tx = action_tx.clone();
        let index = stream.index;
        mute_btn.connect_clicked(move |_| {
            send_ui_action(
                &tx,
                UiAction::Service(ServiceCommand::ToggleStreamMute(index)),
            );
        });
    }

    let sync_guard = SliderSyncGuard::new();
    let scale = Scale::with_range(Orientation::Horizontal, 0.0, upper_vol, 1.0);
    access::label(&scale, &format!("{} volume, percent", stream.title));
    scale.add_css_class("cc-slider");
    scale.set_draw_value(false);
    scale.set_hexpand(true);
    scale.set_valign(Align::Center);
    let initial = f64::from(stream.volume_percent).clamp(0.0, upper_vol);
    sync_guard.run_programmatic(|| {
        scale.set_value(initial);
    });
    let last_sent_volume = Rc::new(Cell::new(Some(initial.round() as u16)));
    let muted_state = Rc::new(Cell::new(stream.muted));

    {
        let guard = sync_guard.clone();
        let tx = action_tx.clone();
        let last_sent = Rc::clone(&last_sent_volume);
        let muted = Rc::clone(&muted_state);
        let val_lbl = value_label.clone();
        let index = stream.index;
        scale.connect_value_changed(move |s| {
            guard.on_user_change(|| {
                let pct = s.value().round().clamp(0.0, f64::from(u16::MAX)) as u16;
                if !muted.get() {
                    val_lbl.set_text(&format!("{pct}%"));
                }
                if last_sent.get() != Some(pct) {
                    last_sent.set(Some(pct));
                    send_ui_action(
                        &tx,
                        UiAction::Service(ServiceCommand::SetStreamVolume {
                            index,
                            percent: pct,
                        }),
                    );
                }
            });
        });
    }
    attach_slider_drag_guard(&scale, sync_guard.clone(), {
        let scale_weak = scale.downgrade();
        let last_sent = Rc::clone(&last_sent_volume);
        let muted = Rc::clone(&muted_state);
        let val_lbl = value_label.clone();
        move |deferred_value| {
            if let Some(s) = scale_weak.upgrade() {
                let adj = s.adjustment();
                let clamped = deferred_value.clamp(adj.lower(), adj.upper());
                let pct = clamped.round() as u16;
                s.set_value(clamped);
                last_sent.set(Some(pct));
                if muted.get() {
                    val_lbl.set_text("Muted");
                } else {
                    val_lbl.set_text(&format!("{pct}%"));
                }
            }
        }
    });

    controls.append(&mute_btn);
    controls.append(&scale);
    container.append(&header);
    container.append(&controls);

    StreamRowWidgets {
        container,
        title_label,
        subtitle_label,
        value_label,
        mute_btn,
        mute_icon,
        scale,
        sync_guard,
        last_sent_volume,
        muted_state,
    }
}

fn sync_stream_rows(
    section: &GtkBox,
    list_box: &GtkBox,
    rows: &mut HashMap<u32, StreamRowWidgets>,
    last_order: &mut Vec<u32>,
    streams: &[AudioStreamView],
    upper_vol: f64,
    action_tx: &async_channel::Sender<UiAction>,
) {
    if streams.is_empty() {
        for (_, row) in rows.drain() {
            row.sync_guard.cancel_drag();
            list_box.remove(&row.container);
        }
        last_order.clear();
        section.set_visible(false);
        return;
    }

    section.set_visible(true);
    let live_ids: HashSet<u32> = streams.iter().map(|s| s.index).collect();
    let stale_ids: Vec<u32> = rows
        .keys()
        .copied()
        .filter(|id| !live_ids.contains(id))
        .collect();
    for id in stale_ids {
        if let Some(row) = rows.remove(&id) {
            row.sync_guard.cancel_drag();
            list_box.remove(&row.container);
        }
    }

    for stream in streams {
        if let Some(row) = rows.get(&stream.index) {
            row.title_label.set_text(&stream.title);
            row.title_label.set_tooltip_text(Some(&stream.title));
            match &stream.subtitle {
                Some(sub) => {
                    row.subtitle_label.set_text(sub);
                    row.subtitle_label.set_tooltip_text(Some(sub));
                    row.subtitle_label.set_visible(true);
                }
                None => {
                    row.subtitle_label.set_text("");
                    row.subtitle_label.set_tooltip_text(None);
                    row.subtitle_label.set_visible(false);
                }
            }
            row.mute_icon.set_icon_name(Some(stream.mute_icon));
            access::label(&row.scale, &format!("{} volume, percent", stream.title));
            access::label(&row.mute_btn, &format!("Mute {}", stream.title));
            access::pressed(&row.mute_btn, stream.muted);
            set_css_class_active(&row.mute_btn, "muted", stream.muted);
            row.mute_btn.set_tooltip_text(Some(if stream.muted {
                "Unmute application"
            } else {
                "Mute application"
            }));
            row.muted_state.set(stream.muted);

            row.sync_guard.run_programmatic(|| {
                if (row.scale.adjustment().upper() - upper_vol).abs() > f64::EPSILON {
                    row.scale.set_range(0.0, upper_vol);
                }
            });
            let clamped = f64::from(stream.volume_percent).clamp(0.0, upper_vol);
            let applied = row.sync_guard.apply_external_value(clamped, |val| {
                row.scale.set_value(val);
                row.last_sent_volume.set(Some(val.round() as u16));
            });
            if stream.muted {
                row.value_label.set_text("Muted");
            } else if applied {
                row.value_label.set_text(&stream.value_text);
            } else if row.value_label.text() == "Muted" {
                let pct = row.scale.value().round().clamp(0.0, upper_vol) as u16;
                row.value_label.set_text(&format!("{pct}%"));
            }
        } else {
            let row = build_stream_row(stream, upper_vol, action_tx);
            list_box.append(&row.container);
            rows.insert(stream.index, row);
        }
    }

    let next_order: Vec<u32> = streams.iter().map(|s| s.index).collect();
    if *last_order != next_order {
        let mut prev: Option<&GtkBox> = None;
        for id in &next_order {
            if let Some(row) = rows.get(id) {
                list_box.reorder_child_after(&row.container, prev);
                prev = Some(&row.container);
            }
        }
        *last_order = next_order;
    }
}

fn rebuild_charge_limit_presets(
    container: &GtkBox,
    presets: &[u8],
    current: Option<&ChargeLimitState>,
    action_tx: &async_channel::Sender<UiAction>,
) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }

    let Some(current) = current else { return };
    for &preset in presets {
        let is_current = current.end_threshold_percent == preset;
        let expected = current.clone();
        let label = Label::new(Some(&format!("{preset}%")));
        label.add_css_class("cc-toggle-title");
        label.set_halign(Align::Center);
        let btn = Button::new();
        btn.set_child(Some(&label));
        btn.set_has_frame(false);
        btn.add_css_class("cc-toggle");
        set_css_class_active(&btn, "active", is_current);
        access::label(&btn, &format!("Battery charge limit · {preset}%"));
        access::pressed(&btn, is_current);
        btn.set_sensitive(!is_current);
        btn.set_tooltip_text(Some(&format!(
            "Set battery charge stop threshold to {preset}%"
        )));

        let tx = action_tx.clone();
        btn.connect_clicked(move |_| {
            send_ui_action(
                &tx,
                UiAction::Service(ServiceCommand::SetChargeLimit {
                    expected: expected.clone(),
                    percent: preset,
                }),
            );
        });
        container.append(&btn);
    }
}

struct CalendarWidgets {
    window: ApplicationWindow,
    date_label: Label,
    calendar: Calendar,
    _reminders: Rc<crate::reminders::View>,
}

struct CalendarInner {
    app: Application,
    backdrop: PopupBackdrop,
    bar_width: u32,
    open: bool,
    date_sync: CalendarDateSync,
    widgets: Option<CalendarWidgets>,
}

fn hide_calendar_inner(inner: &Rc<RefCell<CalendarInner>>) {
    let plan = inner.borrow_mut().prepare_hide();
    plan.execute();
}

impl CalendarInner {
    fn prepare_hide(&mut self) -> PopupHidePlan {
        let window = self.widgets.take().map(|w| w.window);
        let backdrop = if std::mem::replace(&mut self.open, false) {
            Some(self.backdrop.clone())
        } else {
            None
        };
        PopupHidePlan {
            window,
            backdrop,
            confirm_timer: None,
        }
    }

    fn refresh_today(&mut self) {
        let Some(widgets) = &self.widgets else {
            return;
        };
        let now = Local::now();
        let today = (now.year(), now.month(), now.day());
        self.date_sync.reset_to_today(today);
        widgets.date_label.set_text(&crate::reminders::local_date(
            now.date_naive(),
            "%A, %d %B %Y",
        ));
        select_calendar_date(&widgets.calendar, now.year(), now.month0(), now.day());
    }

    fn refresh_clock_tick(&mut self) {
        let Some(widgets) = &self.widgets else {
            return;
        };
        let now = Local::now();
        widgets.date_label.set_text(&crate::reminders::local_date(
            now.date_naive(),
            "%A, %d %B %Y",
        ));
        let today = (now.year(), now.month(), now.day());
        if self.date_sync.on_clock_tick(today) {
            select_calendar_date(&widgets.calendar, now.year(), now.month0(), now.day());
        }
    }
}

fn select_calendar_date(calendar: &Calendar, year: i32, month0: u32, day: u32) {
    calendar.set_day(1);
    calendar.set_year(year);
    calendar.set_month(month0 as i32);
    calendar.set_day(day as i32);
}

/// Anchored, lazy-created Calendar popup (`Left | Top`, `Layer::Overlay`).
#[derive(Clone)]
pub struct CalendarPopup {
    pub(crate) reminders: Rc<crate::reminders::Controller>,
    inner: Rc<RefCell<CalendarInner>>,
}

impl CalendarPopup {
    /// Creates a lazy [`CalendarPopup`] without allocating any GTK window until first open.
    #[must_use]
    pub fn new(
        app: &Application,
        backdrop: PopupBackdrop,
        bar_width: u32,
        runtime: tokio::runtime::Handle,
        client: rusti_services::notifications::NotificationClient,
    ) -> Self {
        let popup = Self {
            reminders: crate::reminders::Controller::new(runtime, client),
            inner: Rc::new(RefCell::new(CalendarInner {
                app: app.clone(),
                backdrop: backdrop.clone(),
                bar_width,
                open: false,
                date_sync: CalendarDateSync::new(),
                widgets: None,
            })),
        };

        let weak_inner = Rc::downgrade(&popup.inner);
        backdrop.register_dismiss(Rc::new(move || {
            if let Some(inner) = weak_inner.upgrade() {
                hide_calendar_inner(&inner);
            }
        }));

        popup
    }

    /// Returns `true` when the Calendar popup is currently open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.inner.borrow().open
    }

    pub(crate) fn follow_dock(&self, bar: &crate::bar::BarWindow) {
        let inner = self.inner.borrow();
        if inner.open
            && inner.bar_width == 0
            && let Some(w) = &inner.widgets
        {
            bar.follow_dock(&w.window, crate::bar::ember::Kind::System, &inner.backdrop);
        }
    }

    /// Repositions the panel after the bar layout changes.
    pub fn set_bar_width(&self, bar_width: u32) {
        let mut inner = self.inner.borrow_mut();
        inner.bar_width = bar_width;
        if let Some(widgets) = &inner.widgets
            && widgets.window.is_layer_window()
        {
            anchor_panel(&widgets.window, bar_width, false);
        }
    }

    pub(crate) fn open_monitor(&self) -> Option<gdk::Monitor> {
        let inner = self.inner.borrow();
        let window = &inner.widgets.as_ref()?.window;
        if inner.open && window.is_layer_window() {
            window.monitor()
        } else {
            None
        }
    }

    /// Explicitly refreshes the header date and resets the calendar selection to today.
    pub fn refresh_today(&self) {
        self.inner.borrow_mut().refresh_today();
    }

    /// Updates the calendar header on periodic minute ticks and only reselects today when
    /// the local calendar date actually changed (midnight rollover or wake from sleep).
    pub fn refresh_clock_tick(&self) {
        self.inner.borrow_mut().refresh_clock_tick();
    }

    /// Toggles the Calendar popup, lazily constructing its window on first open
    /// and presenting the transparent backdrop BEFORE the popup surface.
    pub fn toggle(&self, monitor: Option<&gdk::Monitor>) {
        if self.is_open() {
            self.hide();
            return;
        }

        let (backdrop, window) = {
            let mut inner = self.inner.borrow_mut();
            if inner.widgets.is_none() {
                let widgets = build_calendar_widgets(
                    &inner.app,
                    inner.bar_width,
                    Rc::clone(&self.inner),
                    &self.reminders,
                );
                inner.widgets = Some(widgets);
            }
            inner.refresh_today();
            inner.open = true;

            let win = inner.widgets.as_ref().map(|w| w.window.clone());
            if let Some(w) = &win
                && w.is_layer_window()
            {
                anchor_panel(w, inner.bar_width, false);
                if let Some(mon) = monitor
                    && let Some(viewport) = w.child().and_downcast::<gtk4::ScrolledWindow>()
                {
                    let available = panel_height(mon, inner.bar_width);
                    if available < 530 {
                        w.add_css_class("calendar-compact");
                    } else {
                        w.remove_css_class("calendar-compact");
                    }
                    viewport.set_max_content_height(available);
                }
                if let Some(mon) = monitor
                    && !w.is_visible()
                {
                    w.set_monitor(Some(mon));
                }
            }
            (inner.backdrop.clone(), win)
        };

        // Present transparent backdrop BEFORE the popup so the popup always maps on top.
        backdrop.show(monitor);
        if let Some(win) = window {
            if self.inner.borrow().bar_width == 0 {
                crate::bar::ember::reveal::prepare_panel(&win);
            }
            win.present();
        }
    }

    /// Hides the Calendar popup and its shared backdrop.
    pub fn hide(&self) {
        hide_calendar_inner(&self.inner);
    }

    /// Destroys the lazily created GTK window on daemon shutdown.
    pub fn shutdown(&self) {
        let window = {
            let mut inner = self.inner.borrow_mut();
            inner.open = false;
            inner.widgets.take().map(|w| w.window)
        };
        if let Some(win) = window {
            win.destroy();
        }
    }
}

fn build_calendar_widgets(
    app: &Application,
    bar_width: u32,
    inner: Rc<RefCell<CalendarInner>>,
    reminders: &Rc<crate::reminders::Controller>,
) -> CalendarWidgets {
    let window = ApplicationWindow::builder()
        .application(app)
        .decorated(false)
        .resizable(false)
        .build();
    window.set_title(Some("Rusti Calendar"));
    window.add_css_class("rusti-calendar");
    let width = if bar_width == 0 {
        350
    } else {
        CALENDAR_WIDTH_PX
    };
    window.set_default_size(width, -1);

    if gtk4_layer_shell::is_supported() {
        window.init_layer_shell();
        window.set_namespace(Some("rusti-popup"));
        window.set_layer(Layer::Overlay);
        window.set_keyboard_mode(KeyboardMode::OnDemand);
        window.set_exclusive_zone(-1);
        anchor_panel(&window, bar_width, false);
    }

    attach_escape_and_close_handlers(&window, {
        let weak = Rc::downgrade(&inner);
        move || {
            if let Some(rc) = weak.upgrade() {
                hide_calendar_inner(&rc);
            }
        }
    });

    let root = GtkBox::new(Orientation::Vertical, 8);
    root.add_css_class("calendar-root");
    root.add_css_class("rusti-popup");
    root.set_size_request(width, -1);

    let header = GtkBox::new(Orientation::Horizontal, 6);
    let date_label = Label::new(None);
    date_label.add_css_class("calendar-date-header");
    date_label.set_halign(Align::Start);
    date_label.set_hexpand(true);
    date_label.set_ellipsize(pango::EllipsizeMode::End);
    date_label.set_max_width_chars(28);

    let today_btn = Button::with_label("Today");
    today_btn.set_has_frame(false);
    today_btn.add_css_class("calendar-today-btn");
    {
        let weak = Rc::downgrade(&inner);
        today_btn.connect_clicked(move |_| {
            if let Some(rc) = weak.upgrade() {
                rc.borrow_mut().refresh_today();
            }
        });
    }

    header.append(&date_label);
    header.append(&today_btn);

    let calendar = Calendar::new();
    calendar.add_css_class("rusti-calendar-widget");
    access::label(&calendar, "Calendar date");
    calendar.set_show_heading(true);
    calendar.set_show_day_names(true);

    root.append(&header);
    root.append(&calendar);
    let view = crate::reminders::View::attach(reminders, &root, &calendar);
    if bar_width == 0 {
        let scroll = gtk4::ScrolledWindow::builder()
            .child(&root)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vscrollbar_policy(gtk4::PolicyType::Automatic)
            .propagate_natural_height(true)
            .max_content_height(600)
            .build();
        window.set_child(Some(&scroll));
    } else {
        window.set_child(Some(&root));
    }

    CalendarWidgets {
        _reminders: view,
        window,
        date_label,
        calendar,
    }
}

/// Manages a single active `com.canonical.dbusmenu` [`Popover`] parented to a bar's
/// stable root container so live tray button rebuilds never detach an open menu.
pub struct TrayMenuHost {
    active_popover: Rc<RefCell<Option<Popover>>>,
    generation: Rc<Cell<u64>>,
}

impl Default for TrayMenuHost {
    fn default() -> Self {
        Self::new()
    }
}

impl TrayMenuHost {
    /// Creates an empty [`TrayMenuHost`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            active_popover: Rc::new(RefCell::new(None)),
            generation: Rc::new(Cell::new(0)),
        }
    }

    /// Advances the request generation counter, invalidating any in-flight async menu fetches.
    pub fn next_generation(&self) -> u64 {
        let next = self.generation.get().wrapping_add(1);
        self.generation.set(next);
        next
    }

    /// Returns the latest request generation number.
    #[must_use]
    pub fn current_generation(&self) -> u64 {
        self.generation.get()
    }

    /// Closes and unparents any active tray menu popover and invalidates pending fetches.
    pub fn close(&self) {
        let _ = self.next_generation();
        self.clear_active_popover();
    }

    fn clear_active_popover(&self) {
        take_and_run(&self.active_popover, |popover| {
            popover.popdown();
            if popover.parent().is_some() {
                popover.unparent();
            }
        });
    }

    /// Displays `items` for `item_id` inside a [`Popover`] parented to `stable_parent`
    /// and anchored at `pointing_to`, replacing any previously open tray menu.
    pub fn show(
        &self,
        stable_parent: &gtk4::Widget,
        pointing_to: Option<gdk::Rectangle>,
        item_id: &str,
        items: &[TrayMenuItem],
        action_tx: &async_channel::Sender<UiAction>,
    ) {
        self.clear_active_popover();

        let menu_box = GtkBox::new(Orientation::Vertical, 2);
        menu_box.add_css_class("tray-menu-box");
        menu_box.set_size_request(TRAY_MENU_MIN_WIDTH_PX, -1);

        let popover = Popover::new();
        popover.set_has_arrow(false);
        popover.set_autohide(true);
        popover.set_position(if stable_parent.has_css_class("ember-stage") {
            PositionType::Top
        } else {
            PositionType::Right
        });
        popover.add_css_class("rusti-tray-menu");

        let rendered_count =
            populate_tray_menu_box(&menu_box, items, item_id, action_tx, &popover, 0);
        if rendered_count == 0 {
            tracing::debug!(item_id = %item_id, "tray item returned empty DBusMenu; skipping popover");
            return;
        }

        popover.set_child(Some(&menu_box));
        popover.set_parent(stable_parent);
        if let Some(rect) = pointing_to {
            popover.set_pointing_to(Some(&rect));
        }

        let active_slot = Rc::clone(&self.active_popover);
        popover.connect_closed(move |pop| {
            let removed = {
                let mut slot = active_slot.borrow_mut();
                if slot.as_ref().is_some_and(|cur| cur == pop) {
                    slot.take()
                } else {
                    None
                }
            };
            drop(removed);
            let pop_clone = pop.clone();
            glib::idle_add_local_once(move || {
                if !pop_clone.is_visible() && pop_clone.parent().is_some() {
                    pop_clone.unparent();
                }
            });
        });

        *self.active_popover.borrow_mut() = Some(popover.clone());
        crate::bar::keyboard::show_menu(&popover);
    }
}

fn populate_tray_menu_box(
    container: &GtkBox,
    items: &[TrayMenuItem],
    item_id: &str,
    action_tx: &async_channel::Sender<UiAction>,
    popover: &Popover,
    depth: usize,
) -> usize {
    if depth >= MAX_MENU_RENDER_DEPTH {
        return 0;
    }

    let mut count = 0usize;
    for entry in items {
        if !entry.visible {
            continue;
        }

        if entry.is_separator {
            let sep = Separator::new(Orientation::Horizontal);
            sep.add_css_class("tray-menu-separator");
            container.append(&sep);
            continue;
        }

        let clean_label = strip_dbusmenu_mnemonic(&entry.label);
        let has_visible_submenu = entry.children.iter().any(|c| c.visible && !c.is_separator);

        if has_visible_submenu && depth + 1 < MAX_MENU_RENDER_DEPTH {
            let sub_box = GtkBox::new(Orientation::Vertical, 2);
            sub_box.add_css_class("tray-submenu-box");
            let child_count = populate_tray_menu_box(
                &sub_box,
                &entry.children,
                item_id,
                action_tx,
                popover,
                depth + 1,
            );
            if child_count == 0 {
                continue;
            }

            let revealer = Revealer::new();
            revealer.set_transition_type(RevealerTransitionType::SlideDown);
            revealer.set_transition_duration(crate::motion::duration());
            revealer.set_reveal_child(false);
            revealer.set_child(Some(&sub_box));

            let row = GtkBox::new(Orientation::Horizontal, 6);
            let label = Label::new(Some(&clean_label));
            label.set_halign(Align::Start);
            label.set_hexpand(true);
            label.set_ellipsize(pango::EllipsizeMode::End);
            label.set_max_width_chars(34);
            let chevron = Image::from_icon_name("pan-end-symbolic");
            chevron.set_pixel_size(14);
            row.append(&label);
            row.append(&chevron);

            let btn = Button::new();
            btn.set_child(Some(&row));
            btn.set_has_frame(false);
            btn.set_sensitive(entry.enabled);
            btn.add_css_class("tray-menu-item");
            btn.add_css_class("tray-submenu-toggle");
            access::label(&btn, &clean_label);
            btn.update_state(&[gtk4::accessible::State::Expanded(Some(false))]);

            let rev_clone = revealer.clone();
            let chev_clone = chevron.clone();
            btn.connect_clicked(move |b| {
                let next = !rev_clone.reveals_child();
                b.update_state(&[gtk4::accessible::State::Expanded(Some(next))]);
                rev_clone.set_reveal_child(next);
                chev_clone.set_icon_name(Some(if next {
                    "pan-down-symbolic"
                } else {
                    "pan-end-symbolic"
                }));
            });

            container.append(&btn);
            container.append(&revealer);
            count += 1;
            continue;
        }

        let row = GtkBox::new(Orientation::Horizontal, 6);
        if let Some(toggle_kind) = entry.toggle_type.as_deref() {
            let checked = entry.toggle_state == Some(1);
            let icon_name = match (toggle_kind, checked) {
                ("radio", true) => Some("radio-checked-symbolic"),
                ("radio", false) => Some("radio-symbolic"),
                ("checkmark", true) => Some("object-select-symbolic"),
                _ => None,
            };
            if let Some(name) = icon_name {
                let mark = Image::from_icon_name(name);
                mark.set_pixel_size(14);
                row.append(&mark);
            }
        }

        let label = Label::new(Some(&clean_label));
        label.set_halign(Align::Start);
        label.set_hexpand(true);
        label.set_ellipsize(pango::EllipsizeMode::End);
        label.set_max_width_chars(36);
        row.append(&label);

        let btn = Button::new();
        btn.set_child(Some(&row));
        btn.set_has_frame(false);
        btn.set_sensitive(entry.enabled);
        btn.add_css_class("tray-menu-item");

        let tx = action_tx.clone();
        access::label(&btn, &clean_label);
        if let Some(state) = entry.toggle_state.filter(|s| matches!(s, 0 | 1)) {
            access::pressed(&btn, state == 1);
        }
        let item_id_owned = item_id.to_owned();
        let menu_item_id = entry.id;
        let pop_weak = popover.downgrade();
        btn.connect_clicked(move |_| {
            if let Some(pop) = pop_weak.upgrade() {
                pop.popdown();
            }
            send_ui_action(
                &tx,
                UiAction::Service(ServiceCommand::TrayClickMenuItem {
                    item_id: item_id_owned.clone(),
                    menu_item_id,
                }),
            );
        });

        container.append(&btn);
        count += 1;
    }

    count
}

pub(crate) fn attach_escape_and_close_handlers(
    window: &ApplicationWindow,
    on_close: impl Fn() + 'static,
) {
    let on_close = Rc::new(on_close);

    let key_ctrl = EventControllerKey::new();
    let close_for_key = Rc::clone(&on_close);
    key_ctrl.connect_key_pressed(move |ctrl, key, _keycode, _mods| {
        if ctrl
            .widget()
            .is_some_and(|win| win.has_css_class("leaving"))
        {
            return glib::Propagation::Stop;
        }
        if key == gdk::Key::Escape {
            if let Some(win) = ctrl.widget().filter(|w| w.has_css_class("ember-key-visit")) {
                win.add_css_class("ember-escape");
            }
            close_for_key();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    window.add_controller(key_ctrl);

    window.connect_close_request(move |win| {
        if !win.has_css_class("leaving") {
            on_close();
        }
        glib::Propagation::Stop
    });
}

fn build_section_label(text: &str) -> Label {
    let label = Label::new(Some(text));
    label.add_css_class("cc-section-title");
    label.set_halign(Align::Start);
    label
}

fn build_icon_button(icon: &Image, classes: &[&str]) -> Button {
    let button = Button::new();
    button.set_child(Some(icon));
    button.set_has_frame(false);
    for class in classes {
        button.add_css_class(class);
    }
    button
}

fn set_css_class_active(widget: &impl IsA<gtk4::Widget>, class: &str, active: bool) {
    if active {
        widget.add_css_class(class);
    } else {
        widget.remove_css_class(class);
    }
}

fn take_and_run<T>(slot: &RefCell<Option<T>>, f: impl FnOnce(T)) {
    let taken = slot.borrow_mut().take();
    if let Some(value) = taken {
        f(value);
    }
}

fn attach_slider_drag_guard(
    scale: &Scale,
    guard: SliderSyncGuard,
    apply_deferred: impl Fn(f64) + 'static,
) {
    // Observe GtkRange's own "dragging" CSS class (added on press/drag start, removed on
    // release/cancel) rather than attaching a competing GestureClick that GtkRange denies.
    scale.connect_notify_local(Some("css-classes"), move |scale, _pspec| {
        let _ = guard.sync_dragging_class(scale.has_css_class("dragging"), &apply_deferred);
    });
}

fn send_ui_action(tx: &async_channel::Sender<UiAction>, action: UiAction) {
    if let Err(err) = tx.try_send(action) {
        tracing::warn!(error = %err, "failed to queue UI action from popup widget");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timers_follow_awake_duration_across_short_and_long_clock_jumps() {
        let now = Instant::now();
        let end = now + Duration::from_secs(900);
        let wall = chrono::DateTime::parse_from_rfc3339("2026-01-10T09:00:00Z")
            .expect("date")
            .with_timezone(&Local);
        for jump in [60, 3600, -3600] {
            let after = wall + chrono::Duration::seconds(jump);
            assert_eq!(
                timer_label(end, now, after),
                format!(
                    "Until {}",
                    (after + chrono::Duration::minutes(15)).format("%H:%M")
                )
            );
        }
    }

    #[test]
    fn test_take_and_run_drops_refmut_before_reentrant_callback() {
        let slot: Rc<RefCell<Option<&'static str>>> = Rc::new(RefCell::new(Some("active-popover")));
        let slot_for_cb = Rc::clone(&slot);
        let mut saw_value = None;
        let mut reentrant_cleared = false;

        // Mirrors GTK emitting `closed` synchronously inside `popover.popdown()`:
        // the callback re-borrows `slot` mutably, which would panic if RefMut were still held.
        take_and_run(&slot, |value| {
            saw_value = Some(value);
            let mut inner = slot_for_cb.borrow_mut();
            assert!(inner.is_none());
            *inner = None;
            reentrant_cleared = true;
        });

        assert_eq!(saw_value, Some("active-popover"));
        assert!(reentrant_cleared);
        assert!(slot.borrow().is_none());
    }
}
