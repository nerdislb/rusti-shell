//! Remaining capacity in the dock. The existing widget stream reports *used*.
use super::*;
use gtk4::{DrawingArea, cairo};
use rusti_core::widget::{
    WidgetData, WidgetPanelMeter, WidgetPanelSection, WidgetPanelState as State,
};
use std::f64::consts::{FRAC_PI_2, TAU};

pub(super) struct Quota {
    button: Button,
    row: GtkBox,
    list: GtkBox,
    source: RefCell<Option<WidgetData>>,
    last: RefCell<Vec<(WidgetPanelSection, Sweep)>>,
    clocks: RefCell<Vec<(Label, String, i64)>>,
}

fn reset_caption(window: &str, reset: i64, now: i64) -> String {
    let remaining = reset.saturating_sub(now).max(0);
    let minutes = remaining / 60 + i64::from(remaining % 60 != 0);
    let time = match minutes {
        0 => return format!("{window} · Awaiting update"),
        1..=59 => format!("{minutes}m"),
        60..=1439 => format!("{}h {:02}m", minutes / 60, minutes % 60),
        _ => format!("{}d {}h", minutes / 1440, minutes / 60 % 24),
    };
    format!("{window} · Resets in {time}")
}

// A reset does not prove that the new quota is full. Wait for the next reading.
fn expire(section: &mut WidgetPanelSection, now: i64) {
    if matches!(section.state, State::Stale | State::Unavailable) {
        return;
    }
    let mut changed = false;
    for meter in &mut section.meters {
        if meter.reset_at.is_some_and(|reset| reset <= now) && left(meter).is_some() {
            meter.state = State::Stale;
            meter.detail = "Awaiting update".into();
            changed = true;
        }
    }
    if changed {
        section.state = section
            .meters
            .iter()
            .filter(|m| left(m).is_some())
            .map(|m| m.state)
            .max_by_key(|s| match s {
                State::Critical => 2,
                State::Warning => 1,
                _ => 0,
            })
            .unwrap_or(State::Stale);
    }
}

fn low(section: &WidgetPanelSection) -> Option<(u8, State)> {
    if matches!(section.state, State::Stale | State::Unavailable) {
        return None;
    }
    section
        .meters
        .iter()
        .filter(|m| matches!(m.state, State::Warning | State::Critical))
        .filter_map(|m| Some((left(m)?, m.state)))
        .min_by_key(|m| m.0)
}

fn left(m: &WidgetPanelMeter) -> Option<u8> {
    m.percent
        .filter(|p| *p <= 100 && !matches!(m.state, State::Stale | State::Unavailable))
        .map(|p| 100 - p)
}

fn levels(section: &WidgetPanelSection) -> [Option<u8>; 2] {
    if matches!(section.state, State::Stale | State::Unavailable) {
        return [None, None];
    }
    let mut result = [None, None];
    for meter in &section.meters {
        if let Some(value) = left(meter) {
            let weekly = meter.label.split_whitespace().any(|w| w == "Weekly");
            let slot = &mut result[usize::from(weekly)];
            *slot = Some(value.min(slot.unwrap_or(100)));
        }
    }
    if result[0].is_none() {
        result.swap(0, 1);
    }
    result
}

fn name(title: &str) -> &str {
    match title {
        "Claude (Anthropic)" => "Claude",
        "OpenAI" => "Codex",
        _ => title,
    }
}

type Levels = [Option<f64>; 2];

#[derive(Default, Clone)]
struct Sweep {
    from: Levels,
    to: Levels,
    trace: reveal::Trace,
}

impl Sweep {
    fn sample(&self) -> Levels {
        let t = self.trace.value();
        std::array::from_fn(|i| match (self.from[i], self.to[i]) {
            (Some(start), Some(end)) if t < 1. => Some(start + (end - start) * t),
            (_, end) => end,
        })
    }
}

// Only compare live readings for the same provider and time windows.
// In particular, never turn a stale 5h meter into a weekly animation.
fn comparable(a: &WidgetPanelSection, b: &WidgetPanelSection) -> bool {
    let live = |s: &WidgetPanelSection| !matches!(s.state, State::Stale | State::Unavailable);
    a.title == b.title
        && live(a)
        && live(b)
        && a.meters.len() == b.meters.len()
        && a.meters.iter().zip(&b.meters).all(|(m, n)| {
            m.label == n.label && m.reset_at == n.reset_at && left(m).is_some() == left(n).is_some()
        })
}

