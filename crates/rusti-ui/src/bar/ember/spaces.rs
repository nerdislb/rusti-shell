//! Output-local workspaces, with the session's agent and focus state.
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

use async_channel::Sender;
use gtk4::{
    Align, Box as GtkBox, Button, Image, Label, Orientation, PolicyType, ScrolledWindow, glib,
    pango, prelude::*,
};
use rusti_core::control::AgentCounts;
use rusti_services::agents::AgentList;
use rusti_umbriel::{CompositorState, UmbrielAction};

use crate::{
    access,
    bar::{
        UiAction, clear_box, same_workspace_buttons, send_ui_action, set_css_class_active,
        update_workspace,
    },
    launcher::colors,
    model::WorkspaceView,
};

pub(super) struct Spaces {
    pub(super) compact: GtkBox,
    pub(super) detail: GtkBox,
    pub(crate) overview: Button,
    tx: Sender<UiAction>,
    toggle: Rc<dyn Fn()>,
    opener: Button,
    status_icon: Image,
    markers: GtkBox,
    ring: FocusRing,
    workspace: RefCell<String>,
    urgent: RefCell<String>,
    windows: Cell<Option<u32>>,
    agent_counts: Cell<Option<AgentCounts>>,
    count: Label,
    timer_text: Label,
    list: GtkBox,
    rows: RefCell<Vec<WorkspaceRow>>,
    last: RefCell<Vec<WorkspaceView>>,
    mode: Rc<RefCell<Mode>>,
    layouts: [Button; 4],
    window_toggle: Button,
    window_state: Label,
    agents: Button,
    agent_count: Label,
    activity: Label,
    focus: Button,
    focus_state: Label,
}

// Use the original duration even when the bar is rebuilt midway through a session.
struct FocusRing {
    canvas: gtk4::DrawingArea,
    window: Rc<Cell<Option<(Instant, Duration)>>>,
    ticker: Rc<RefCell<Option<glib::JoinHandle<()>>>>,
}

fn fraction_left(end: Instant, duration: Duration, now: Instant) -> f64 {
    (end.saturating_duration_since(now).as_secs_f64() / duration.as_secs_f64().max(1.)).min(1.)
}

impl FocusRing {
    fn new() -> Self {
        let canvas = gtk4::DrawingArea::builder()
            .content_width(30)
            .content_height(30)
            .halign(Align::Center)
            .valign(Align::Center)
            .can_target(false)
            .css_classes(["ember-spaces-peach"])
            .visible(false)
            .build();
        let window = Rc::new(Cell::new(None));
        let current = window.clone();
        canvas.set_draw_func(move |area, ctx, w, h| {
            let Some((end, duration)) = current.get() else {
                return;
            };
            let color = area.color();
            let start = -std::f64::consts::FRAC_PI_2;
            let remaining = fraction_left(end, duration, Instant::now());
            ctx.translate(w as f64 / 2., h as f64 / 2.);
            ctx.set_line_width(1.8);
            ctx.set_line_cap(gtk4::cairo::LineCap::Round);
            for (part, alpha) in [(1., 0.20), (remaining, 1.)] {
                if part > 0. {
                    ctx.set_source_rgba(
                        color.red().into(),
                        color.green().into(),
                        color.blue().into(),
                        alpha,
                    );
                    ctx.arc(0., 0., 13., start, start + std::f64::consts::TAU * part);
                    let _ = ctx.stroke();
                }
            }
        });
        let ticker = Rc::new(RefCell::new(None));
        let timer = ticker.clone();
        let state = window.clone();
        canvas.connect_map(move |area| Self::start(area, &timer, state.get()));
        let timer = ticker.clone();
        canvas.connect_unmap(move |_| {
            if let Some(task) = timer.take() {
                task.abort();
            }
        });
        Self {
            canvas,
            window,
            ticker,
        }
    }

    fn sync(&self, next: Option<(Instant, Duration)>) {
        if self.window.replace(next) == next {
            return;
        }
        let mapped = self.canvas.is_mapped();
        self.canvas.set_visible(next.is_some());
        // A newly visible canvas is started by map, exactly once.
        if mapped && next.is_some() {
            Self::start(&self.canvas, &self.ticker, next);
        }
    }

    fn start(
        area: &gtk4::DrawingArea,
        ticker: &RefCell<Option<glib::JoinHandle<()>>>,
        next: Option<(Instant, Duration)>,
    ) {
        if let Some(task) = ticker.take() {
            task.abort();
        }
        area.queue_draw();
        let Some((end, span)) = next else { return };
        let canvas = area.downgrade();
        let interval = Duration::from_secs((span.as_secs() / 120).clamp(1, 30));
        ticker.replace(Some(glib::spawn_future_local(async move {
            while Instant::now() < end {
                glib::timeout_future(interval).await;
                let Some(area) = canvas.upgrade().filter(|a| a.is_mapped()) else {
                    break;
                };
                area.queue_draw();
            }
        })));
    }
}

