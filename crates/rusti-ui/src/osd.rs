//! Click-through GTK4 layer-shell on-screen display (OSD) pill and headless
//! payload projections for audio and backlight controls.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Image, Label, Orientation, ProgressBar,
    cairo, gdk, glib, pango,
};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use rusti_core::control::OsdAction;
use rusti_services::{ServiceCommand, ServicesState};

const OSD_BOTTOM_MARGIN_PX: i32 = 64;
const OSD_ICON_SIZE: i32 = 18;
const OSD_MIN_WIDTH_PX: i32 = 220;
const OSD_PROGRESS_WIDTH_PX: i32 = 116;
const OSD_PROGRESS_HEIGHT_PX: i32 = 6;
const OSD_MIN_TIMEOUT_MS: u64 = 100;
const OSD_MAX_TIMEOUT_MS: u64 = 15_000;

type TickSlot = Rc<RefCell<Option<(u64, gtk4::TickCallbackId)>>>;

/// Logical control domain shown in the on-screen display pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsdDomain {
    /// Default audio output sink volume or mute status.
    AudioOutput,
    /// Default microphone mute status.
    Microphone,
    /// Display backlight brightness level.
    Backlight,
}

/// Returns the [`OsdDomain`] associated with `action`.
#[must_use]
pub const fn osd_action_domain(action: OsdAction) -> OsdDomain {
    match action {
        OsdAction::VolumeUp | OsdAction::VolumeDown | OsdAction::VolumeMute => {
            OsdDomain::AudioOutput
        }
        OsdAction::MicMute => OsdDomain::Microphone,
        OsdAction::BrightnessUp | OsdAction::BrightnessDown => OsdDomain::Backlight,
    }
}

/// Visibility phase of the on-screen display overlay.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OsdVisibility {
    /// Hidden and unmapped; no timers or frame callbacks remain active.
    #[default]
    Hidden,
    /// Actively visible and displaying the latest value.
    Visible,
    /// Playing the exit transition before hiding; frame callbacks are already stopped.
    Leaving,
}

/// Concrete progress-bar action planned by [`OsdSessionState::plan_show`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ProgressPlan {
    /// Hide the progress bar (`payload.fraction` is `None`).
    Hide,
    /// Snap immediately to `fraction` without registering a frame callback.
    Snap(f64),
    /// Smoothly interpolate from `from` to `to` over `duration_ms` with `generation`.
    Animate {
        from: f64,
        to: f64,
        duration_ms: u32,
        generation: u64,
    },
}

/// Outcome of showing a payload on the OSD, driving GTK widget updates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShowPlan {
    /// `true` when opening from `Hidden` or reopening during `Leaving`.
    pub reopening: bool,
    /// Progress-bar update to apply (`Hide`, `Snap`, or `Animate`).
    pub progress: ProgressPlan,
}

/// Outcome of advancing a scheduled progress tick callback.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TickStep {
    /// Stale or cancelled callback generation; stop immediately without modifying widgets.
    Ignore,
    /// Update progress to `value` and continue receiving frame callbacks.
    Continue(f64),
    /// Apply final exact `value` and stop the frame callback.
    Finish(f64),
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ActiveAnimation {
    from: f64,
    to: f64,
    duration_ms: u32,
    generation: u64,
}

/// Headless lifecycle state for [`OsdOverlay`], coordinating rapid updates,
/// direction reversals, domain switches, dismissal, reopening, and tick-callback cleanup.
#[derive(Debug, Clone, Default)]
pub struct OsdSessionState {
    visibility: OsdVisibility,
    active_action: Option<OsdAction>,
    active_domain: Option<OsdDomain>,
    current_fraction: Option<f64>,
    target_fraction: Option<f64>,
    tick_active: bool,
    tick_generation: u64,
    active_anim: Option<ActiveAnimation>,
}

impl OsdSessionState {
    /// Creates an initially hidden [`OsdSessionState`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the current visibility phase.
    #[must_use]
    pub fn visibility(&self) -> OsdVisibility {
        self.visibility
    }

    /// Returns the active [`OsdAction`] while the OSD is accepting live refreshes.
    #[must_use]
    pub fn active_action(&self) -> Option<OsdAction> {
        self.active_action
    }

    /// Returns the active [`OsdDomain`] while visible or leaving.
    #[must_use]
    pub fn active_domain(&self) -> Option<OsdDomain> {
        self.active_domain
    }

