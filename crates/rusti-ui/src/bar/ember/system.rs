//! Quick controls backed by the same device snapshots as Control Center.

use std::{cell::Cell, rc::Rc};

use async_channel::Sender;
use gtk4::{
    Align, Box as GtkBox, Button, EventControllerScroll, EventControllerScrollFlags, GestureClick,
    Image, Label,
    Orientation::{Horizontal, Vertical},
    Scale, gdk, glib, pango,
    prelude::*,
};
use rusti_core::config::Config;
use rusti_services::{ServiceCommand, ServicesState};

use crate::{
    access,
    bar::{DockPage, SystemLink, UiAction, send_ui_action, set_css_class_active},
    model::{ClockView, project_active_sink, project_status_icons},
    popup::SliderSyncGuard,
};

pub(super) const PANEL_HEIGHT: i32 = 419;

pub(super) struct System {
    pub(super) compact: GtkBox,
    pub(super) detail: GtkBox,
    pub(super) clock_button: Button,
    pub(super) clock_label: Label,
    pub(super) upcoming: Label,
    calendar: Button,
    time: Label,
    date: Label,
    network: Image,
    output: Image,
    battery: Image,
    estimate: Label,
    last_battery: Cell<Option<rusti_services::BatteryState>>,
    presenting: Cell<bool>,
    wifi: Radio,
    bluetooth: Radio,
    volume: Level,
    brightness: Level,
    mute: Button,
    volume_icon: Image,
}

fn image(name: &str, size: i32) -> Image {
    Image::builder().icon_name(name).pixel_size(size).build()
}

fn set_icon(image: &Image, icon: Option<&str>) {
    if image.icon_name().as_deref() != icon {
        image.set_icon_name(icon);
    }
}

fn button(child: &impl IsA<gtk4::Widget>, title: &str, action: impl Fn() + 'static) -> Button {
    let b = Button::builder()
        .child(child)
        .has_frame(false)
        .focusable(false)
        .build();
    access::label(&b, title);
    b.set_tooltip_text(Some(title));
    b.connect_clicked(move |b| {
        if b.is_sensitive() {
            action();
        }
    });
    b
}

fn calendar_label(button: &Button, clock: &Label, next: &Label) {
    let mut name = format!("Calendar · {}", clock.text());
    if !next.text().is_empty() {
        name.push_str(&format!(" · Event {}", next.text()));
    }
    access::label(button, &name);
}

fn separator(height: i32) -> GtkBox {
    let line = GtkBox::new(Vertical, 0);
    line.add_css_class("ember-system-divider");
    line.set_size_request(1, height);
    line.set_valign(Align::Center);
    line
}

fn time_label() -> Label {
    Label::builder()
        .ellipsize(pango::EllipsizeMode::End)
        .single_line_mode(true)
        .build()
}

