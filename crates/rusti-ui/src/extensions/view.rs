use super::Card;
use crate::bar::BarWindow;
use gtk4::{
    ApplicationWindow, Box as Row, Image, Label,
    Orientation::{Horizontal, Vertical},
    ProgressBar, cairo, gdk, pango,
    prelude::*,
};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

pub(crate) struct Strip {
    row: Row,
    last: Vec<Card>,
}

impl Strip {
    pub fn new() -> Self {
        let row = Row::new(Vertical, 4);
        row.set_visible(false);
        Self {
            row,
            last: Vec::new(),
        }
    }

    pub fn attach(&self, parent: &Row) {
        if let Some(old) = self.row.parent().and_downcast::<Row>() {
            old.remove(&self.row);
        }
        self.row.set_orientation(parent.orientation());
        parent.append(&self.row);
    }

    pub(super) fn update(&mut self, cards: &[Card]) -> bool {
        if self.last == cards {
            return false;
        }
        self.last = cards.to_vec();
        while let Some(w) = self.row.first_child() {
            self.row.remove(&w);
        }
        for card in cards {
            let item = Row::new(Vertical, 1);
            item.add_css_class("extension-badge");
            let icon = Image::from_icon_name(card.icon);
            icon.set_pixel_size(14);
            item.append(&icon);
            let label = Label::new(Some(&card.badge));
            label.set_max_width_chars(4);
            label.set_ellipsize(pango::EllipsizeMode::End);
            item.append(&label);
            item.set_tooltip_text(Some(&format!("{} · {}", card.title, card.value)));
            self.row.append(&item);
        }
        self.row.set_visible(!cards.is_empty());
        true
    }
}

fn label(value: &str, class: &str) -> Label {
    Label::builder()
        .label(value)
        .xalign(0.)
        .hexpand(true)
        .max_width_chars(1)
        .ellipsize(pango::EllipsizeMode::End)
        .css_classes([class])
        .build()
}

fn card_view(data: &Card) -> Row {
    let row = Row::new(Vertical, 4);
    row.add_css_class("ext-card");
    let header = Row::new(Horizontal, 7);
    let icon = Image::from_icon_name(data.icon);
    icon.set_pixel_size(15);
    header.append(&icon);
    header.append(&label(&data.title, "ext-title"));
    if data.percent.is_some() && !data.detail.is_empty() {
        header.append(&Label::new(Some(&data.detail)));
    }
    row.append(&header);
    let clock = data.icon == "alarm-symbolic";
    let main = label(&data.value, if clock { "ext-time" } else { "ext-value" });
    if !clock {
        main.set_lines(2);
        main.set_wrap(true);
        main.set_wrap_mode(pango::WrapMode::WordChar);
    }
    row.append(&main);
    if clock {
        row.append(&label(&data.detail, "ext-detail"));
    }
    if let Some(value) = data.percent {
        row.append(&ProgressBar::builder().fraction(value as f64 / 100.).build());
    }
    row
}

fn transparent_input(win: &ApplicationWindow) {
    if let Some(s) = win.surface() {
        s.set_input_region(Some(&cairo::Region::create()));
    }
}

fn window(app: &gtk4::Application, monitor: &gdk::Monitor) -> ApplicationWindow {
    let win = ApplicationWindow::builder()
        .application(app)
        .resizable(false)
        .decorated(false)
        .build();
    win.add_css_class("rusti-desktop-widgets");
    win.set_can_target(false);
    win.set_focusable(false);
    win.init_layer_shell();
    win.set_namespace(Some("rusti-desktop-widgets"));
    win.set_layer(Layer::Bottom);
    win.set_monitor(Some(monitor));
    win.set_keyboard_mode(KeyboardMode::None);
    win.set_exclusive_zone(0);
    for edge in [Edge::Top, Edge::Right] {
        win.set_anchor(edge, true);
        win.set_margin(edge, 24);
    }
    win.connect_realize(|win| {
        transparent_input(win);
        if let Some(s) = win.surface() {
            s.connect_layout(|s, _, _| s.set_input_region(Some(&cairo::Region::create())));
        }
    });
    win.connect_map(transparent_input);
    win
}

#[derive(Default)]
pub(super) struct Desktop {
    connector: Option<String>,
    surface: Option<(gdk::Monitor, ApplicationWindow)>,
    last: Vec<Card>,
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.close();
    }
}

impl Desktop {
    fn close(&mut self) {
        if let Some((_, win)) = self.surface.take() {
            win.destroy();
        }
        self.last.clear();
    }

    pub fn target(&self, bars: &[(gdk::Monitor, BarWindow)]) -> Option<usize> {
        if !gtk4_layer_shell::is_supported() {
            return None;
        }
        // Pin the first output for this session. Never follow the pointer or
        // move a private card onto the projector when a laptop is undocked.
        bars.iter().position(|(mon, _)| {
            mon.is_valid()
                && mon.connector().is_some_and(|s| {
                    !s.is_empty()
                        && self
                            .connector
                            .as_ref()
                            .is_none_or(|name| name == s.as_str())
                })
        })
    }

    pub fn update(&mut self, target: Option<&(gdk::Monitor, BarWindow)>, cards: Vec<Card>) {
        let Some((monitor, bar)) = target.filter(|_| !cards.is_empty()) else {
            self.close();
            return;
        };
        if self.surface.as_ref().is_some_and(|(m, _)| m != monitor) {
            self.close();
        }
        if cards == self.last {
            return;
        }
        let Some(app) = bar.window().application() else {
            self.close();
            return;
        };
        self.connector = monitor.connector().map(String::from);
        let (_, win) = self
            .surface
            .get_or_insert_with(|| (monitor.clone(), window(&app, monitor)));
        let stack = Row::new(Vertical, 10);
        stack.set_width_request(264);
        for item in &cards {
            stack.append(&card_view(item));
        }
        win.set_child(Some(&stack));
        win.set_visible(true);
        self.last = cards;
    }
}