impl Drop for FocusRing {
    fn drop(&mut self) {
        if let Some(task) = self.ticker.take() {
            task.abort();
        }
    }
}

// A 30 px focus ring, a five-position strip and room for the hit target.
pub(super) const WIDTH: i32 = 88;

const LAYOUTS: [(&str, &str, &str); 4] = [
    ("scrolling", "Scrolling", "view-dual-symbolic"),
    ("dwindle", "Dwindle", "view-grid-symbolic"),
    ("master", "Master", "sidebar-show-symbolic"),
    ("stacking", "Stacking", "edit-copy-symbolic"),
];

#[derive(Default, PartialEq)]
struct Mode {
    layout: Option<(&'static str, &'static str, &'static str)>,
    focused: bool,
    window: Option<(String, bool)>,
}

impl Mode {
    fn read(state: &CompositorState, output: &str) -> Self {
        let Some(ws) = state
            .workspaces()
            .iter()
            .find(|w| w.output == output && w.active)
        else {
            return Self::default();
        };
        // A layer grab temporarily clears window.active. Use Umbriel's
        // remembered focus for this workspace, never a global fallback.
        let window = state.windows().iter().find(|w| {
            w.workspace == ws.id
                && w.output == output
                && w.visible
                && !w.minimized
                && !w.id.is_empty()
                && w.id == ws.focused_window
        });
        Self {
            layout: LAYOUTS.into_iter().find(|(name, _, _)| *name == ws.layout),
            focused: ws.focused,
            window: window.map(|w| (w.id.clone(), w.floating)),
        }
    }

    fn stacking(&self) -> bool {
        matches!(self.layout, Some(("stacking", _, _)))
    }

    fn floating(&self) -> bool {
        matches!(self.window, Some((_, true)))
    }