impl System {
    pub(super) fn new(
        tx: &Sender<UiAction>,
        toggle: impl Fn() + 'static,
        instance: u64,
        config: &Config,
    ) -> Self {
        let compact = GtkBox::new(Horizontal, 0);
        compact.add_css_class("ember-system");
        let status = GtkBox::new(Horizontal, 10);
        status.set_halign(Align::Center);
        let network = image("network-offline-symbolic", 16);
        let output = image("audio-volume-muted-symbolic", 16);
        output.set_sensitive(false);
        let battery = image("battery-missing-symbolic", 20);
        battery.set_visible(false);
        for icon in [&network, &output, &battery] {
            status.append(icon);
        }
        let toggle = Rc::new(toggle);
        let expand = button(&status, "Quick controls", {
            let toggle = toggle.clone();
            move || toggle()
        });
        expand.add_css_class("opens-menu");
        expand.set_width_request(99);
        expand.set_tooltip_text(Some("Quick controls · Right-click for Control Center"));
        let shortcut = GestureClick::new();
        shortcut.set_button(gdk::BUTTON_SECONDARY);
        let send = tx.clone();
        shortcut.connect_pressed(move |gesture, _, _, _| {
            gesture.set_state(gtk4::EventSequenceState::Claimed);
            send_ui_action(
                &send,
                UiAction::DockPage(instance, crate::bar::DockPage::QuickCenter),
            );
        });
        expand.add_controller(shortcut);
        compact.append(&expand);
        compact.append(&separator(20));
        let clock_label = time_label();
        let clock = GtkBox::new(Vertical, 0);
        clock.set_valign(Align::Center);
        clock.append(&clock_label);
        let upcoming = Label::builder()
            .visible(false)
            .css_classes(["ember-upcoming"])
            .build();
        clock.append(&upcoming);
        let clock_button = button(&clock, "Calendar", {
            let tx = tx.clone();
            move || send_ui_action(&tx, UiAction::ToggleCalendar(instance))
        });
        clock_button.add_css_class("ember-next-page");
        clock_button.add_css_class("ember-clock-button");
        let clock_ref = clock_button.downgrade();
        let clock_text = clock_label.clone();
        upcoming.connect_label_notify(move |next| {
            if let Some(b) = clock_ref.upgrade() {
                calendar_label(&b, &clock_text, next);
            }
        });
        clock_button.set_hexpand(true);
        compact.append(&clock_button);

        let detail = GtkBox::new(Vertical, 0);
        detail.add_css_class("ember-system");
        let body = GtkBox::new(Vertical, 0);
        body.set_margin_start(14);
        body.set_margin_end(14);
        body.set_margin_top(14);
        body.set_margin_bottom(8);
        detail.append(&body);

        let header = GtkBox::new(Horizontal, 0);
        header.set_height_request(30);
        header.set_margin_bottom(16);
        let title = Label::new(Some("Quick controls"));
        title.add_css_class("ember-system-title");
        title.set_ellipsize(pango::EllipsizeMode::End);
        title.set_halign(Align::Start);
        title.set_margin_start(4);
        title.set_hexpand(true);
        let heading = GtkBox::new(Vertical, 1);
        let estimate = Label::builder()
            .xalign(0.)
            .margin_start(4)
            .visible(false)
            .css_classes(["ember-system-caption"])
            .build();
        heading.append(&title);
        heading.append(&estimate);
        header.append(&heading);
        let close = button(&image("go-down-symbolic", 16), "Close quick controls", {
            let toggle = toggle.clone();
            move || toggle()
        });
        close.add_css_class("opens-menu");
        close.set_width_request(30);
        header.append(&close);
        body.append(&header);

        let radios = GtkBox::new(Horizontal, 8);
        radios.set_homogeneous(true);
        radios.set_height_request(67);
        radios.set_margin_bottom(19);
        let wifi = Radio::new(
            tx,
            "Wi-Fi",
            "network-wireless-symbolic",
            ServiceCommand::SetWifiEnabled,
        );
        let bluetooth = Radio::new(
            tx,
            "Bluetooth",
            "bluetooth-symbolic",
            ServiceCommand::SetBluetoothPowered,
        );
        radios.append(&wifi.button);
        radios.append(&bluetooth.button);
        // Preserve the slider positions and the card height on laptops.
        let top = header.downgrade();
        let tiles = radios.downgrade();
        estimate.connect_visible_notify(move |estimate| {
            if let (Some(top), Some(tiles)) = (top.upgrade(), tiles.upgrade()) {
                let shown = estimate.get_visible();
                top.set_margin_bottom(if shown { 9 } else { 16 });
                tiles.set_margin_bottom(if shown { 13 } else { 19 });
            }
        });
        body.append(&radios);

        let max_volume = config.services.max_volume_percent.max(1);
        let volume_icon = image("audio-volume-muted-symbolic", 16);
        let mute = button(&volume_icon, "Mute sound", {
            let tx = tx.clone();
            move || send_ui_action(&tx, UiAction::Service(ServiceCommand::ToggleMute))
        });
        mute.add_css_class("keeps-card");
        mute.set_sensitive(false);
        let volume = Level::new(
            tx,
            &body,
            &mute,
            "Volume",
            0,
            max_volume,
            ServiceCommand::SetVolume,
        );
        let brightness = Level::new(
            tx,
            &body,
            &image("display-brightness-symbolic", 16),
            "Brightness",
            1,
            100,
            |level| ServiceCommand::SetBrightness(level as u8),
        );

        let links = GtkBox::new(Horizontal, 6);
        links.set_homogeneous(true);
        links.set_height_request(52);
        links.set_margin_bottom(12);
        for (page, glyph, caption, hint) in [
            (
                SystemLink::Settings,
                "emblem-system-symbolic",
                "Settings",
                "Rusti Settings",
            ),
            (
                SystemLink::Displays,
                "video-display-symbolic",
                "Displays",
                "Displays & docking",
            ),
            (
                SystemLink::Session,
                "system-shutdown-symbolic",
                "Session",
                "Lock, sleep, log out, restart or shut down",
            ),
        ] {
            let item = GtkBox::new(Vertical, 4);
            item.set_valign(Align::Center);
            item.append(&image(glyph, 16));
            item.append(&Label::new(Some(caption)));
            let send = tx.clone();
            let link = button(&item, hint, move || {
                send_ui_action(
                    &send,
                    UiAction::DockPage(instance, DockPage::SystemLink(page)),
                )
            });
            link.add_css_class("ember-next-page");
            link.add_css_class("ember-system-page");
            links.append(&link);
        }
        body.append(&links);

        let line = GtkBox::new(Horizontal, 0);
        line.set_height_request(1);
        line.add_css_class("ember-system-divider");
        body.append(&line);
        let footer = GtkBox::new(Horizontal, 4);
        footer.set_vexpand(true);
        footer.set_margin_top(8);
        let more = GtkBox::new(Horizontal, 7);
        more.set_halign(Align::Center);
        more.append(&image("view-list-symbolic", 17));
        more.append(&Label::new(Some("Control Center")));
        let full = button(&more, "Open full Control Center", {
            let tx = tx.clone();
            move || {
                send_ui_action(
                    &tx,
                    UiAction::DockPage(instance, crate::bar::DockPage::Controls),
                )
            }
        });
        full.add_css_class("ember-next-page");
        full.set_width_request(148);
        footer.append(&full);
        footer.append(&separator(40));

        let time = time_label();
        time.add_css_class("ember-system-title");
        let date = time_label();
        date.add_css_class("ember-system-caption");
        let stamp = GtkBox::new(Vertical, 0);
        stamp.set_valign(Align::Center);
        stamp.append(&time);
        stamp.append(&date);
        let calendar = button(&stamp, "Calendar", {
            let tx = tx.clone();
            move || send_ui_action(&tx, UiAction::ToggleCalendar(instance))
        });
        calendar.add_css_class("ember-next-page");
        calendar.set_hexpand(true);
        footer.append(&calendar);
        body.append(&footer);

        audio_shortcuts(&output, tx, config.services.audio_step_percent);
        Self {
            compact,
            detail,
            clock_button,
            clock_label,
            upcoming,
            estimate,
            last_battery: Cell::default(),
            presenting: Cell::default(),
            calendar,
            time,
            date,
            network,
            output,
            battery,
            wifi,
            bluetooth,
            volume,
            brightness,
            mute,
            volume_icon,
        }
    }