    /// Returns the current displayed progress fraction, if any.
    #[must_use]
    pub fn displayed_fraction(&self) -> Option<f64> {
        self.current_fraction
    }

    /// Returns the latest target progress fraction, if any.
    #[must_use]
    pub fn target_fraction(&self) -> Option<f64> {
        self.target_fraction
    }

    /// Returns `true` when a progress frame callback is expected to be active.
    #[must_use]
    pub fn tick_active(&self) -> bool {
        self.tick_active
    }

    /// Returns the monotonically increasing tick generation counter.
    #[must_use]
    pub fn tick_generation(&self) -> u64 {
        self.tick_generation
    }

    /// Plans how to present `payload` for `action` under `duration_ms` motion timing.
    ///
    /// Always supersedes any previous frame callback generation so rapid bursts and
    /// direction reversals never allow stale callbacks to overwrite newer values.
    pub fn plan_show(
        &mut self,
        action: Option<OsdAction>,
        payload: &OsdPayload,
        duration_ms: u32,
    ) -> ShowPlan {
        let was_hidden = self.visibility == OsdVisibility::Hidden;
        let reopening = self.visibility != OsdVisibility::Visible;
        let next_domain = action.map(osd_action_domain);
        let same_domain = !was_hidden && self.active_domain == next_domain;

        self.tick_generation = self.tick_generation.wrapping_add(1);
        self.tick_active = false;
        self.active_anim = None;
        self.visibility = OsdVisibility::Visible;
        self.active_action = action;
        self.active_domain = next_domain;

        let progress = match payload.fraction {
            None => {
                self.current_fraction = None;
                self.target_fraction = None;
                ProgressPlan::Hide
            }
            Some(raw) => {
                let to = if raw.is_finite() {
                    raw.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let from = if same_domain {
                    self.current_fraction.unwrap_or(0.0)
                } else {
                    0.0
                };
                if duration_ms == 0 || (from - to).abs() <= f64::EPSILON {
                    self.current_fraction = Some(to);
                    self.target_fraction = Some(to);
                    ProgressPlan::Snap(to)
                } else {
                    let generation = self.tick_generation;
                    self.current_fraction = Some(from);
                    self.target_fraction = Some(to);
                    self.tick_active = true;
                    self.active_anim = Some(ActiveAnimation {
                        from,
                        to,
                        duration_ms,
                        generation,
                    });
                    ProgressPlan::Animate {
                        from,
                        to,
                        duration_ms,
                        generation,
                    }
                }
            }
        };

        ShowPlan {
            reopening,
            progress,
        }
    }

    /// Advances an active progress frame callback for `generation` at `elapsed_ms`.
    pub fn advance_tick(
        &mut self,
        generation: u64,
        elapsed_ms: u64,
        motion_enabled: bool,
        mapped: bool,
    ) -> TickStep {
        if !self.tick_active || self.visibility != OsdVisibility::Visible {
            return TickStep::Ignore;
        }
        let Some(anim) = self.active_anim else {
            self.tick_active = false;
            return TickStep::Ignore;
        };
        if anim.generation != generation {
            return TickStep::Ignore;
        }
        if !mapped || !motion_enabled || elapsed_ms >= u64::from(anim.duration_ms) {
            self.current_fraction = Some(anim.to);
            self.tick_active = false;
            self.active_anim = None;
            return TickStep::Finish(anim.to);
        }
        let value = level_at(anim.from, anim.to, elapsed_ms, anim.duration_ms);
        if value == anim.to {
            self.current_fraction = Some(anim.to);
            self.tick_active = false;
            self.active_anim = None;
            TickStep::Finish(anim.to)
        } else {
            self.current_fraction = Some(value);
            TickStep::Continue(value)
        }
    }

    /// Transitions the OSD into dismissal (`Leaving` or immediately `Hidden` when
    /// `exit_duration_ms == 0`), stopping any running progress callback and clearing
    /// `active_action` immediately.
    pub fn begin_dismiss(&mut self, exit_duration_ms: u32) -> OsdVisibility {
        self.tick_generation = self.tick_generation.wrapping_add(1);
        self.tick_active = false;
        self.active_anim = None;
        self.active_action = None;

        if self.visibility == OsdVisibility::Hidden {
            return OsdVisibility::Hidden;
        }
        if exit_duration_ms == 0 {
            self.visibility = OsdVisibility::Hidden;
            self.active_domain = None;
            self.current_fraction = None;
            self.target_fraction = None;
            return OsdVisibility::Hidden;
        }
        if let Some(to) = self.target_fraction {
            self.current_fraction = Some(to);
        }
        self.visibility = OsdVisibility::Leaving;
        OsdVisibility::Leaving
    }

    /// Completes an in-progress exit transition. Returns `true` only if the OSD was
    /// still `Leaving` (ignoring stale exit timers after a reopen).
    pub fn finish_hide(&mut self) -> bool {
        if self.visibility != OsdVisibility::Leaving {
            return false;
        }
        self.force_hide();
        true
    }

    /// Immediately hides the OSD and clears all active animation/action state.
    pub fn force_hide(&mut self) {
        self.visibility = OsdVisibility::Hidden;
        self.active_action = None;
        self.active_domain = None;
        self.current_fraction = None;
        self.target_fraction = None;
        self.tick_active = false;
        self.active_anim = None;
        self.tick_generation = self.tick_generation.wrapping_add(1);
    }

    /// Reconciles active animations or exits when reduced-motion settings reload.
    ///
    /// Returns `(snap_fraction, hide_immediately)`.
    pub fn sync_reduced_motion(&mut self, motion_enabled: bool) -> (Option<f64>, bool) {
        if motion_enabled {
            return (None, false);
        }
        if self.visibility == OsdVisibility::Leaving {
            self.force_hide();
            return (None, true);
        }
        if self.tick_active {
            self.tick_generation = self.tick_generation.wrapping_add(1);
            self.tick_active = false;
            self.active_anim = None;
            if let Some(to) = self.target_fraction {
                self.current_fraction = Some(to);
                return (Some(to), false);
            }
        }
        (None, false)
    }

    /// Records that the underlying widget/window unmapped so no frame callbacks stay active.
    pub fn on_surface_unmapped(&mut self) {
        self.tick_generation = self.tick_generation.wrapping_add(1);
        self.tick_active = false;
        self.active_anim = None;
    }
}

/// Render-ready payload displayed by the click-through on-screen display pill.
#[derive(Debug, Clone, PartialEq)]
pub struct OsdPayload {
    /// Symbolic icon name shown on the left side of the OSD pill.
    pub icon_name: String,
    /// Short plain-text label (e.g. `"65%"`, `"Muted"`, `"Mic Muted"`, `"No backlight"`).
    pub label: String,
    /// Optional progress fraction clamped to `0.0..=1.0` (`None` hides the level bar).
    pub fraction: Option<f64>,
    /// Whether the OSD should use muted/unavailable visual styling.
    pub muted: bool,
}

/// Maps an [`OsdAction`] to the corresponding [`ServiceCommand`], clamping configured
/// step percentages to `1..=50`.
#[must_use]
pub fn osd_action_to_service_command(
    action: OsdAction,
    audio_step_percent: u8,
    brightness_step_percent: u8,
) -> ServiceCommand {
    let audio_step = i16::from(audio_step_percent.clamp(1, 50));
    let brightness_step = i16::from(brightness_step_percent.clamp(1, 50));
    match action {
        OsdAction::VolumeUp => ServiceCommand::AdjustVolume(audio_step),
        OsdAction::VolumeDown => ServiceCommand::AdjustVolume(-audio_step),
        OsdAction::VolumeMute => ServiceCommand::ToggleMute,
        OsdAction::MicMute => ServiceCommand::ToggleMicMute,
        OsdAction::BrightnessUp => ServiceCommand::AdjustBrightness(brightness_step),
        OsdAction::BrightnessDown => ServiceCommand::AdjustBrightness(-brightness_step),
    }
}

/// Returns `true` when `action` reflects audio output or microphone state.
#[must_use]
pub const fn osd_action_matches_audio(action: OsdAction) -> bool {
    matches!(
        action,
        OsdAction::VolumeUp | OsdAction::VolumeDown | OsdAction::VolumeMute | OsdAction::MicMute
    )
}

/// Returns `true` when `action` reflects display backlight state.
#[must_use]
pub const fn osd_action_matches_backlight(action: OsdAction) -> bool {
    matches!(action, OsdAction::BrightnessUp | OsdAction::BrightnessDown)
}

/// Projects an [`OsdAction`] against the latest [`ServicesState`] snapshot into a
/// clamped, gracefully-degraded [`OsdPayload`].
#[must_use]
pub fn project_osd_payload(
    action: OsdAction,
    state: &ServicesState,
    max_volume_percent: u16,
) -> OsdPayload {
    match action {
        OsdAction::VolumeUp | OsdAction::VolumeDown | OsdAction::VolumeMute => match &state.audio {
            Some(audio) => {
                if audio.muted {
                    OsdPayload {
                        icon_name: "audio-volume-muted-symbolic".to_owned(),
                        label: "Muted".to_owned(),
                        fraction: Some(0.0),
                        muted: true,
                    }
                } else {
                    let max_vol = max_volume_percent.max(1);
                    let fraction =
                        (f64::from(audio.volume_percent) / f64::from(max_vol)).clamp(0.0, 1.0);
                    let icon_name = volume_icon_name(audio.volume_percent);
                    OsdPayload {
                        icon_name: icon_name.to_owned(),
                        label: format!("{}%", audio.volume_percent),
                        fraction: Some(fraction),
                        muted: false,
                    }
                }
            }
            None => OsdPayload {
                icon_name: "audio-volume-muted-symbolic".to_owned(),
                label: "Audio unavailable".to_owned(),
                fraction: None,
                muted: true,
            },
        },
        OsdAction::MicMute => match state.audio.as_ref().and_then(|audio| audio.mic_muted) {
            Some(muted) => {
                if muted {
                    OsdPayload {
                        icon_name: "microphone-sensitivity-muted-symbolic".to_owned(),
                        label: "Mic muted".to_owned(),
                        fraction: None,
                        muted: true,
                    }
                } else {
                    OsdPayload {
                        icon_name: "audio-input-microphone-symbolic".to_owned(),
                        label: "Mic unmuted".to_owned(),
                        fraction: None,
                        muted: false,
                    }
                }
            }
            None => OsdPayload {
                icon_name: "microphone-sensitivity-muted-symbolic".to_owned(),
                label: "Audio unavailable".to_owned(),
                fraction: None,
                muted: true,
            },
        },
        OsdAction::BrightnessUp | OsdAction::BrightnessDown => match &state.backlight {
            Some(backlight) => {
                let pct = backlight.percent.min(100);
                OsdPayload {
                    icon_name: "display-brightness-symbolic".to_owned(),
                    label: format!("{pct}%"),
                    fraction: Some((f64::from(pct) / 100.0).clamp(0.0, 1.0)),
                    muted: false,
                }
            }
            None => OsdPayload {
                icon_name: "display-brightness-symbolic".to_owned(),
                label: "No backlight".to_owned(),
                fraction: None,
                muted: true,
            },
        },
    }
}

fn volume_icon_name(volume_percent: u16) -> &'static str {
    if volume_percent == 0 {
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

fn level_at(from: f64, to: f64, elapsed_ms: u64, duration_ms: u32) -> f64 {
    if elapsed_ms >= u64::from(duration_ms) {
        return to;
    }
    let t = elapsed_ms as f64 / f64::from(duration_ms);
    from + (to - from) * (1.0 - (1.0 - t).powi(3))
}

fn stop_tick_slot(slot: &TickSlot) {
    let pending = slot.borrow_mut().take();
    if let Some((_, id)) = pending {
        id.remove();
    }
}

fn clear_tick_if_generation(slot: &TickSlot, generation: u64) {
    let mut guard = slot.borrow_mut();
    if guard
        .as_ref()
        .is_some_and(|(gen_id, _)| *gen_id == generation)
    {
        let _ = guard.take();
    }
}

struct OsdWindow {
    window: ApplicationWindow,
    pill: GtkBox,
    icon: Image,
    progress: ProgressBar,
    tick: TickSlot,
    label: Label,
}

impl OsdWindow {
    fn new(app: &Application, session: &Rc<RefCell<OsdSessionState>>) -> Self {
        let window = ApplicationWindow::builder()
            .application(app)
            .decorated(false)
            .resizable(false)
            .build();
        window.add_css_class("rusti-osd-surface");
        window.set_can_target(false);
        window.set_focusable(false);

        if gtk4_layer_shell::is_supported() {
            window.init_layer_shell();
            window.set_namespace(Some("rusti-osd"));
            window.set_layer(Layer::Overlay);
            window.set_keyboard_mode(KeyboardMode::None);
            window.set_anchor(Edge::Bottom, true);
            window.set_margin(Edge::Bottom, OSD_BOTTOM_MARGIN_PX);
            window.set_exclusive_zone(0);
        }

        window.connect_realize(|win| {
            apply_empty_input_region(win);
            if let Some(surface) = win.surface() {
                surface.connect_layout(|surf, _width, _height| {
                    let empty = cairo::Region::create();
                    surf.set_input_region(Some(&empty));
                });
            }
        });
        window.connect_map(apply_empty_input_region);

        let pill = GtkBox::new(Orientation::Horizontal, 10);
        pill.add_css_class("osd-pill");
        pill.set_halign(Align::Center);
        pill.set_valign(Align::Center);
        pill.set_can_target(false);
        pill.set_size_request(OSD_MIN_WIDTH_PX, -1);

        let icon = Image::from_icon_name("audio-volume-medium-symbolic");
        icon.set_pixel_size(OSD_ICON_SIZE);
        icon.add_css_class("osd-icon");
        icon.set_can_target(false);

        let progress = ProgressBar::new();
        progress.add_css_class("osd-progress");
        progress.set_hexpand(true);
        progress.set_valign(Align::Center);
        progress.set_size_request(OSD_PROGRESS_WIDTH_PX, OSD_PROGRESS_HEIGHT_PX);
        progress.set_can_target(false);

        let label = Label::new(None);
        label.add_css_class("osd-label");
        label.set_halign(Align::End);
        label.set_valign(Align::Center);
        label.set_width_chars(5);
        label.set_xalign(1.0);
        label.set_max_width_chars(18);
        label.set_ellipsize(pango::EllipsizeMode::End);
        label.set_can_target(false);

        pill.append(&icon);
        pill.append(&progress);
        pill.append(&label);
        let frame = GtkBox::new(Orientation::Vertical, 0);
        frame.add_css_class("rusti-osd");
        frame.set_can_target(false);
        frame.append(&pill);
        window.set_child(Some(&frame));

        let tick: TickSlot = Rc::default();
        let pending_progress = Rc::clone(&tick);
        let session_progress = Rc::clone(session);
        progress.connect_unmap(move |_| {
            stop_tick_slot(&pending_progress);
            session_progress.borrow_mut().on_surface_unmapped();
        });

        let pending_win_unmap = Rc::clone(&tick);
        let session_win_unmap = Rc::clone(session);
        window.connect_unmap(move |_| {
            stop_tick_slot(&pending_win_unmap);
            session_win_unmap.borrow_mut().on_surface_unmapped();
        });

        let pending_win_hide = Rc::clone(&tick);
        let session_win_hide = Rc::clone(session);
        window.connect_hide(move |_| {
            stop_tick_slot(&pending_win_hide);
            session_win_hide.borrow_mut().force_hide();
        });

        Self {
            window,
            pill,
            icon,
            progress,
            tick,
            label,
        }
    }

    fn stop_tick(&self) {
        stop_tick_slot(&self.tick);
    }

    fn apply_payload(
        &self,
        payload: &OsdPayload,
        plan: ShowPlan,
        session: Rc<RefCell<OsdSessionState>>,
    ) {
        self.stop_tick();
        self.icon.set_icon_name(Some(&payload.icon_name));
        self.label.set_text(&payload.label);
        self.label.set_hexpand(payload.fraction.is_none());

        if let Some(frame) = self.window.child() {
            set_css_class_active(&frame, "muted", payload.muted);
            if plan.reopening {
                // GTK may coalesce style changes while hidden or leaving. Alternate names
                // so a re-mapped or reopened pill starts a fresh enter animation.
                let alternate = frame.has_css_class("appearing");
                set_css_class_active(&frame, "appearing", !alternate);
                set_css_class_active(&frame, "reappearing", alternate);
            }
        }
        match plan.progress {
            ProgressPlan::Hide => {
                self.progress.set_visible(false);
                self.progress.set_fraction(0.0);
            }
            ProgressPlan::Snap(to) => {
                self.progress.set_visible(true);
                self.progress.set_fraction(to);
            }
            ProgressPlan::Animate {
                from, generation, ..
            } => {
                self.progress.set_visible(true);
                self.progress.set_fraction(from);
                let first_frame: Cell<Option<i64>> = Cell::new(None);
                let tick = Rc::clone(&self.tick);
                let id = self.progress.add_tick_callback(move |bar, clock| {
                    let frame_us = clock.frame_time();
                    let start_us = match first_frame.get() {
                        Some(start) => start,
                        None => {
                            first_frame.set(Some(frame_us));
                            frame_us
                        }
                    };
                    let elapsed_ms = (frame_us - start_us).max(0) as u64 / 1000;
                    let motion_enabled = crate::motion::duration() > 0;
                    let step = session.borrow_mut().advance_tick(
                        generation,
                        elapsed_ms,
                        motion_enabled,
                        bar.is_mapped(),
                    );
                    match step {
                        TickStep::Ignore => {
                            clear_tick_if_generation(&tick, generation);
                            glib::ControlFlow::Break
                        }
                        TickStep::Continue(value) => {
                            bar.set_fraction(value);
                            glib::ControlFlow::Continue
                        }
                        TickStep::Finish(value) => {
                            clear_tick_if_generation(&tick, generation);
                            bar.set_fraction(value);
                            glib::ControlFlow::Break
                        }
                    }
                });
                self.tick.replace(Some((generation, id)));
            }
        }

        set_css_class_active(&self.window, "muted", payload.muted);
        set_css_class_active(&self.pill, "muted", payload.muted);
    }
}

fn apply_empty_input_region(window: &ApplicationWindow) {
    if let Some(surface) = window.surface() {
        let empty = cairo::Region::create();
        surface.set_input_region(Some(&empty));
    }
}

fn set_css_class_active(widget: &impl IsA<gtk4::Widget>, class: &str, active: bool) {
    if active {
        widget.add_css_class(class);
    } else {
        widget.remove_css_class(class);
    }
}

/// Lazy-created, click-through Wayland overlay pill for volume, mute, mic, and brightness.
pub struct OsdOverlay {
    app: Application,
    window: Option<OsdWindow>,
    session: Rc<RefCell<OsdSessionState>>,
    hide_timer: Rc<RefCell<Option<glib::SourceId>>>,
}

impl OsdOverlay {
    /// Creates a new lazy [`OsdOverlay`] without allocating any GTK window until first [`Self::show`].
    #[must_use]
    pub fn new(app: &Application) -> Self {
        Self {
            app: app.clone(),
            window: None,
            session: Rc::new(RefCell::new(OsdSessionState::new())),
            hide_timer: Rc::new(RefCell::new(None)),
        }
    }

    /// Returns the currently displayed [`OsdAction`] while the OSD is visible, if triggered
    /// via [`Self::show_for_action`].
    #[must_use]
    pub fn active_action(&self) -> Option<OsdAction> {
        self.session.borrow().active_action()
    }

    /// Returns `true` when the OSD window exists and is currently visible.
    #[must_use]
    pub fn is_visible(&self) -> bool {
        self.window
            .as_ref()
            .is_some_and(|osd| osd.window.is_visible())
    }

    /// Updates and displays the OSD for `action` on `monitor`, tracking `action` so incoming
    /// service events can live-refresh the visible pill.
    pub fn show_for_action(
        &mut self,
        action: OsdAction,
        payload: OsdPayload,
        timeout_ms: u64,
        monitor: Option<&gdk::Monitor>,
    ) {
        self.show_internal(Some(action), payload, timeout_ms, monitor);
    }

    /// Displays `payload` for `timeout_ms` milliseconds, cancelling any pending hide timer
    /// before scheduling the replacement one-shot hide timer.
    pub fn show(&mut self, payload: OsdPayload, timeout_ms: u64) {
        self.show_internal(None, payload, timeout_ms, None);
    }

    /// Reconciles running OSD animations or exit transitions after a live motion-config reload.
    pub fn sync_motion(&mut self) {
        let motion_enabled = crate::motion::duration() > 0;
        let (snap_fraction, hide_now) = self
            .session
            .borrow_mut()
            .sync_reduced_motion(motion_enabled);
        if motion_enabled {
            return;
        }
        if let Some(osd) = &self.window {
            osd.stop_tick();
            if let Some(frac) = snap_fraction {
                osd.progress.set_fraction(frac);
            }
            if hide_now {
                self.cancel_hide_timer();
                osd.window.remove_css_class("leaving");
                osd.window.set_visible(false);
            }
        }
    }

    fn show_internal(
        &mut self,
        action: Option<OsdAction>,
        payload: OsdPayload,
        timeout_ms: u64,
        monitor: Option<&gdk::Monitor>,
    ) {
        self.cancel_hide_timer();

        let duration_ms = crate::motion::duration();
        let plan = self
            .session
            .borrow_mut()
            .plan_show(action, &payload, duration_ms);

        let session_ref = Rc::clone(&self.session);
        let osd = self
            .window
            .get_or_insert_with(|| OsdWindow::new(&self.app, &session_ref));

        if let Some(mon) = monitor
            && osd.window.is_layer_window()
            && !osd.window.is_visible()
        {
            osd.window.set_monitor(Some(mon));
        }

        osd.window.remove_css_class("leaving");
        osd.apply_payload(&payload, plan, session_ref);
        osd.window.present();
        apply_empty_input_region(&osd.window);

        let delay = Duration::from_millis(timeout_ms.clamp(OSD_MIN_TIMEOUT_MS, OSD_MAX_TIMEOUT_MS));
        let window_weak = osd.window.downgrade();
        let progress_weak = osd.progress.downgrade();
        let tick_slot = Rc::clone(&osd.tick);
        let hide_timer_slot = Rc::clone(&self.hide_timer);
        let session_slot = Rc::clone(&self.session);
        let source_id = glib::timeout_add_local_once(delay, move || {
            let _ = hide_timer_slot.borrow_mut().take();
            stop_tick_slot(&tick_slot);
            let exit_ms = crate::motion::exit_duration();
            let (next_vis, snap_fraction) = {
                let mut st = session_slot.borrow_mut();
                let vis = st.begin_dismiss(exit_ms);
                (vis, st.displayed_fraction())
            };
            let Some(win) = window_weak.upgrade() else {
                return;
            };
            if next_vis == OsdVisibility::Hidden {
                win.remove_css_class("leaving");
                win.set_visible(false);
                return;
            }
            if let (Some(bar), Some(frac)) = (progress_weak.upgrade(), snap_fraction) {
                bar.set_fraction(frac);
            }
            // Reuse the same cancellation slot: another key press supersedes
            // both the original timeout and an in-progress exit.
            win.add_css_class("leaving");
            let slot = Rc::clone(&hide_timer_slot);
            let tick_for_exit = Rc::clone(&tick_slot);
            let session_for_exit = Rc::clone(&session_slot);
            let timer =
                glib::timeout_add_local_once(Duration::from_millis(exit_ms.into()), move || {
                    let _ = slot.borrow_mut().take();
                    stop_tick_slot(&tick_for_exit);
                    let should_hide = session_for_exit.borrow_mut().finish_hide();
                    if should_hide && let Some(win) = window_weak.upgrade() {
                        win.remove_css_class("leaving");
                        win.set_visible(false);
                    }
                });
            *hide_timer_slot.borrow_mut() = Some(timer);
        });
        *self.hide_timer.borrow_mut() = Some(source_id);
    }

    /// Hides the OSD immediately and cancels any pending hide timer and frame callback.
    pub fn hide(&mut self) {
        self.cancel_hide_timer();
        self.session.borrow_mut().force_hide();
        if let Some(osd) = &self.window {
            osd.stop_tick();
            osd.window.remove_css_class("leaving");
            osd.window.set_visible(false);
        }
    }

    /// Cancels timers and frame callbacks, and destroys the lazily created GTK window on shutdown.
    pub fn shutdown(&mut self) {
        self.cancel_hide_timer();
        self.session.borrow_mut().force_hide();
        if let Some(osd) = self.window.take() {
            osd.stop_tick();
            osd.window.destroy();
        }
    }

    fn cancel_hide_timer(&self) {
        let timer = self.hide_timer.borrow_mut().take();
        if let Some(source_id) = timer {
            source_id.remove();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_starts_at_current_value_and_stops_exactly_on_target() {
        assert_eq!(level_at(0.2, 0.8, 0, 150), 0.2);
        let midway = level_at(0.2, 0.8, 75, 150);
        assert!(midway > 0.5 && midway < 0.8);
        assert_eq!(level_at(midway, 0.1, 0, 150), midway);
        assert_eq!(level_at(midway, 0.1, 150, 150), 0.1);
        assert_eq!(level_at(0.9, 0.0, 500, 150), 0.0);
        assert_eq!(level_at(0.0, 0.7, 0, 0), 0.7);
    }
}