    fn target(&self) -> Option<&str> {
        if self.stacking() || self.layout.is_none() {
            return None;
        }
        self.window.as_ref().map(|(id, _)| id.as_str())
    }
}

// Enough room for four full rows and a hint of scrolling on larger lists.
pub(super) fn panel_size(count: usize) -> (i32, i32) {
    (312, 334 + 45 * count.clamp(1, 4) as i32)
}

// Above five spaces a moving window of dots would leave the current
// mark stuck in the middle. Slide a 10 px thumb along a 44 px rail instead.
fn thumb_offset(count: usize, active: usize) -> i32 {
    let last = count.saturating_sub(1).max(1);
    (34. * active.min(last) as f64 / last as f64).round() as i32
}

struct WorkspaceRow {
    button: Button,
    previews: GtkBox,
    dot: Label,
    windows: Label,
}

// Use Desk's fixed palette, never a workspace name as CSS or markup.
fn project_dot(ws: &WorkspaceView, colors: &colors::Colors) -> Option<pango::AttrList> {
    if !ws.unique_name || ws.urgent {
        return None;
    }
    let project = colors.get(&ws.name)?;
    let (_, _, hex, _) = colors::PALETTE.iter().find(|(key, ..)| key == project)?;
    let color = pango::Color::parse(hex).ok()?;
    let attrs = pango::AttrList::new();
    attrs.insert(pango::AttrColor::new_foreground(
        color.red(),
        color.green(),
        color.blue(),
    ));
    Some(attrs)
}

fn label(text: &str, class: &str) -> Label {
    let label = Label::new(Some(text));
    label.add_css_class(class);
    label.set_single_line_mode(true);
    label.set_ellipsize(pango::EllipsizeMode::End);
    label.set_xalign(0.0);
    label
}

fn icon(name: &str, size: i32) -> Image {
    let image = Image::from_icon_name(name);
    image.set_pixel_size(size);
    image
}

fn button(child: &impl IsA<gtk4::Widget>, title: &str) -> Button {
    let b = Button::builder()
        .child(child)
        .focusable(false)
        .has_frame(false)
        .build();
    b.add_css_class("ember-spaces-button");
    b.set_tooltip_text(Some(title));
    access::label(&b, title);
    b
}

fn dispatch(button: &Button, tx: &Sender<UiAction>, action: UiAction, toggle: &Rc<dyn Fn()>) {
    let tx = tx.clone();
    let toggle = toggle.clone();
    button.connect_clicked(move |_| {
        toggle();
        send_ui_action(&tx, action.clone());
    });
}

fn online_counts(list: &AgentList) -> Option<AgentCounts> {
    list.online.then(|| list.counts())
}

fn agent_summary(counts: Option<AgentCounts>) -> String {
    let Some(counts) = counts else {
        return "Unavailable".into();
    };
    let parts: Vec<_> = [
        (counts.blocked, "waiting"),
        (counts.error, "failed"),
        (counts.working, "working"),
        (counts.finished, "finished"),
        (counts.idle, "idle"),
    ]
    .into_iter()
    .filter(|(count, _)| *count != 0)
    .map(|(count, status)| format!("{count} {status}"))
    .collect();
    if parts.is_empty() {
        "No agents".into()
    } else {
        parts.join(" · ")
    }
}

// Only alerts and Focus add text to the compact position indicator.
struct CompactStat {
    icon: &'static str,
    text: String,
    alert: Option<&'static str>,
}

fn compact_stat(agents: Option<AgentCounts>, focus: bool) -> CompactStat {
    let (icon, count, alert) = match agents.and_then(crate::agents::badge) {
        Some((n, state @ "state-warning")) => ("dialog-question-symbolic", Some(n), Some(state)),
        Some((n, state @ "state-critical")) => ("dialog-error-symbolic", Some(n), Some(state)),
        _ if focus => ("alarm-symbolic", None, None),
        _ => ("view-paged-symbolic", None, None),
    };
    let text = match count.filter(|_| !focus) {
        Some(n) if n > 99 && alert.is_some() => "99+".into(),
        Some(n) => n.to_string(),
        None => String::new(),
    };
    CompactStat { icon, text, alert }
}

// Wait for row allocation on open, then leave the user's scroll position alone.
fn reveal_active(list: &GtkBox) {
    let weak = list.downgrade();
    glib::idle_add_local_once(move || {
        if let Some(list) = weak.upgrade().filter(|l| l.is_mapped())
            && let Some(viewport) = list.parent().and_downcast::<gtk4::Viewport>()
            && let Some(active) =
                access::children(list.upcast_ref()).find(|row| row.has_css_class("active"))
            && let Some(bounds) = active.compute_bounds(&list)
            && let Some(scroll) = viewport.vadjustment()
        {
            scroll.clamp_page(bounds.y().into(), (bounds.y() + bounds.height()).into());
        }
    });
}

impl Spaces {
    pub(super) fn new(tx: &Sender<UiAction>, toggle: impl Fn() + 'static, instance: u64) -> Self {
        let toggle: Rc<dyn Fn()> = Rc::new(toggle);
        let compact = GtkBox::new(Orientation::Horizontal, 0);
        let face = GtkBox::new(Orientation::Horizontal, 2);
        face.set_halign(Align::Center);
        let status_icon = icon("view-paged-symbolic", 16);
        status_icon.add_css_class("ember-space-symbol");
        let ring = FocusRing::new();
        let badge = gtk4::Overlay::new();
        badge.set_child(Some(&status_icon));
        badge.set_size_request(30, 30);
        badge.add_overlay(&ring.canvas);
        badge.set_valign(Align::Center);
        face.append(&badge);

        let middle = GtkBox::new(Orientation::Vertical, 3);
        middle.set_valign(Align::Center);
        let count = label("", "ember-spaces-count");
        let timer_text = label("", "ember-spaces-timer");
        for caption in [&count, &timer_text] {
            caption.set_halign(Align::Center);
            caption.set_visible(false);
            middle.append(caption);
        }
        let markers = GtkBox::new(Orientation::Horizontal, 4);
        markers.set_halign(Align::Center);
        middle.append(&markers);
        face.append(&middle);
        // At the narrowest size there is room for the position or a
        // live alert/timer. Give the latter priority until it clears.
        compact.connect_css_classes_notify(move |face| {
            let tight = face.has_css_class("tight");
            let status = face.has_css_class("has-status");
            badge.set_visible(!tight || status);
            middle.set_visible(!tight || !status);
        });
        let opener = button(&face, "Workspaces");
        opener.add_css_class("ember-spaces-opener");
        opener.add_css_class("opens-menu");
        opener.set_hexpand(true);
        let open = toggle.clone();
        opener.connect_clicked(move |_| open());
        compact.append(&opener);

        let detail = GtkBox::new(Orientation::Vertical, 6);
        detail.add_css_class("ember-spaces-detail");
        let heading = GtkBox::new(Orientation::Horizontal, 8);
        let title = label("Workspaces", "ember-spaces-title");
        title.set_hexpand(true);
        heading.append(&title);
        heading.append(&icon("pan-down-symbolic", 16));
        let close = button(&heading, "Collapse workspaces");
        close.add_css_class("opens-menu");
        let collapse = toggle.clone();
        close.connect_clicked(move |_| collapse());
        detail.append(&close);

        let list = GtkBox::new(Orientation::Vertical, 3);
        list.connect_map(reveal_active);
        let scroll = ScrolledWindow::new();
        scroll.set_policy(PolicyType::Never, PolicyType::Automatic);
        scroll.set_vexpand(true);
        scroll.set_overlay_scrolling(false);
        scroll.set_child(Some(&list));
        detail.append(&scroll);

        let mode = Rc::new(RefCell::new(Mode::default()));
        let choices = GtkBox::new(Orientation::Horizontal, 3);
        choices.set_homogeneous(true);
        choices.add_css_class("ember-layouts");
        let layouts = LAYOUTS.map(|(layout, name, _)| {
            let b = button(
                &Label::new(Some(name)),
                &format!("Workspace layout · {name}"),
            );
            b.set_sensitive(false);
            let state = mode.clone();
            let send = tx.clone();
            b.connect_clicked(move |_| {
                if state.borrow().focused {
                    send_ui_action(
                        &send,
                        UiAction::Umbriel(UmbrielAction::WorkspaceSetLayout { layout }),
                    );
                }
            });
            choices.append(&b);
            b
        });
        detail.append(&choices);
        let window = GtkBox::new(Orientation::Horizontal, 8);
        let caption = label("Active window", "ember-spaces-name");
        caption.set_hexpand(true);
        let window_state = label("None", "ember-spaces-count");
        window.append(&caption);
        window.append(&window_state);
        window.append(&icon("object-flip-horizontal-symbolic", 16));
        let window_toggle = button(&window, "Float or tile the active window");
        window_toggle.set_sensitive(false);
        let state = mode.clone();
        let send = tx.clone();
        window_toggle.connect_clicked(move |_| {
            if let Some(id) = state.borrow().target() {
                send_ui_action(
                    &send,
                    UiAction::Umbriel(UmbrielAction::WindowToggleFloating { window: id.into() }),
                );
            }
        });
        detail.append(&window_toggle);

        let summary = GtkBox::new(Orientation::Vertical, 3);
        summary.set_valign(Align::Center);
        let header = GtkBox::new(Orientation::Horizontal, 8);
        let agents_label = label("Agents", "ember-spaces-name");
        agents_label.set_hexpand(true);
        let agent_count = label("", "ember-spaces-peach");
        header.append(&agents_label);
        header.append(&agent_count);
        header.append(&icon("go-next-symbolic", 14));
        summary.append(&header);
        let activity = label("Unavailable", "ember-spaces-count");
        activity.set_max_width_chars(1);
        activity.set_hexpand(true);
        summary.append(&activity);
        let agents = button(&summary, "Open agents");
        agents.add_css_class("ember-spaces-agents");
        agents.add_css_class("ember-next-page");
        let send = tx.clone();
        agents.connect_clicked(move |_| {
            send_ui_action(
                &send,
                UiAction::DockPage(instance, crate::bar::DockPage::Agents),
            )
        });
        detail.append(&agents);

        let status = GtkBox::new(Orientation::Horizontal, 8);
        let focus_label = label("Focus", "ember-spaces-name");
        focus_label.set_hexpand(true);
        let focus_state = label("Off", "ember-spaces-count");
        status.append(&focus_label);
        status.append(&icon("alarm-symbolic", 16));
        status.append(&focus_state);
        let focus = button(&status, "Toggle focus mode");
        focus.add_css_class("keeps-card");
        access::pressed(&focus, false);
        let send = tx.clone();
        focus.connect_clicked(move |_| send_ui_action(&send, UiAction::Focus(None, None)));
        detail.append(&focus);

        let footer = GtkBox::new(Orientation::Horizontal, 6);
        footer.set_homogeneous(true);
        let overview = button(&Label::new(Some("Overview")), "Workspace overview");
        let desk = button(
            &Label::new(Some("Manage spaces")),
            "Manage workspaces in Rusti Desk",
        );
        dispatch(&overview, tx, UiAction::ToggleOverview, &toggle);
        dispatch(&desk, tx, UiAction::Desk(Some("--spaces")), &toggle);
        footer.append(&overview);
        footer.append(&desk);
        footer.add_css_class("ember-spaces-actions");
        detail.append(&footer);
        Self {
            compact,
            detail,
            overview,
            tx: tx.clone(),
            toggle,
            opener,
            status_icon,
            markers,
            ring,
            workspace: RefCell::new("Spaces".into()),
            urgent: RefCell::default(),
            windows: Cell::default(),
            agent_counts: Cell::default(),
            count,
            timer_text,
            list,
            rows: RefCell::default(),
            last: RefCell::default(),
            mode,
            layouts,
            window_toggle,
            window_state,
            agents,
            agent_count,
            activity,
            focus,
            focus_state,
        }
    }