    // A dismissed calendar can leave the pointer on the moving clock.
    // Avoid spawning a tooltip over the shared screen during that handoff.
    pub(super) fn set_presenting(&self, active: bool) {
        if self.presenting.replace(active) != active {
            self.clock_button.set_has_tooltip(!active);
            if active {
                self.clock_button.trigger_tooltip_query();
            }
        }
    }

    pub(super) fn update_clock(&self, view: &ClockView) {
        let stamp = format!("{}:{}", view.hour, view.minute);
        self.clock_label.set_text(&stamp);
        self.time.set_text(&stamp);
        self.date.set_text(&crate::reminders::local_date(
            chrono::Local::now().date_naive(),
            "%a, %-d %b",
        ));
        for b in [&self.clock_button, &self.calendar] {
            b.set_tooltip_text(Some(&view.tooltip));
        }
        self.clock_button.set_has_tooltip(!self.presenting.get());
        access::label(&self.calendar, &format!("Calendar · {stamp}"));
        calendar_label(&self.clock_button, &self.clock_label, &self.upcoming);
    }

    pub(super) fn update(&self, state: &ServicesState) {
        let status = project_status_icons(state);
        set_icon(&self.network, Some(&status.network_icon));
        self.network.set_tooltip_text(Some(&status.network_tooltip));
        if self.last_battery.replace(state.battery) != state.battery {
            let text = state.battery.map(crate::model::compact_battery);
            self.estimate.set_text(text.as_deref().unwrap_or_default());
            self.estimate
                .set_tooltip_text(status.battery_tooltip.as_deref());
            self.estimate.set_visible(text.is_some());
        }
        self.battery.set_visible(status.battery_icon.is_some());
        set_icon(&self.battery, status.battery_icon.as_deref());
        self.battery
            .set_tooltip_text(status.battery_tooltip.as_deref());
        set_css_class_active(
            &self.battery,
            "ember-system-warning",
            status.battery_warning,
        );
        set_css_class_active(
            &self.battery,
            "ember-system-critical",
            status.battery_critical,
        );

        self.wifi.set(
            state
                .network
                .available
                .then_some(state.network.wifi_enabled),
        );
        self.bluetooth
            .set(state.bluetooth.as_ref().map(|bt| bt.powered));
        let sink = project_active_sink(state.audio.as_ref());
        let muted = status.audio_muted && sink.has_output;
        let output_icon = if sink.has_output && !muted && status.audio_volume_percent != Some(0) {
            sink.active_sink_icon
        } else {
            "audio-volume-muted-symbolic"
        };
        set_icon(&self.output, Some(output_icon));
        self.output.set_tooltip_text(Some(if sink.has_output {
            &status.audio_tooltip
        } else {
            sink.active_sink_label
        }));
        self.output.set_sensitive(sink.has_output);
        self.mute.set_sensitive(sink.has_output);
        self.mute
            .set_tooltip_text(Some(match (sink.has_output, muted) {
                (false, _) => sink.active_sink_label,
                (true, true) => "Unmute sound",
                (true, false) => "Mute sound",
            }));
        access::pressed(&self.mute, muted);
        set_icon(
            &self.volume_icon,
            Some(if sink.has_output {
                &status.audio_icon
            } else {
                "audio-volume-muted-symbolic"
            }),
        );
        self.volume.set(
            status.audio_volume_percent.filter(|_| sink.has_output),
            muted,
        );
        self.brightness.set(
            state.backlight.as_ref().map(|bl| u16::from(bl.percent)),
            false,
        );
    }
}

