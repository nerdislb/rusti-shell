//! Two live meters fed by the shared, visibility-gated metrics service.
use super::*;
use gtk4::{DrawingArea, cairo};
use rusti_services::SystemMetrics;
use std::{
    collections::VecDeque,
    f64::consts::{FRAC_PI_2, TAU},
};

pub(super) const WIDTH: i32 = 164;
const HISTORY: i64 = 60_000;
const LIMITS: [u8; 2] = [95, 90];
const TITLES: [&str; 2] = ["CPU", "Memory"];

#[derive(Clone, Copy, Default)]
struct Reading {
    ms: i64,
    values: [Option<u8>; 2],
}
#[derive(Default)]
struct History(VecDeque<Reading>);
impl History {
    fn record(&mut self, r: Reading) {
        if self.0.back().is_some_and(|last| last.ms > r.ms) {
            self.0.clear();
        }
        while self
            .0
            .front()
            .is_some_and(|first| r.ms - first.ms > HISTORY)
            || self.0.len() >= 1201
        {
            self.0.pop_front();
        }
        self.0.push_back(r);
    }
    fn peak(&self, i: usize) -> Option<u8> {
        self.0.iter().filter_map(|r| r.values[i]).max()
    }
}
fn values(sample: SystemMetrics) -> [Option<u8>; 2] {
    [
        sample.cpu_valid.then_some(sample.cpu_percent.min(100)),
        sample.memory_kib.map(|_| sample.mem_percent.min(100)),
    ]
}
fn high(i: usize, value: Option<u8>) -> bool {
    value.is_some_and(|v| v >= LIMITS[i])
}
fn percent(value: Option<u8>) -> String {
    value.map_or_else(|| "–".into(), |v| format!("{v}%"))
}
fn ink(area: &DrawingArea, ctx: &cairo::Context, alpha: f64) {
    let c = area.color();
    ctx.set_source_rgba(c.red().into(), c.green().into(), c.blue().into(), alpha);
}

// CPU package and memory module are stroked in the same coordinate system as
// the arc. At the smallest width the entire gauge scales, never the text.
fn dial(area: &DrawingArea, ctx: &cairo::Context, i: usize, level: Option<f64>) {
    let w = area.width() as f64;
    let h = area.height() as f64;
    ctx.translate(w / 2., h / 2.);
    let scale = w.min(h) / 32.;
    ctx.scale(scale, scale);
    ctx.set_line_cap(cairo::LineCap::Round);
    ctx.set_line_join(cairo::LineJoin::Round);
    ctx.set_line_width(2.2);
    ink(area, ctx, 0.22);
    ctx.arc(0., 0., 13.5, 0., TAU);
    let _ = ctx.stroke();
    ink(area, ctx, 1.);
    if let Some(v) = level.filter(|v| *v > 0.) {
        ctx.arc(0., 0., 13.5, -FRAC_PI_2, TAU * v / 100. - FRAC_PI_2);
        let _ = ctx.stroke();
    }
    ctx.set_line_width(1.45);
    if i == 0 {
        ctx.rectangle(-5.3, -5.3, 10.6, 10.6);
        ctx.rectangle(-2.2, -2.2, 4.4, 4.4);
        for p in [-3., 0., 3.] {
            for sign in [-1., 1.] {
                ctx.move_to(sign * 5.5, p);
                ctx.line_to(sign * 7.5, p);
                ctx.move_to(p, sign * 5.5);
                ctx.line_to(p, sign * 7.5);
            }
        }
    } else {
        ctx.rectangle(-7.4, -4.3, 14.8, 7.6);
        for p in [-4., 0., 4.] {
            ctx.move_to(p, -1.7);
            ctx.line_to(p, 0.7);
        }
        for p in [-6., -3., 0., 3., 6.] {
            ctx.move_to(p, 3.4);
            ctx.line_to(p, 5.1);
        }
    }
    let _ = ctx.stroke();
}