    pub(super) fn sync_layout(&self, state: &CompositorState, output: &str) {
        let mode = Mode::read(state, output);
        if *self.mode.borrow() == mode {
            return;
        }
        for (button, layout) in self.layouts.iter().zip(LAYOUTS) {
            let selected = mode.layout == Some(layout);
            set_css_class_active(button, "active", selected);
            access::pressed(button, selected);
            // workspace-set-layout only targets the focused output.
            button.set_sensitive(mode.focused);
        }
        let (name, hint) = if mode.stacking() {
            (
                "All floating",
                "Choose a tiling layout to tile individual windows",
            )
        } else if mode.target().is_none() {
            ("None", "No active window")
        } else if mode.floating() {
            ("Floating", "Tile active window · Super + T")
        } else {
            ("Tiled", "Float active window · Super + T")
        };
        self.window_state.set_text(name);
        self.window_toggle.set_sensitive(mode.target().is_some());
        self.window_toggle.set_tooltip_text(Some(hint));
        access::label(&self.window_toggle, hint);
        access::pressed(&self.window_toggle, mode.floating() || mode.stacking());
        self.mode.replace(mode);
        self.sync_compact();
    }

    fn sync_compact(&self) {
        let focus = self.timer_text.get_visible();
        let caption = self.workspace.borrow();
        let windows = self.windows.get();
        let stat = compact_stat(self.agent_counts.get(), focus);
        let urgent = self.urgent.borrow();
        let mode = self.mode.borrow();
        let show_mode = urgent.is_empty() && stat.alert.is_none() && !focus;
        let symbol = if !urgent.is_empty() && stat.alert.is_none() && !focus {
            "dialog-warning-symbolic"
        } else if show_mode && mode.floating() && !mode.stacking() {
            "focus-windows-symbolic"
        } else if show_mode && let Some((_, _, icon)) = mode.layout {
            icon
        } else {
            stat.icon
        };
        set_css_class_active(
            &self.status_icon,
            "floating",
            show_mode && (mode.floating() || mode.stacking()),
        );
        set_css_class_active(&self.opener, "urgent", !urgent.is_empty());
        set_css_class_active(
            &self.compact,
            "has-status",
            focus || stat.alert.is_some() || !urgent.is_empty(),
        );
        if self.status_icon.icon_name().as_deref() != Some(symbol) {
            self.status_icon.set_icon_name(Some(symbol));
        }
        self.count.set_text(&stat.text);
        self.count.set_visible(!stat.text.is_empty());
        for class in ["state-warning", "state-critical"] {
            let active = stat.alert == Some(class);
            set_css_class_active(&self.count, class, active);
            set_css_class_active(&self.status_icon, class, active);
        }
        let mut title = windows.map_or_else(
            || "Workspaces".into(),
            |n| format!("Workspace {} · {}", caption, window_count(n)),
        );
        if let Some((_, name, _)) = mode.layout {
            title.push_str(&format!(" · {name}"));
            if mode.floating() && !mode.stacking() {
                title.push_str(" · Floating window");
            }
        }
        if !urgent.is_empty() {
            title.push_str(&format!(" · Urgent workspaces · {urgent}"));
        }
        if focus {
            title.push_str(&format!(" · Focus · {}", self.focus_state.text()));
        }
        if stat.alert.is_some() {
            title.push_str(&format!(" · Agents · {}", self.activity.text()));
        }
        self.opener.set_tooltip_text(Some(&title));
        access::label(&self.opener, &title);
    }