fn audio_shortcuts(icon: &Image, tx: &Sender<UiAction>, step: u8) {
    let click = GestureClick::new();
    click.set_button(gdk::BUTTON_MIDDLE);
    let mute_tx = tx.clone();
    click.connect_pressed(move |gesture, _, _, _| {
        gesture.set_state(gtk4::EventSequenceState::Claimed);
        send_ui_action(&mute_tx, UiAction::Service(ServiceCommand::ToggleMute));
    });
    icon.add_controller(click);
    let scroll = EventControllerScroll::new(
        EventControllerScrollFlags::VERTICAL | EventControllerScrollFlags::DISCRETE,
    );
    let tx = tx.clone();
    let step = i16::from(step.clamp(1, 50));
    scroll.connect_scroll(move |_, _, dy| {
        if dy == 0.0 {
            return glib::Propagation::Proceed;
        }
        let delta = if dy > 0.0 { -step } else { step };
        send_ui_action(&tx, UiAction::Service(ServiceCommand::AdjustVolume(delta)));
        glib::Propagation::Stop
    });
    icon.add_controller(scroll);
}

struct Radio {
    button: Button,
    name: &'static str,
    status: Label,
    enabled: Rc<Cell<Option<bool>>>,
}

impl Radio {
    fn new(
        tx: &Sender<UiAction>,
        name: &'static str,
        icon: &str,
        command: fn(bool) -> ServiceCommand,
    ) -> Self {
        let content = GtkBox::new(Vertical, 1);
        content.set_valign(Align::Center);
        content.append(&image(icon, 18));
        content.append(&Label::new(Some(name)));
        let status = Label::new(None);
        status.add_css_class("ember-radio-state");
        content.append(&status);
        let enabled = Rc::new(Cell::new(None::<bool>));
        let b = button(&content, name, {
            let enabled = enabled.clone();
            let tx = tx.clone();
            move || {
                if let Some(on) = enabled.get() {
                    send_ui_action(&tx, UiAction::Service(command(!on)));
                }
            }
        });
        b.add_css_class("ember-system-radio");
        b.add_css_class("keeps-card");
        let radio = Self {
            button: b,
            name,
            status,
            enabled,
        };
        radio.render(None);
        radio
    }