fn ring(section: &WidgetPanelSection, sweep: Sweep) -> (Overlay, DrawingArea) {
    let values = sweep.to;
    let dot = DrawingArea::builder()
        .content_width(32)
        .content_height(32)
        .valign(Align::Center)
        .build();
    dot.add_css_class("ember-quota-ring");
    match section.state {
        State::Critical => dot.add_css_class("critical"),
        State::Warning => dot.add_css_class("warning"),
        _ if values[0].is_none() => dot.add_css_class("missing"),
        _ => {}
    }
    dot.set_draw_func(move |area, ctx, w, h| {
        let values = sweep.sample();
        let c = area.color();
        let ink = |opacity| {
            ctx.set_source_rgba(c.red().into(), c.green().into(), c.blue().into(), opacity)
        };
        ctx.translate(w as f64 / 2., h as f64 / 2.);
        ctx.set_line_width(2.);
        ctx.set_line_cap(cairo::LineCap::Round);
        for (i, level) in values.iter().enumerate() {
            if i == 1 && level.is_none() {
                continue;
            }
            let r = 14. - 3.4 * i as f64;
            if level.is_none() {
                ctx.set_dash(&[1., 4.], 0.);
            }
            ink(if level.is_some() { 0.21 } else { 0.65 });
            ctx.arc(0., 0., r, 0., TAU);
            let _ = ctx.stroke();
            if let Some(pct) = level.filter(|p| *p > 0.) {
                ink(if i == 0 { 1. } else { 0.72 });
                ctx.arc(0., 0., r, -FRAC_PI_2, TAU * pct / 100. - FRAC_PI_2);
                let _ = ctx.stroke();
            } else if *level == Some(0.) {
                ink(1.);
                ctx.arc(0., -r, 1.8, 0., TAU);
                let _ = ctx.fill();
            }
        }
    });
    let overlay = Overlay::new();
    overlay.set_child(Some(&dot));
    let mark: gtk4::Widget = if let Some(bytes) =
        crate::widget_dashboard::provider_logo("ai-usage", &section.title)
        && let Ok(texture) = gdk::Texture::from_bytes(&glib::Bytes::from_static(bytes))
    {
        let logo = Image::from_paintable(Some(&texture));
        logo.set_pixel_size(if section.title == "OpenAI" { 14 } else { 16 });
        if section.title == "OpenAI" {
            logo.add_css_class("ember-quota-icon");
        }
        logo.upcast()
    } else {
        let glyph = match section.title.as_str() {
            "Grok" | "SuperGrok" => "Ø",
            _ => "AI",
        };
        Label::new(Some(glyph)).upcast()
    };
    mark.set_halign(Align::Center);
    mark.set_valign(Align::Center);
    overlay.add_overlay(&mark);
    (overlay, dot)
}

fn text(s: &str, style: &str) -> Label {
    let label = Label::builder()
        .label(s)
        .xalign(0.)
        .hexpand(true)
        .single_line_mode(true)
        .ellipsize(pango::EllipsizeMode::End)
        .max_width_chars(1)
        .build();
    label.add_css_class(style);
    label.set_tooltip_text(Some(s));
    label
}

impl Quota {
    pub(super) fn attach(stage: &Rc<Stage>) -> Self {
        let face = GtkBox::new(Horizontal, 0);
        let button = simple_button("", "AI limits", stage.toggle(Kind::Quota));
        button.add_css_class("opens-menu");
        button.add_css_class("ember-quota");
        button.set_hexpand(true);
        let row = GtkBox::new(Horizontal, 5);
        row.set_halign(Align::Center);
        button.set_child(Some(&row));
        face.append(&button);
        let detail = GtkBox::new(Vertical, 9);
        detail.add_css_class("ember-desk");
        detail.append(&header("AI limits", stage.toggle(Kind::Quota)));
        let list = GtkBox::new(Vertical, 14);
        // Keep the full scrollbar hit area outside the right-aligned values.
        list.set_margin_end(4);
        let scroll = ScrolledWindow::builder()
            .css_classes(["ember-quota-scroll"])
            .overlay_scrolling(false)
            .child(&list)
            .vexpand(true)
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .build();
        detail.append(&scroll);
        let hint = Label::new(Some("Remaining  ·  Second ring for weekly limits"));
        hint.add_css_class("ember-quota-muted");
        detail.append(&hint);
        stage.add(Kind::Quota, &face, 48, Some((&detail, 400, 336)));
        Self {
            button,
            row,
            list,
            source: RefCell::default(),
            last: RefCell::default(),
            clocks: RefCell::default(),
        }
    }