fn plot(area: &DrawingArea, ctx: &cairo::Context, history: &History, i: usize) {
    let Some(last) = history.0.back() else { return };
    let (w, h) = (area.width() as f64 - 10., area.height() as f64 - 10.);
    ctx.translate(5., 5.);
    ink(area, ctx, 0.14);
    ctx.set_line_width(1.);
    for n in 0..=4 {
        let y = (h * n as f64 / 4.).floor() + 0.5;
        ctx.move_to(0., y);
        ctx.line_to(w, y);
    }
    let _ = ctx.stroke();
    ctx.set_line_join(cairo::LineJoin::Round);
    ctx.set_line_cap(cairo::LineCap::Round);
    ctx.set_line_width(2.);
    let mut previous = None;
    for sample in &history.0 {
        let Some(v) = sample.values[i] else {
            previous = None;
            continue;
        };
        let x = w * (1. - (last.ms - sample.ms) as f64 / HISTORY as f64);
        let y = h * (1. - f64::from(v) / 100.);
        if let Some((a, b)) = previous {
            ctx.move_to(a, b);
            ctx.line_to(x, y);
            ctx.line_to(x, h);
            ctx.line_to(a, h);
            ctx.close_path();
            ink(area, ctx, 0.12);
            let _ = ctx.fill();
            ctx.move_to(a, b);
            ctx.line_to(x, y);
            ink(area, ctx, 0.94);
            let _ = ctx.stroke();
        }
        previous = Some((x, y));
    }
    if let Some((x, y)) = previous {
        for (r, alpha) in [(5., 0.22), (2.8, 1.)] {
            ink(area, ctx, alpha);
            ctx.arc(x, y, r, 0., TAU);
            let _ = ctx.fill();
        }
    }
}