    fn set(&self, enabled: Option<bool>) {
        if self.enabled.replace(enabled) != enabled {
            self.render(enabled);
        }
    }

    fn render(&self, enabled: Option<bool>) {
        let name = self.name;
        let (state, hint) = match enabled {
            Some(false) => ("Off", format!("Turn on {name}")),
            Some(true) => ("On", format!("Turn off {name}")),
            None => ("Unavailable", format!("{name} unavailable")),
        };
        self.status.set_text(state);
        self.button.set_tooltip_text(Some(&hint));
        self.button
            .update_property(&[gtk4::accessible::Property::Description(state)]);
        self.button.set_sensitive(enabled.is_some());
        set_css_class_active(&self.button, "ember-system-on", enabled == Some(true));
        if let Some(on) = enabled {
            access::pressed(&self.button, on);
        } else {
            self.button.reset_state(gtk4::AccessibleState::Pressed);
        }
    }
}

struct Level {
    scale: Scale,
    value: Label,
    guard: SliderSyncGuard,
    muted: Rc<Cell<bool>>,
}

impl Level {
    fn new(
        tx: &Sender<UiAction>,
        body: &GtkBox,
        icon: &impl IsA<gtk4::Widget>,
        title: &str,
        min: u16,
        max: u16,
        command: fn(u16) -> ServiceCommand,
    ) -> Self {
        let row = GtkBox::new(Horizontal, 4);
        row.set_height_request(26);
        icon.set_width_request(26);
        row.append(icon);
        let heading = Label::new(Some(title));
        heading.set_hexpand(true);
        heading.set_halign(Align::Start);
        row.append(&heading);
        let value = Label::new(Some("Unavailable"));
        value.add_css_class("ember-system-caption");
        value.set_ellipsize(pango::EllipsizeMode::End);
        value.set_margin_end(5);
        row.append(&value);
        body.append(&row);
        let scale = Scale::with_range(Horizontal, f64::from(min), f64::from(max), 1.0);
        scale.set_sensitive(false);
        scale.set_draw_value(false);
        scale.set_round_digits(0);
        scale.set_height_request(24);
        scale.set_margin_bottom(14);
        access::label(&scale, title);
        body.append(&scale);

        let guard = SliderSyncGuard::new();
        let muted = Rc::new(Cell::new(false));
        let tx = tx.clone();
        let sync = guard.clone();
        let label = value.clone();
        let silent = muted.clone();
        // Track rounded percentages for both snapshots and user gestures, so
        // sub-percent motion cannot enqueue the same device command twice.
        let last = Cell::new(None);
        scale.connect_value_changed(move |s| {
            let level = s.value().round() as u16;
            if last.replace(Some(level)) == Some(level) || !s.is_sensitive() {
                return;
            }
            if !silent.get() {
                label.set_text(&format!("{level}%"));
            }
            sync.on_user_change(|| send_ui_action(&tx, UiAction::Service(command(level))));
        });
        // Use the range's existing drag gesture so clicks on the track still work.
        let sync = guard.clone();
        scale.connect_notify_local(Some("css-classes"), move |s, _| {
            sync.sync_dragging_class(s.has_css_class("dragging"), |v| s.set_value(v));
        });
        let sync = guard.clone();
        scale.connect_unmap(move |_| sync.cancel_drag());
        Self {
            scale,
            value,
            guard,
            muted,
        }
    }