    pub(super) fn update(
        &self,
        workspaces: &[WorkspaceView],
        colors: &colors::Colors,
        previews: &std::collections::HashMap<String, Vec<String>>,
    ) {
        let active = workspaces.iter().position(|row| row.active || row.focused);
        let selected = active.and_then(|i| workspaces.get(i));
        let count = workspaces.len();
        let track = count > 5 && active.is_some();
        let marks = if track { 1 } else { count.min(5) };
        set_css_class_active(&self.markers, "ember-space-track", track);
        if access::children(self.markers.upcast_ref()).count() != marks {
            clear_box(&self.markers);
            for _ in 0..marks {
                let mark = GtkBox::new(Orientation::Horizontal, 0);
                mark.set_valign(Align::Center);
                mark.add_css_class("ember-space-mark");
                self.markers.append(&mark);
            }
        }
        for (i, mark) in access::children(self.markers.upcast_ref()).enumerate() {
            let index = if track { active.unwrap_or(0) } else { i };
            mark.set_margin_start(if track { thumb_offset(count, index) } else { 0 });
            set_css_class_active(&mark, "occupied", workspaces[index].occupied);
            set_css_class_active(&mark, "current", Some(index) == active);
            set_css_class_active(&mark, "urgent", workspaces[index].urgent);
        }
        self.urgent.replace(
            workspaces
                .iter()
                .filter(|ws| ws.urgent)
                .map(|ws| ws.index.to_string())
                .collect::<Vec<_>>()
                .join(", "),
        );
        let caption = selected.map_or_else(String::new, |ws| {
            if ws.label == ws.index.to_string() {
                ws.label.clone()
            } else {
                format!("{} · {}", ws.index, ws.label)
            }
        });
        self.workspace.replace(caption);
        self.windows.set(selected.map(|ws| ws.window_count));
        self.sync_compact();

        // A changed target must not inherit the previous button's pending click.
        let mut last = self.last.borrow_mut();
        let mut rows = self.rows.borrow_mut();
        if !same_workspace_buttons(&last, workspaces) {
            clear_box(&self.list);
            rows.clear();
            for ws in workspaces {
                let content = GtkBox::new(Orientation::Horizontal, 9);
                let dot = Label::new(Some(&ws.index.to_string()));
                dot.set_valign(Align::Center);
                dot.set_max_width_chars(3);
                dot.set_ellipsize(pango::EllipsizeMode::End);
                dot.add_css_class("ember-space-index");
                content.append(&dot);
                let title = if ws.label == ws.index.to_string() {
                    format!("Space {}", ws.index)
                } else {
                    ws.label.clone()
                };
                let name = label(&title, "ember-spaces-name");
                name.set_max_width_chars(1);
                name.set_hexpand(true);
                content.append(&name);
                let icons = GtkBox::new(Orientation::Horizontal, 3);
                content.append(&icons);
                let value = label("", "ember-spaces-count");
                content.append(&value);
                let row = button(&content, "Switch workspace");
                let action = UmbrielAction::WorkspaceSwitch {
                    workspace: ws.index,
                    output: (!ws.output.is_empty()).then(|| ws.output.clone()),
                };
                dispatch(&row, &self.tx, UiAction::Umbriel(action), &self.toggle);
                self.list.append(&row);
                rows.push(WorkspaceRow {
                    button: row,
                    previews: icons,
                    dot,
                    windows: value,
                });
            }
            workspaces.clone_into(&mut last);
        }
        for (ws, row) in workspaces.iter().zip(rows.iter()) {
            row.dot.set_attributes(project_dot(ws, colors).as_ref());
            clear_box(&row.previews);
            let theme = gtk4::IconTheme::for_display(&self.list.display());
            for app in previews
                .get(&ws.id)
                .into_iter()
                .flatten()
                .filter(|name| theme.has_icon(name))
                .take(3)
            {
                row.previews.append(&icon(app, 17));
            }
            row.previews
                .set_visible(row.previews.first_child().is_some());
            let count = if ws.window_count == 0 {
                "Empty".to_owned()
            } else {
                window_count(ws.window_count)
            };
            row.windows.set_text(&count);
            update_workspace(&row.button, ws);
            set_css_class_active(&row.button, "ember-current-space", ws.active || ws.focused);
        }
    }