struct Meter {
    gauge: DrawingArea,
    trace: reveal::Trace,
    ends: Rc<Cell<(f64, Option<f64>)>>,
    label: Label,
    large: Label,
    graph: DrawingArea,
    caption: Label,
    tile: GtkBox,
}
fn tween((start, end): (f64, Option<f64>), progress: f64) -> Option<f64> {
    end.map(|v| start + (v - start) * progress)
}
impl Meter {
    fn new(i: usize, row: &GtkBox, detail: &GtkBox, history: Rc<RefCell<History>>) -> Self {
        let strip = GtkBox::new(Horizontal, 4);
        strip.add_css_class("load-meter");
        let tile = GtkBox::new(Vertical, 4);
        tile.add_css_class("load-tile");
        let class = if i == 0 { "load-cpu" } else { "load-ram" };
        for item in [&strip, &tile] {
            item.add_css_class(class);
        }
        let gauge = DrawingArea::builder()
            .content_width(32)
            .content_height(32)
            .valign(Align::Center)
            .build();
        let trace = reveal::Trace::default();
        trace.cancel_on_hide(&gauge);
        let ends = Rc::new(Cell::new((0., None)));
        let pos = ends.clone();
        let animation = trace.clone();
        gauge.set_draw_func(move |area, ctx, _, _| {
            dial(area, ctx, i, tween(pos.get(), animation.value()))
        });
        let label = Label::builder()
            .label("–")
            .width_request(40)
            .xalign(0.)
            .css_classes(["load-value"])
            .build();
        strip.append(&gauge);
        strip.append(&label);
        row.append(&strip);
        let line = GtkBox::new(Horizontal, 8);
        let title = Label::builder()
            .label(TITLES[i])
            .hexpand(true)
            .xalign(0.)
            .css_classes(["load-name"])
            .build();
        let large = Label::builder()
            .label("–")
            .css_classes(["load-number"])
            .build();
        line.append(&title);
        line.append(&large);
        let graph = DrawingArea::builder()
            .content_height(62)
            .hexpand(true)
            .build();
        graph.set_draw_func(move |a, c, _, _| plot(a, c, &history.borrow(), i));
        let caption = Label::builder()
            .label("Waiting for data")
            .xalign(0.)
            .css_classes(["load-caption"])
            .build();
        tile.append(&line);
        tile.append(&graph);
        tile.append(&caption);
        detail.append(&tile);
        Self {
            gauge,
            trace,
            ends,
            label,
            large,
            graph,
            caption,
            tile,
        }
    }
    fn set(&self, i: usize, v: Option<u8>, caption: &str) {
        let alarm = high(i, v);
        let before = tween(self.ends.get(), self.trace.value());
        let next = v.map(f64::from);
        if self.ends.get().1 != next {
            let from = before.or(next).unwrap_or_default();
            self.ends.set((from, next));
            if before.is_some() && next.is_some() && !crate::motion::calm() {
                self.trace.start(&self.gauge);
            } else {
                self.trace.finish();
            }
            self.gauge.queue_draw();
        }
        let text = percent(v);
        self.label.set_text(&text);
        self.large.set_text(&if alarm {
            format!("High  ·  {text}")
        } else {
            text
        });
        self.caption.set_text(caption);
        if let Some(parent) = self.gauge.parent() {
            set_css_class_active(&parent, "high", alarm);
        }
        set_css_class_active(&self.tile, "high", alarm);
        self.graph.queue_draw();
    }
}
pub(super) struct Monitor {
    panel: gtk4::Widget,
    button: Button,
    history: Rc<RefCell<History>>,
    meters: Rc<[Meter; 2]>,
}
impl Monitor {
    pub(super) fn attach(
        stage: &Rc<Stage>,
        tx: &async_channel::Sender<UiAction>,
        instance: u64,
    ) -> Self {
        let face = GtkBox::new(Horizontal, 0);
        let button = simple_button("", "System monitor", stage.toggle(Kind::Monitor));
        button.add_css_class("opens-menu");
        button.set_hexpand(true);
        let row = GtkBox::new(Horizontal, 6);
        row.set_halign(Align::Center);
        button.set_child(Some(&row));
        face.append(&button);
        let detail = GtkBox::new(Vertical, 9);
        detail.add_css_class("ember-desk");
        let title = header("System monitor", stage.toggle(Kind::Monitor));
        header_link(
            &title,
            "Details",
            "view-list-symbolic",
            "System, graphics and network details",
            tx,
            UiAction::DockPage(instance, DockPage::SystemLink(SystemLink::Monitor)),
        );
        detail.append(&title);
        let history = Rc::new(RefCell::new(History::default()));
        let meters: Rc<[Meter; 2]> = Rc::new(std::array::from_fn(|i| {
            Meter::new(i, &row, &detail, history.clone())
        }));
        detail.append(
            &Label::builder()
                .label("Last 60 seconds   ·   System-wide")
                .css_classes(["load-caption"])
                .build(),
        );
        stage.add(Kind::Monitor, &face, WIDTH, Some((&detail, 362, 376)));
        // Mapping the panel, not the face, keeps samples coming while expanded.
        let panel = face.parent().expect("stage attaches meter face");
        let send = tx.clone();
        panel.connect_map(move |_| send_ui_action(&send, UiAction::MetricsVisibilityChanged));
        let send = tx.clone();
        let h = history.clone();
        let visible_meters = meters.clone();
        let opener = button.downgrade();
        panel.connect_unmap(move |_| {
            h.borrow_mut().0.clear();
            // The next reading can be a polling interval away on a secondary
            // output. Never bring back the previous load or an old alert.
            for (i, m) in visible_meters.iter().enumerate() {
                m.set(i, None, "Waiting for data");
            }
            if let Some(b) = opener.upgrade() {
                b.set_tooltip_text(Some("System monitor"));
                access::label(&b, "System monitor");
            }
            send_ui_action(&send, UiAction::MetricsVisibilityChanged)
        });
        Self {
            panel,
            button,
            meters,
            history,
        }
    }
    pub(super) fn is_mapped(&self) -> bool {
        self.panel.is_mapped()
    }
    pub(super) fn sample(&self, sample: SystemMetrics) {
        if !self.is_mapped() {
            return;
        }
        let levels = values(sample);
        let mut data = self.history.borrow_mut();
        data.record(Reading {
            ms: chrono::Utc::now().timestamp_millis(),
            values: levels,
        });
        let mut hint = String::from("System monitor");
        for (i, m) in self.meters.iter().enumerate() {
            let val = levels[i];
            let line = if val.is_none() {
                "Unavailable".to_string()
            } else if let (1, Some((used, total))) = (i, sample.memory_kib) {
                format!(
                    "{:.1} of {:.1} GiB used",
                    used as f64 / 1048576.,
                    total as f64 / 1048576.
                )
            } else {
                format!("All cores   ·   Peak {}", percent(data.peak(i)))
            };
            m.set(i, val, &line);
            hint.push_str(&format!(
                "\n{}  {}{}  ·  {line}",
                TITLES[i],
                percent(val),
                if high(i, val) { " (high)" } else { "" }
            ));
        }
        self.button.set_tooltip_text(Some(&hint));
        access::label(&self.button, &hint);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn usage_distinguishes_idle_missing_and_high() {
        assert_eq!(values(SystemMetrics::default()), [None, None]);
        assert_eq!(
            values(SystemMetrics {
                cpu_valid: true,
                memory_kib: Some((0, 100)),
                ..Default::default()
            }),
            [Some(0), Some(0)]
        );
        for (i, threshold) in [(0, 95), (1, 90)] {
            assert!(!high(i, None));
            assert!(!high(i, Some(threshold - 1)));
            assert!(high(i, Some(threshold)));
        }
    }
    #[test]
    fn last_minute_does_not_invent_samples() {
        let mut h = History::default();
        for (ms, v) in [(0, 99), (4000, 44), (60000, 22), (60001, 22)] {
            h.record(Reading {
                ms,
                values: [Some(v), None],
            });
        }
        assert_eq!(h.0.len(), 3);
        assert_eq!(h.peak(0), Some(44));
        assert_eq!(h.peak(1), None);
        h.record(Reading {
            ms: 320,
            values: [Some(5), None],
        });
        assert_eq!(h.0.len(), 1);
    }
}
