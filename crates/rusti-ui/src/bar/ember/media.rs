//! Compact and expanded controls share the active MPRIS player and one local cover.
use crate::{
    access,
    bar::{UiAction, send_ui_action},
    model::{MediaControlsView, project_active_sink, project_media_controls},
    popup::cover,
};
use async_channel::Sender;
use gtk4::{
    Align, Box as GtkBox, Button, Image, Label, Orientation, ProgressBar, gio, glib, pango,
    prelude::*,
};
use rusti_services::{MediaState, PlaybackStatus, ServiceCommand, ServicesState};
use std::{cell::RefCell, rc::Rc};

// Artwork, horizontal padding, and a 28 px key with its 4 px gap per control.
pub(super) const PLAY_ONLY: i32 = 78;
pub(super) const ALL_KEYS: i32 = PLAY_ONLY + 2 * 32;

pub(crate) const CSS: &str = r#"
.ember-media-compact { padding: 0 7px 0 8px; }
.ember-media-detail { padding: 20px 21px 23px; }
.ember-media-compact button, .ember-media-detail button {
    background: transparent; padding: 0; border: 0; margin: 0;
    min-width: 0; min-height: 0; border-radius: 9px;
    box-shadow: none; color: @rusti_fg;
}
.ember-media-compact button.ember-media-key {
    min-height: 44px; min-width: 28px;
}
.ember-media-compact button.ember-media-key > image {
    min-height: 28px; min-width: 28px; border-radius: 50%;
}
.ember-media-detail button.ember-media-key {
    min-height: 44px; min-width: 44px; border-radius: 50%;
}
.ember-media-detail button.ember-media-collapse {
    min-width: 24px; min-height: 24px; color: @rusti_muted;
}
.ember-media-compact button.ember-media-play > image { background: alpha(@rusti_fg,0.12); }
.ember-media-compact button.ember-media-key:hover > image,
.ember-media-compact button.opens-menu:hover, .ember-media-detail button:hover { background: alpha(@rusti_fg,0.18); }
.ember-media-detail button.ember-media-play {
    min-width: 56px; min-height: 56px; color: @rusti_bg; background: @rusti_fg;
}
.ember-media-detail button.ember-media-play:hover { background: @rusti_accent; }
.ember-media-compact button:disabled, .ember-media-detail button:disabled { opacity: 0.4; }
.ember-media-art {
    color: @rusti_fg; background: linear-gradient(145deg,@rusti_accent,@rusti_surface_hover 74%,@rusti_bg);
    border-radius: 6px;
}
.ember-media-detail .ember-media-art { border-radius: 14px; }
.ember-media-compact .ember-media-title { color: @rusti_fg; font-size: 14px; font-weight: 600; }
.ember-media-detail .ember-media-title { color: @rusti_fg; font-size: 22px; font-weight: 650; }
.ember-media-artist { color: @rusti_muted; font-size: 16px; }
.ember-media-output, .ember-media-output label { color: @rusti_accent; font-size: 13px; }
.ember-media-time { color: @rusti_muted; font-size: 13px; font-feature-settings: "tnum"; }
.ember-media-progress trough, .ember-media-progress progress {
    margin: 0; border: 0; box-shadow: none; border-radius: 3px; min-height: 5px;
}
.ember-media-progress trough { background: #ffffff29; }
.ember-media-progress progress { background: @rusti_accent; }
"#;

fn label(class: &str) -> Label {
    Label::builder()
        .css_classes([class])
        .xalign(0.)
        .single_line_mode(true)
        .ellipsize(pango::EllipsizeMode::End)
        .max_width_chars(1)
        .hexpand(true)
        .build()
}

fn icon(name: &str, size: i32) -> Image {
    let image = Image::from_icon_name(name);
    image.set_pixel_size(size);
    image
}

fn artwork(size: i32) -> Image {
    let image = icon("audio-x-generic-symbolic", size / 2);
    image.set_size_request(size, size);
    image.set_valign(Align::Center);
    image.set_overflow(gtk4::Overflow::Hidden);
    image.add_css_class("ember-media-art");
    image
}

struct Controls {
    previous: Button,
    play: Button,
    play_icon: Image,
    next: Button,
}

impl Controls {
    fn append(row: &GtkBox, tx: &Sender<UiAction>, expanded: bool) -> Self {
        let control = |name, action: ServiceCommand| {
            let image = icon(name, if expanded { 22 } else { 14 });
            let button = Button::builder()
                .focusable(false)
                .child(&image)
                .valign(if expanded { Align::Center } else { Align::Fill })
                .css_classes(["ember-media-key"])
                .sensitive(false)
                .build();
            if expanded {
                button.add_css_class("keeps-card");
            } else {
                // The icon's background stays circular inside a full-height button.
                image.set_valign(Align::Center);
            }
            let tx = tx.clone();
            button.connect_clicked(move |_| send_ui_action(&tx, UiAction::Service(action.clone())));
            row.append(&button);
            (button, image)
        };
        let (previous, _) = control(
            "media-skip-backward-symbolic",
            ServiceCommand::MediaPrevious,
        );
        let (play, play_icon) = control(
            "media-playback-start-symbolic",
            ServiceCommand::MediaPlayPause,
        );
        play.add_css_class("ember-media-play");
        let (next, _) = control("media-skip-forward-symbolic", ServiceCommand::MediaNext);
        Self {
            previous,
            play,
            play_icon,
            next,
        }
    }

    fn update(&self, view: &MediaControlsView) {
        for (button, enabled, name) in [
            (&self.previous, view.can_previous, view.prev_tooltip),
            (&self.play, view.can_play_pause, view.play_tooltip),
            (&self.next, view.can_next, view.next_tooltip),
        ] {
            button.set_sensitive(enabled);
            button.set_tooltip_text(Some(name));
            access::label(button, name);
        }
        self.play_icon.set_icon_name(Some(view.play_icon));
    }
}

pub(super) struct Media {
    pub(super) compact: GtkBox,
    pub(super) detail: GtkBox,
    titles: [Label; 2],
    artist: Label,
    output_icon: Image,
    output: Label,
    controls: [Controls; 2],
    art: [Image; 2],
    artwork_task: RefCell<Option<glib::JoinHandle<()>>>,
    timeline: Rc<Timeline>,
}

impl Media {
    pub(super) fn new(tx: &Sender<UiAction>, toggle: impl Fn() + 'static) -> Self {
        let compact = GtkBox::new(Orientation::Horizontal, 4);
        compact.add_css_class("ember-media-compact");
        let titles = [label("ember-media-title"), label("ember-media-title")];
        let art = [artwork(30), artwork(86)];
        let track = GtkBox::new(Orientation::Horizontal, 9);
        track.append(&art[0]);
        track.append(&titles[0]);
        let expand = Button::builder()
            .focusable(false)
            .child(&track)
            .hexpand(true)
            .css_classes(["opens-menu"])
            .build();
        let toggle = Rc::new(toggle);
        let open = toggle.clone();
        expand.connect_clicked(move |_| open());
        access::label(&expand, "Open media player");
        compact.append(&expand);
        let small = Controls::append(&compact, tx, false);
        let title = titles[0].clone();
        let previous = small.previous.clone();
        let next = small.next.clone();
        let play = small.play.clone();
        compact.connect_css_classes_notify(move |face| {
            let skip = !face.has_css_class("play-only");
            play.set_visible(!face.has_css_class("symbol-only"));
            previous.set_visible(skip);
            next.set_visible(skip);
            title.set_visible(skip && !face.has_css_class("keys-only"));
        });

        let detail = GtkBox::new(Orientation::Vertical, 0);
        detail.add_css_class("ember-media-detail");
        let header = GtkBox::new(Orientation::Horizontal, 16);
        header.append(&art[1]);
        let metadata = GtkBox::new(Orientation::Vertical, 4);
        metadata.set_valign(Align::Center);
        metadata.append(&titles[1]);
        let artist = label("ember-media-artist");
        metadata.append(&artist);
        let device = GtkBox::new(Orientation::Horizontal, 7);
        device.add_css_class("ember-media-output");
        device.set_margin_top(5);
        let output_icon = Image::new();
        output_icon.set_pixel_size(15);
        let output = label("ember-media-device");
        device.append(&output_icon);
        device.append(&output);
        metadata.append(&device);
        header.append(&metadata);
        let close = Button::builder()
            .focusable(false)
            .child(&icon("pan-down-symbolic", 15))
            .valign(Align::Start)
            .css_classes(["ember-media-collapse", "opens-menu"])
            .tooltip_text("Collapse media player")
            .build();
        access::label(&close, "Collapse media player");
        close.connect_clicked(move |_| toggle());
        header.append(&close);
        detail.append(&header);

        let timeline = Timeline::attach(&detail);
        let row = GtkBox::new(Orientation::Horizontal, 27);
        row.set_halign(Align::Center);
        let large = Controls::append(&row, tx, true);
        detail.append(&row);

        Self {
            compact,
            detail,
            titles,
            artist,
            output_icon,
            output,
            controls: [small, large],
            art,
            artwork_task: RefCell::default(),
            timeline,
        }
    }

    pub(super) fn update(&self, state: &ServicesState) -> bool {
        let player = state
            .media
            .as_ref()
            .filter(|m| m.status != PlaybackStatus::Stopped);
        if player.is_some() {
            let audio = project_active_sink(state.audio.as_ref());
            if self.output.text() != audio.active_sink_label {
                self.output.set_text(audio.active_sink_label);
                self.output.set_tooltip_text(Some(audio.active_sink_label));
            }
            if self.output_icon.icon_name().as_deref() != Some(audio.active_sink_icon) {
                self.output_icon.set_icon_name(Some(audio.active_sink_icon));
            }
        }
        let mut last = self.timeline.player.borrow_mut();
        if last.as_ref() == player {
            return player.is_some();
        }
        fn key(m: &MediaState) -> (&str, &str, &str, Option<&rusti_services::ArtUrl>) {
            (&m.player_name, &m.title, &m.artist, m.art_url.as_ref())
        }
        let art_changed = last.as_ref().map(key) != player.map(key);
        *last = player.cloned();
        drop(last);
        if art_changed {
            self.update_art(player);
        }
        self.timeline.refresh(self.detail.is_mapped());
        let view = project_media_controls(player);
        for controls in &self.controls {
            controls.update(&view);
        }
        if view.visible {
            for title in &self.titles {
                super::change_label(title, &view.title);
                title.set_tooltip_text(Some(&view.title));
            }
            super::change_label(&self.artist, view.artist.as_deref().unwrap_or_default());
            self.artist.set_visible(view.artist.is_some());
            self.artist.set_tooltip_text(view.artist.as_deref());
        }
        view.visible
    }

    fn update_art(&self, media: Option<&MediaState>) {
        if let Some(task) = self.artwork_task.take() {
            task.abort();
        }
        let cards = [self.compact.clone(), self.detail.clone()];
        for card in &cards {
            for tint in cover::TINTS {
                card.remove_css_class(tint);
            }
        }
        for (image, size) in self.art.iter().zip([15, 43]) {
            image.set_pixel_size(size);
            image.set_icon_name(Some("audio-x-generic-symbolic"));
        }
        let Some(url) = media.and_then(|m| m.art_url.clone()) else {
            return;
        };
        let art = self.art.clone();
        self.artwork_task
            .replace(Some(glib::spawn_future_local(async move {
                if let Some((texture, tint)) = cover::dock_texture(url).await {
                    if let Some(tint) = tint {
                        for card in cards {
                            card.add_css_class(tint);
                        }
                    }
                    for (image, size) in art.iter().zip([30, 86]) {
                        image.set_pixel_size(size);
                        image.set_paintable(Some(&texture));
                    }
                }
            })));
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        if let Some(task) = self.artwork_task.take() {
            task.abort();
        }
    }
}

// Read only while expanded. Streams without a length keep the player and status
// labels instead of presenting a made-up position or a seek control.
struct Timeline {
    player: RefCell<Option<MediaState>>,
    task: RefCell<Option<glib::JoinHandle<()>>>,
    bar: ProgressBar,
    left: Label,
    right: Label,
}

impl Timeline {
    fn attach(detail: &GtkBox) -> Rc<Self> {
        let strip = GtkBox::new(Orientation::Vertical, 5);
        strip.set_vexpand(true);
        strip.set_valign(Align::Center);
        strip.set_margin_top(8);
        let bar = ProgressBar::new();
        bar.add_css_class("ember-media-progress");
        strip.append(&bar);
        let times = GtkBox::new(Orientation::Horizontal, 12);
        let left = label("ember-media-time");
        let right = label("ember-media-time");
        right.set_xalign(1.);
        times.append(&left);
        times.append(&right);
        strip.append(&times);
        detail.append(&strip);
        let this = Rc::new(Self {
            player: RefCell::default(),
            task: RefCell::default(),
            bar,
            left,
            right,
        });
        let weak = Rc::downgrade(&this);
        detail.connect_map(move |_| {
            if let Some(this) = weak.upgrade() {
                this.refresh(true);
            }
        });
        let weak = Rc::downgrade(&this);
        detail.connect_unmap(move |_| {
            if let Some(this) = weak.upgrade() {
                this.refresh(false);
            }
        });
        this
    }

    fn show_status(&self, name: &str, playing: bool) {
        self.bar.set_visible(false);
        self.left
            .set_text(name.strip_prefix("org.mpris.MediaPlayer2.").unwrap_or(name));
        self.right
            .set_text(if playing { "Playing" } else { "Paused" });
    }

    fn refresh(self: &Rc<Self>, mapped: bool) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if !mapped {
            return;
        }
        let Some((name, playing)) = self
            .player
            .borrow()
            .as_ref()
            .map(|p| (p.player_name.clone(), p.status == PlaybackStatus::Playing))
        else {
            return;
        };
        self.show_status(&name, playing);
        if !name.starts_with("org.mpris.MediaPlayer2.") || !gio::dbus_is_name(&name) {
            return;
        }
        let weak = Rc::downgrade(self);
        let task = glib::spawn_future_local(async move {
            let Ok(bus) = gio::bus_get_future(gio::BusType::Session).await else {
                return;
            };
            let Some(metadata) = get_property(&bus, &name, "Metadata").await else {
                return;
            };
            let Some(length) = track_length(&metadata) else {
                return;
            };
            loop {
                let position = get_property(&bus, &name, "Position")
                    .await
                    .and_then(|v| v.get::<i64>());
                let Some(this) = weak.upgrade() else { break };
                let Some(pos) = position.filter(|&n| n >= 0) else {
                    this.show_status(&name, playing);
                    break;
                };
                let pos = pos.min(length);
                this.bar.set_fraction(pos as f64 / length as f64);
                this.bar.set_visible(true);
                this.left.set_text(&timestamp(pos));
                this.right
                    .set_text(&format!("−{}", timestamp(length - pos)));
                if !playing {
                    break;
                }
                drop(this);
                glib::timeout_future_seconds(1).await;
            }
        });
        self.task.replace(Some(task));
    }
}