    pub(super) fn update_agents(&self, list: &AgentList) {
        let counts = online_counts(list);
        self.agent_counts.set(counts);
        let summary = agent_summary(counts);
        self.activity.set_text(&summary);
        let total = if list.online {
            list.agents.len().to_string()
        } else {
            String::new()
        };
        self.agent_count.set_text(&total);
        let title = format!("Agents · {summary}");
        self.agents.set_tooltip_text(Some(&title));
        access::label(&self.agents, &title);
        self.sync_compact();
    }

    pub(crate) fn sync_focus(
        &self,
        active: bool,
        deadline: Option<Instant>,
        duration: Option<Duration>,
    ) {
        self.ring.sync(deadline.filter(|_| active).zip(duration));
        let end = deadline.filter(|_| active).map(|d| {
            let until = chrono::Local::now() + d.saturating_duration_since(Instant::now());
            until.format("%H:%M").to_string()
        });
        let value = end.as_ref().map_or_else(
            || if active { "On".into() } else { "Off".into() },
            |time| format!("Until {time}"),
        );
        if self.focus_state.text() != value.as_str() {
            self.focus_state.set_text(&value);
            self.timer_text.set_text(end.as_deref().unwrap_or("Focus"));
            self.timer_text.set_visible(active);
            self.sync_compact();
            set_css_class_active(&self.focus, "active", active);
            access::pressed(&self.focus, active);
            if self.focus.has_focus() && self.focus.is_mapped() {
                self.focus
                    .announce(&value, gtk4::AccessibleAnnouncementPriority::Medium);
            }
        }
    }
}

fn window_count(n: u32) -> String {
    format!("{n} window{}", if n == 1 { "" } else { "s" })
}

pub(crate) const CSS: &str = r#"
.ember-spaces-detail { padding: 10px 11px 12px; }
button.ember-spaces-button {
    background: transparent;
    border: 0;
    box-shadow: none;
    border-radius: 12px;
    min-width: 0;
    min-height: 34px;
    margin: 0;
    padding: 0 10px;
    color: @rusti_fg;
    font-size: 14px;
}
button.ember-spaces-opener { padding: 0 5px 0 2px; }
.ember-space-symbol { color: alpha(@rusti_fg, 0.81); }
.ember-space-symbol.floating { color: @rusti_accent; }
.ember-layouts button.ember-spaces-button {
    padding: 0 2px;
    background: alpha(@rusti_fg, 0.06);
    font-size: 13px;
}
.ember-layouts button.ember-spaces-button.active { color: @rusti_accent; }
.ember-spaces-detail button.ember-spaces-button { min-height: 42px; }
button.ember-spaces-button.active {
    background: alpha(@rusti_accent, 0.14);
    box-shadow: inset 0 0 0 1px alpha(@rusti_accent, 0.28);
}
button.ember-spaces-button:hover { background: alpha(#ffffff, 0.12); }
button.ember-spaces-button:disabled { color: alpha(@rusti_fg, 0.54); }
.ember-spaces-title { font-size: 21px; font-weight: 650; }
.ember-spaces-name { font-size: 15px; font-weight: 575; }
.ember-spaces-count { font-size: 13px; color: alpha(@rusti_fg, 0.8); }
.ember-space-index {
    min-width: 26px; min-height: 26px; border-radius: 9px;
    background: alpha(@rusti_fg,0.07); color: @rusti_muted;
    font-size: 14px; font-feature-settings: "tnum"; font-weight: 720;
}
.ember-spaces-button.active .ember-space-index {
    color: mix(@rusti_accent,@rusti_fg,0.36);
    background: linear-gradient(150deg,alpha(@rusti_accent,0.27),alpha(@rusti_accent,0.09));
    box-shadow: inset 0 0 0 1px alpha(@rusti_accent,0.32),inset 0 1px alpha(@rusti_fg,0.19);
}
.ember-space-mark { min-width: 4px; min-height: 5px; border-radius: 3px; background: alpha(@rusti_fg,0.28); }
.ember-space-mark.occupied { background: alpha(@rusti_fg,0.66); }
.ember-space-mark.current { min-width: 14px; background: mix(@rusti_accent,@rusti_fg,0.22); }
.ember-space-track { min-width: 44px; border-radius: 3px; background: alpha(@rusti_fg,0.19); }
.ember-space-track .ember-space-mark.current { min-width: 10px; }
.ember-space-mark.urgent { min-height: 9px; background: @rusti_error; }
button.ember-spaces-opener.urgent { box-shadow: inset 0 -2px @rusti_error; }
.ember-spaces-peach,
.ember-spaces-button.active .ember-spaces-count { color: @rusti_accent; }
.ember-spaces-button.urgent .ember-space-index { color: @rusti_error; }
.ember-spaces-opener .state-warning { color: @rusti_warning; }
.ember-spaces-opener .state-critical { color: @rusti_error; }
.ember-spaces-timer { font-size: 13px; font-feature-settings: "tnum"; }
.ember-spaces-detail button.ember-spaces-agents {
    border-top: 1px solid alpha(#ffffff, 0.12);
    border-bottom: 1px solid alpha(#ffffff, 0.12);
    min-height: 62px;
}
.ember-spaces-actions button.ember-spaces-button {
    background: alpha(#ffffff, 0.08);
    min-height: 36px;
    font-weight: 570;
}
.ember-spaces-actions button.ember-spaces-button:hover { background: alpha(#ffffff, 0.18); }
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use rusti_services::agents::{Agent, AgentState, Need};

    #[test]
    fn floating_target_follows_the_local_workspace_even_during_a_menu_grab() {
        use rusti_umbriel::{UmbrielEvent, Window, Workspace};
        let mut state = CompositorState::new();
        let mut ws = Workspace {
            id: "ws-2".into(),
            output: "B".into(),
            active: true,
            layout: "scrolling".into(),
            focused_window: "win-1".into(),
            ..Workspace::default()
        };
        let mut win = Window {
            id: "win-1".into(),
            output: "A".into(),
            workspace: "ws-2".into(),
            visible: true,
            ..Window::default()
        };
        state.apply_event(UmbrielEvent::Workspaces(vec![ws.clone()]));
        state.apply_event(UmbrielEvent::Windows(vec![win.clone()]));
        assert!(Mode::read(&state, "B").target().is_none());
        win.output = "B".into();
        state.apply_event(UmbrielEvent::Windows(vec![win.clone()]));
        let local = Mode::read(&state, "B");
        assert!(!local.focused && !local.floating());
        assert_eq!(local.target(), Some("win-1"));
        win.floating = true;
        state.apply_event(UmbrielEvent::Windows(vec![win]));
        assert!(Mode::read(&state, "B").floating());
        ws.layout = "stacking".into();
        state.apply_event(UmbrielEvent::Workspaces(vec![ws]));
        assert!(Mode::read(&state, "B").target().is_none());
        assert!(Mode::read(&state, "A").target().is_none());
    }

    #[test]
    fn page_indicators_follow_the_active_space_without_growing_the_face() {
        for count in 6..=35 {
            assert_eq!(thumb_offset(count, 0), 0);
            assert_eq!(thumb_offset(count, count - 1), 34);
            for active in 1..count {
                assert!(thumb_offset(count, active) > thumb_offset(count, active - 1));
            }
        }
        assert_eq!(panel_size(1), (312, 379));
        assert_eq!(panel_size(20), panel_size(4));
    }

    #[test]
    fn unavailable_distinct_from_empty_and_agent_titles_stay_private() {
        let mut list = AgentList::default();
        assert_eq!(agent_summary(online_counts(&list)), "Unavailable");
        list.online = true;
        assert_eq!(agent_summary(online_counts(&list)), "No agents");
        for state in [
            AgentState::Idle,
            AgentState::Working,
            AgentState::Blocked(Need::Permission),
        ] {
            list.agents.push(Agent {
                address: "private".into(),
                space: "private".into(),
                app: "private".into(),
                name: "private".into(),
                state,
                since_ms: 0,
                helper: false,
                helpers: 0,
            });
        }
        assert_eq!(
            agent_summary(online_counts(&list)),
            "1 waiting · 1 working · 1 idle"
        );
        list.online = false;
        assert_eq!(agent_summary(online_counts(&list)), "Unavailable");
        assert_eq!(compact_stat(online_counts(&list), false).text, "");
    }

    #[test]
    fn only_waiting_or_failed_agents_show_a_count() {
        let mut counts = AgentCounts {
            blocked: 1,
            error: 3,
            working: 2,
            finished: 1,
            idle: 5,
        };
        let stat = compact_stat(Some(counts), false);
        assert_eq!(stat.text, "1");
        assert_eq!(stat.icon, "dialog-question-symbolic");
        assert_eq!(stat.alert, Some("state-warning"));
        counts.blocked = 0;
        let stat = compact_stat(Some(counts), false);
        assert_eq!(stat.text, "3");
        assert_eq!(stat.icon, "dialog-error-symbolic");
        assert_eq!(stat.alert, Some("state-critical"));
        counts.error = 0;
        let stat = compact_stat(Some(counts), false);
        assert!(stat.text.is_empty());
        assert_eq!(stat.icon, "view-paged-symbolic");
        assert_eq!(stat.alert, None);
    }

    #[test]
    fn focus_fraction_survives_reload_and_stops_at_zero() {
        let start = Instant::now();
        let span = Duration::from_secs(120);
        let end = start + span;
        assert_eq!(fraction_left(end, span, start), 1.);
        assert_eq!(fraction_left(end, span, start + span / 2), 0.5);
        assert_eq!(fraction_left(end, span, end + span), 0.);
    }

    #[test]
    fn focus_retains_the_alert_color_but_keeps_the_count_slot_clear() {
        let counts = Some(AgentCounts {
            blocked: 100,
            ..AgentCounts::default()
        });
        let stat = compact_stat(counts, true);
        assert_eq!(stat.alert, Some("state-warning"));
        assert!(stat.text.is_empty());
        assert_eq!(compact_stat(counts, false).text, "99+");
        assert!(compact_stat(None, true).text.is_empty());
        assert_eq!(compact_stat(None, true).icon, "alarm-symbolic");
        assert!(compact_stat(None, false).text.is_empty());
    }
}