    pub(super) fn update(&self, stage: &Rc<Stage>, data: Option<&WidgetData>) {
        if data.is_some() && self.source.borrow().as_ref() == data {
            return;
        }
        self.source.replace(data.cloned());
        self.render(stage, chrono::Utc::now().timestamp());
    }

    pub(super) fn tick(&self, stage: &Rc<Stage>) {
        let now = chrono::Utc::now().timestamp();
        if self.clocks.borrow().iter().any(|(_, _, when)| *when <= now) {
            self.render(stage, now);
            return;
        }
        for (label, window, reset) in self.clocks.borrow().iter() {
            let text = reset_caption(window, *reset, now);
            if label.text() != text.as_str() {
                label.set_text(&text);
            }
        }
    }

    fn render(&self, stage: &Rc<Stage>, now: i64) {
        self.clocks.borrow_mut().clear();
        let data = self.source.borrow();
        let mut sections = data
            .as_ref()
            .and_then(|d| d.panel.as_ref())
            .map(|p| p.sections.clone())
            .unwrap_or_default();
        for section in &mut sections {
            expire(section, now);
        }
        // Sample before unmapping, so a second reading during a sweep
        // continues from the displayed arc rather than the previous target.
        let previous: Vec<_> = self
            .last
            .take()
            .into_iter()
            .map(|(s, sweep)| (s, sweep.sample()))
            .collect();
        clear_box(&self.list);
        clear_box(&self.row);
        sections.sort_by_key(|s| match name(&s.title) {
            "Claude" => 0,
            "Codex" => 1,
            "Grok" | "SuperGrok" => 2,
            "Antigravity" => 3,
            _ => 4,
        });
        let mut hints = vec![];
        let alert = sections
            .iter()
            .take(4)
            .enumerate()
            .filter_map(|(i, s)| low(s).map(|(left, state)| (i, left, state)))
            .min_by_key(|a| a.1);
        for (i, sec) in sections.iter().enumerate() {
            let provider = name(&sec.title);
            let to = levels(sec).map(|p| p.map(f64::from));
            let from = previous
                .iter()
                .find(|(s, _)| comparable(s, sec))
                .map_or(to, |(_, v)| *v);
            let sweep = Sweep {
                from,
                to,
                ..Default::default()
            };
            let mut compact = None;
            if i < 4 {
                let (icon, dot) = ring(sec, sweep.clone());
                compact = Some(dot);
                if alert.is_some_and(|(index, _, _)| index == i) {
                    icon.add_css_class("quota-low");
                }
                self.row.append(&icon);
            }
            let group = GtkBox::new(Horizontal, 10);
            let (icon, detail) = ring(sec, sweep.clone());
            group.append(&icon);
            let column = GtkBox::new(Vertical, 3);
            column.set_hexpand(true);
            column.append(&text(provider, "ember-quota-name"));
            let mut lines = vec![];
            for m in &sec.meters {
                let row = GtkBox::new(Horizontal, 4);
                let caption = if m.detail.is_empty() {
                    m.label.clone()
                } else {
                    format!("{} · {}", m.label, m.detail)
                };
                let clock = text(&caption, "ember-quota-muted");
                if let Some(reset) = m.reset_at.filter(|_| {
                    left(m).is_some() && !matches!(sec.state, State::Stale | State::Unavailable)
                }) {
                    clock.set_text(&reset_caption(&m.label, reset, now));
                    self.clocks
                        .borrow_mut()
                        .push((clock.clone(), m.label.clone(), reset));
                } else if m.detail == "Reset time unknown" {
                    clock.set_text(&m.label);
                }
                row.append(&clock);
                let value = if matches!(sec.state, State::Stale) || m.state == State::Stale {
                    "Stale".to_string()
                } else if let Some(p) = left(m).filter(|_| sec.state != State::Unavailable) {
                    format!("{p}% left")
                } else {
                    "Unavailable".to_string()
                };
                lines.push(format!("{} {value}", m.label));
                let label = Label::new(Some(&value));
                label.add_css_class("ember-quota-meter");
                if left(m).is_some() && !matches!(sec.state, State::Stale | State::Unavailable) {
                    if m.state == State::Warning {
                        label.add_css_class("warning");
                    }
                    if m.state == State::Critical {
                        label.add_css_class("critical");
                    }
                }
                row.append(&label);
                column.append(&row);
            }
            if lines.is_empty() {
                column.append(&text("Unavailable", "ember-quota-muted"));
                lines.push("Unavailable".into());
            }
            hints.push(format!("{provider} · {}", lines.join(" · ")));
            group.append(&column);
            self.list.append(&group);
            if from
                .into_iter()
                .zip(to)
                .any(|(a, b)| a.zip(b).is_some_and(|(x, y)| (x - y).abs() >= 2.))
                && let Some(area) = compact
                    .as_ref()
                    .into_iter()
                    .chain([&detail])
                    .find(|a| a.is_mapped())
            {
                sweep.trace.cancel_on_hide(area);
                sweep.trace.start(area);
            }
            self.last.borrow_mut().push((sec.clone(), sweep));
        }
        if let Some((i, pct, state)) = alert {
            let tag = Label::new(Some(&format!("{pct}%")));
            tag.add_css_class("ember-quota-alert");
            if state == State::Critical {
                tag.add_css_class("critical");
            }
            tag.set_valign(Align::Center);
            tag.set_tooltip_text(Some(&format!("{} · {pct}% left", name(&sections[i].title))));
            self.row.append(&tag);
        }
        let count = sections.len().min(4);
        if count == 0 {
            self.row.append(&Label::new(Some("AI ?")));
            self.list
                .append(&text("No quota readings available", "ember-quota-muted"));
            hints.push("AI limits unavailable".into());
        }
        let hint = hints.join("\n");
        self.button.set_tooltip_text(Some(&hint));
        access::label(&self.button, &format!("AI limits\n{hint}"));
        stage.adjust(
            Kind::Quota,
            Some(48 + 37 * count.saturating_sub(1) as i32 + if alert.is_some() { 46 } else { 0 }),
            data.as_ref().is_none_or(|d| d.visible),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn countdown_rounds_up_and_expires_without_claiming_a_refill() {
        assert_eq!(reset_caption("5h", 8100, 0), "5h · Resets in 2h 15m");
        assert_eq!(
            reset_caption("Weekly", 93600, 0),
            "Weekly · Resets in 1d 2h"
        );
        assert_eq!(reset_caption("5h", 61, 60), "5h · Resets in 1m");
        let mut sec:WidgetPanelSection=serde_json::from_str(r#"{"title":"Test","state":"critical","meters":[{"label":"5h","percent":97,"reset_at":120,"state":"critical"},{"label":"Weekly","percent":83,"state":"warning"}]}"#).expect("input");
        expire(&mut sec, 119);
        assert_eq!(low(&sec), Some((3, State::Critical)));
        expire(&mut sec, 120);
        assert_eq!(low(&sec), Some((17, State::Warning)));
        assert_eq!(left(&sec.meters[0]), None);
        sec.state = State::Stale;
        assert_eq!(low(&sec), None);
    }

    #[test]
    fn quota_animation_never_reuses_an_expired_or_different_meter() {
        let mut original: WidgetPanelSection = serde_json::from_str(
            r#"{"title":"Test","meters":[{"label":"5h","percent":31,"reset_at":120}]}"#,
        )
        .expect("meter");
        let mut next = original.clone();
        next.meters[0].percent = Some(88);
        assert!(comparable(&original, &next));
        next.meters[0].label = "Weekly".into();
        assert!(!comparable(&original, &next));
        next.meters[0].label = "5h".into();
        next.meters[0].reset_at = Some(180);
        assert!(!comparable(&original, &next));
        next.meters[0].reset_at = Some(120);
        expire(&mut original, 120);
        assert!(!comparable(&original, &next));
    }

    #[test]
    fn rings_show_capacity_not_consumption() {
        let mut s = WidgetPanelSection {
            title: "Demo".into(),
            state: State::Ready,
            summary: String::new(),
            meters: vec![],
        };
        let m = |label: &str, p, state| WidgetPanelMeter {
            label: label.into(),
            reset_at: None,
            percent: p,
            detail: String::new(),
            state,
        };
        assert_eq!(levels(&s), [None, None]);
        s.meters.push(m("Weekly", Some(0), State::Ready));
        assert_eq!(levels(&s), [Some(100), None]);
        s.meters.push(m("5h", Some(20), State::Ready));
        s.meters.push(m("Gemini 5h", Some(100), State::Critical));
        assert_eq!(levels(&s), [Some(0), Some(100)]);
        s.meters[2].state = State::Stale;
        assert_eq!(levels(&s), [Some(80), Some(100)]);
        s.state = State::Unavailable;
        assert_eq!(levels(&s), [None, None]);
    }
}