impl Drop for Timeline {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

async fn get_property(bus: &gio::DBusConnection, name: &str, key: &str) -> Option<glib::Variant> {
    let (value,) = bus
        .call_future(
            Some(name),
            "/org/mpris/MediaPlayer2",
            "org.freedesktop.DBus.Properties",
            "Get",
            Some(&("org.mpris.MediaPlayer2.Player", key).to_variant()),
            Some(&<(glib::Variant,)>::static_variant_type()),
            gio::DBusCallFlags::NO_AUTO_START,
            1000,
        )
        .await
        .ok()?
        .get::<(glib::Variant,)>()?;
    Some(value)
}

fn track_length(metadata: &glib::Variant) -> Option<i64> {
    let length = metadata
        .get::<glib::VariantDict>()?
        .lookup::<i64>("mpris:length")
        .ok()??;
    (length > 0).then_some(length)
}

fn timestamp(micros: i64) -> String {
    let seconds = micros / 1_000_000;
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_positive_mpris_durations_get_a_timeline() {
        let dict = glib::VariantDict::new(None);
        assert_eq!(track_length(&"invalid".to_variant()), None);
        for (n, expected) in [(0i64, None), (-4, None), (224_000_000, Some(224_000_000))] {
            dict.insert("mpris:length", n);
            assert_eq!(track_length(&dict.to_variant()), expected);
        }
    }

    #[test]
    fn timestamps_are_elapsed_microseconds() {
        assert_eq!(timestamp(92_789_000), "1:32");
        assert_eq!(timestamp(3_599_999_999), "59:59");
        assert_eq!(timestamp(3_600_000_000), "1:00:00");
    }
}