    fn set(&self, level: Option<u16>, muted: bool) {
        self.scale.set_sensitive(level.is_some());
        self.muted.set(muted);
        if let Some(level) = level {
            self.guard
                .apply_external_value(f64::from(level), |v| self.scale.set_value(v));
            if muted {
                self.value.set_text("Muted");
            } else {
                self.value.set_text(&format!("{:.0}%", self.scale.value()));
            }
        } else {
            self.guard.cancel_drag();
            self.guard
                .run_programmatic(|| self.scale.set_value(self.scale.adjustment().lower()));
            self.value.set_text("Unavailable");
        }
    }
}

pub(crate) const CSS: &str = r#"
.ember-system { color: @rusti_fg; font-size: 14px; font-weight: 560; font-feature-settings: "tnum"; }
.ember-system button {
    background: transparent; color: @rusti_fg; border: 0; border-radius: 12px;
    min-width: 0; min-height: 0; padding: 0; margin: 0; box-shadow: none;
}
.ember-system button:hover { background: alpha(@rusti_fg, 0.12); }
.ember-system .ember-upcoming { color: @rusti_accent; font-size: 11px; font-weight: 650; }
.ember-system button.ember-system-page { background: alpha(@rusti_fg, 0.075); font-size: 13px; }
.ember-system button.ember-system-page:hover { background: alpha(@rusti_fg, 0.16); }
.ember-system .ember-system-title { font-size: 20px; font-weight: 640; }
.ember-system .ember-system-caption { color: alpha(@rusti_fg, 0.78); font-size: 13px; font-weight: 460; }
.ember-system .ember-system-divider { background: alpha(@rusti_fg, 0.19); }
.ember-system button.ember-system-radio {
    background: alpha(@rusti_fg, 0.10); border-radius: 13px; box-shadow: inset 0 0 0 1px alpha(@rusti_fg, 0.12);
}
.ember-system button.ember-system-radio:hover { background: alpha(@rusti_fg, 0.19); }
.ember-system .ember-radio-state { font-size: 12px; font-weight: 460; }
.ember-system button.ember-system-on { background: @rusti_accent; color: @rusti_bg; }
.ember-system button.ember-system-on:hover { background: mix(@rusti_accent,@rusti_fg,0.28); }
.ember-system button.ember-system-on:focus-visible { outline-color: @rusti_bg; }
.ember-system button:disabled, .ember-system scale:disabled { opacity: 0.54; }
.ember-system button.ember-system-radio:disabled { opacity: 0.82; }
.ember-system .ember-system-warning { color: @rusti_warning; }
.ember-system .ember-system-critical { color: @rusti_error; }
.ember-system scale { padding: 0 5px; }
.ember-system scale:focus-visible { outline: 2px solid @rusti_accent; outline-offset: -2px; border-radius: 6px; }
.ember-system scale trough, .ember-system scale highlight {
    background: alpha(@rusti_fg, 0.17); min-height: 7px; border: 0; border-radius: 6px; box-shadow: none;
}
.ember-system scale highlight { background: @rusti_accent; margin: 0; min-width: 0; }
.ember-system scale slider {
    background: @rusti_fg; min-width: 11px; min-height: 11px; margin: -2px;
    border: 0; border-radius: 50%; box-shadow: 0 1px 5px alpha(#19061a, 0.32);
}
"#;
