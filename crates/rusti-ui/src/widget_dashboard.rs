//! Headless projection and lazy layer-shell popup for expandable widget dashboards
//! (such as the optional AI usage meter).

mod updates;

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Label, Orientation, PolicyType,
    ProgressBar, ScrolledWindow, gdk, pango,
};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use rusti_core::widget::{WidgetData, WidgetPanelState};

use crate::popup::{PopupBackdrop, attach_escape_and_close_handlers};

const POPUP_GAP_PX: i32 = 8;
const DASHBOARD_WIDTH_PX: i32 = 320;
const DASHBOARD_MAX_HEIGHT_PX: i32 = 560;

/// Click routing decision for a custom bar widget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WidgetClickOutcome {
    /// Run the configured `[widgets.<id>].on_click` command.
    RunCommand,
    /// Toggle the expandable detail dashboard popup for this widget.
    ToggleDashboard,
    /// Ignore the click (widget is hidden or has neither `on_click` nor a `panel`).
    Noop,
}

/// Resolves what clicking a bar widget should do.
#[must_use]
pub fn resolve_widget_click(has_on_click: bool, data: Option<&WidgetData>) -> WidgetClickOutcome {
    let Some(data) = data.filter(|d| d.visible) else {
        return WidgetClickOutcome::Noop;
    };
    if has_on_click {
        WidgetClickOutcome::RunCommand
    } else if data.panel.is_some() {
        WidgetClickOutcome::ToggleDashboard
    } else {
        WidgetClickOutcome::Noop
    }
}

/// Single rendered usage meter row inside a [`DashboardSectionView`].
#[derive(Debug, Clone, PartialEq)]
pub struct DashboardMeterView {
    pub label: String,
    pub value_text: String,
    /// Present (`0.0..=1.0`) for known numeric readings (including `0%`); `None` for missing readings.
    pub fraction: Option<f64>,
    pub detail: Option<String>,
    pub state: WidgetPanelState,
}

/// Single rendered provider or category section inside a [`WidgetDashboardView`].
#[derive(Debug, Clone, PartialEq)]
pub struct DashboardSectionView {
    pub title: String,
    pub state: WidgetPanelState,
    pub badge: Option<&'static str>,
    pub summary: Option<String>,
    pub empty_message: Option<String>,
    pub meters: Vec<DashboardMeterView>,
}

/// Pure headless view-model for a widget detail dashboard popup.
#[derive(Debug, Clone, PartialEq)]
pub struct WidgetDashboardView {
    pub title: String,
    pub subtitle: Option<String>,
    pub state: WidgetPanelState,
    pub state_badge: Option<&'static str>,
    pub warning: Option<String>,
    pub sections: Vec<DashboardSectionView>,
    pub empty_notice: Option<String>,
}

fn state_badge_label(state: WidgetPanelState) -> Option<&'static str> {
    match state {
        WidgetPanelState::Ready => None,
        WidgetPanelState::Warning => Some("Warning"),
        WidgetPanelState::Critical => Some("Critical"),
        WidgetPanelState::Stale => Some("Stale"),
        WidgetPanelState::Unavailable => Some("Unavailable"),
    }
}

fn state_css_class(state: WidgetPanelState) -> &'static str {
    match state {
        WidgetPanelState::Ready => "state-ready",
        WidgetPanelState::Warning => "state-warning",
        WidgetPanelState::Critical => "state-critical",
        WidgetPanelState::Stale => "state-stale",
        WidgetPanelState::Unavailable => "state-unavailable",
    }
}

/// Projects validated [`WidgetData`] into a [`WidgetDashboardView`], cleanly distinguishing
/// zero usage (`Some(0)` -> `"0% used"` with `fraction: Some(0.0)`), stale readings
/// (`WidgetPanelState::Stale`), and missing/unavailable readings (`None` -> `"Unavailable"`
/// with no progress bar).
#[must_use]
pub fn project_widget_dashboard(data: &WidgetData) -> Option<WidgetDashboardView> {
    if !data.visible {
        return None;
    }
    let panel = data.panel.as_ref()?;
    let title = panel.title.trim();
    if title.is_empty() {
        return None;
    }

    let subtitle = {
        let trimmed = panel.subtitle.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };
    let warning = {
        let trimmed = panel.warning.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };

    let sections: Vec<DashboardSectionView> = panel
        .sections
        .iter()
        .map(|sec| {
            let meters: Vec<DashboardMeterView> = sec
                .meters
                .iter()
                .map(|meter| {
                    let (value_text, fraction) = match meter.percent {
                        Some(pct) => {
                            let clamped = pct.min(100);
                            (format!("{clamped}% used"), Some(f64::from(clamped) / 100.0))
                        }
                        None => ("Unavailable".to_owned(), None),
                    };
                    let detail = {
                        let trimmed = meter.detail.trim();
                        (!trimmed.is_empty()).then(|| trimmed.to_owned())
                    };
                    DashboardMeterView {
                        label: meter.label.trim().to_owned(),
                        value_text,
                        fraction,
                        detail,
                        state: meter.state,
                    }
                })
                .collect();

            let summary = {
                let trimmed = sec.summary.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            };
            let summary_only = sec.state == WidgetPanelState::Ready && summary.is_some();
            let empty_message = if meters.is_empty() && !summary_only {
                Some(match sec.state {
                    WidgetPanelState::Unavailable => "No usage data reported".to_owned(),
                    WidgetPanelState::Stale => "Cached reading has no windows".to_owned(),
                    WidgetPanelState::Ready
                    | WidgetPanelState::Warning
                    | WidgetPanelState::Critical => "No usage windows reported".to_owned(),
                })
            } else {
                None
            };

            DashboardSectionView {
                title: sec.title.trim().to_owned(),
                state: sec.state,
                badge: state_badge_label(sec.state),
                summary,
                empty_message,
                meters,
            }
        })
        .collect();

    let empty_notice = if sections.is_empty() {
        Some(match panel.state {
            WidgetPanelState::Unavailable => "No usable provider readings available".to_owned(),
            WidgetPanelState::Stale => "Cached provider details unavailable".to_owned(),
            WidgetPanelState::Ready | WidgetPanelState::Warning | WidgetPanelState::Critical => {
                "No provider details reported".to_owned()
            }
        })
    } else {
        None
    };

    Some(WidgetDashboardView {
        title: title.to_owned(),
        subtitle,
        state: panel.state,
        state_badge: state_badge_label(panel.state),
        warning,
        sections,
        empty_notice,
    })
}

#[derive(Clone)]
struct DashboardWidgets {
    header: GtkBox,
    window: ApplicationWindow,
    scroll: ScrolledWindow,
    root: GtkBox,
}

struct DashboardInner {
    updater: updates::Updater,
    app: Application,
    backdrop: PopupBackdrop,
    bar_width: u32,
    open_widget_id: Option<String>,
    last_view: Option<WidgetDashboardView>,
    widgets: Option<DashboardWidgets>,
}

struct DashboardHidePlan {
    window: Option<ApplicationWindow>,
    backdrop: Option<PopupBackdrop>,
}

impl DashboardHidePlan {
    fn execute(self) {
        match (self.backdrop, self.window) {
            (Some(backdrop), Some(win)) => backdrop.dismiss(win),
            (Some(backdrop), None) => backdrop.hide(),
            (None, Some(win)) => win.destroy(),
            (None, None) => {}
        }
    }
}

impl DashboardInner {
    fn prepare_hide(&mut self) -> DashboardHidePlan {
        let was_open = self.open_widget_id.take().is_some();
        self.last_view = None;
        let window = self.widgets.take().map(|w| w.window);
        let backdrop = was_open.then(|| self.backdrop.clone());
        DashboardHidePlan { window, backdrop }
    }
}

fn hide_dashboard_inner(inner: &Rc<RefCell<DashboardInner>>) {
    let plan = inner.borrow_mut().prepare_hide();
    plan.execute();
}

/// Anchored, lazy-created layer-shell detail dashboard popup for custom bar widgets
/// (`Left | Top`, `Layer::Overlay`, `namespace = "rusti-popup"`).
#[derive(Clone)]
pub struct WidgetDashboardPopup {
    inner: Rc<RefCell<DashboardInner>>,
}

impl WidgetDashboardPopup {
    /// Creates a lazy [`WidgetDashboardPopup`] without allocating any GTK window until opened.
    #[must_use]
    pub fn new(app: &Application, backdrop: PopupBackdrop, bar_width: u32) -> Self {
        let popup = Self {
            inner: Rc::new(RefCell::new(DashboardInner {
                updater: updates::Updater::default(),
                app: app.clone(),
                backdrop: backdrop.clone(),
                bar_width,
                open_widget_id: None,
                last_view: None,
                widgets: None,
            })),
        };

        let weak_inner = Rc::downgrade(&popup.inner);
        backdrop.register_dismiss(Rc::new(move || {
            if let Some(inner) = weak_inner.upgrade() {
                hide_dashboard_inner(&inner);
            }
        }));

        popup
    }

    pub(crate) fn set_update_command(&self, config: &rusti_core::Config) {
        let mut inner = self.inner.borrow_mut();
        let stream = config
            .widgets
            .get("updates")
            .filter(|w| w.stream && w.on_click.is_empty());
        inner.updater.can_refresh = stream.is_some();
        inner.updater.argv = stream.map(|w| w.on_update.clone()).unwrap_or_default();
    }

    pub(crate) fn on_recheck(&self, callback: Rc<dyn Fn()>) {
        self.inner.borrow_mut().updater.recheck = Some(callback);
    }

    /// Returns `true` when any widget dashboard popup is currently open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.inner.borrow().open_widget_id.is_some()
    }

    pub(crate) fn follow_dock(&self, bar: &crate::bar::BarWindow) {
        let inner = self.inner.borrow();
        if inner.bar_width == 0
            && let Some(w) = &inner.widgets
        {
            bar.follow_dock(&w.window, crate::bar::ember::Kind::Apps, &inner.backdrop);
        }
    }

    /// Updates the left anchor margin (`bar_width + 8`) after a bar configuration reload.
    pub fn set_bar_width(&self, bar_width: u32) {
        let window = {
            let mut inner = self.inner.borrow_mut();
            inner.bar_width = bar_width;
            inner.widgets.as_ref().map(|w| w.window.clone())
        };
        if let Some(win) = window
            && win.is_layer_window()
        {
            win.set_anchor(Edge::Right, false);
            win.set_anchor(Edge::Bottom, false);
            win.set_margin(Edge::Right, 0);
            win.set_margin(Edge::Bottom, 0);
            win.set_anchor(Edge::Left, true);
            win.set_anchor(Edge::Top, true);
            win.set_margin(Edge::Top, POPUP_GAP_PX);
            win.set_margin(Edge::Left, bar_width as i32 + POPUP_GAP_PX);
        }
    }

    /// Toggles the dashboard for `widget_id`, rendering `data`'s structured panel.
    ///
    /// Clicking the already-open widget closes the dashboard; clicking another widget with
    /// a valid panel switches the dashboard cleanly in place.
    pub fn toggle(&self, widget_id: &str, monitor: Option<&gdk::Monitor>, data: &WidgetData) {
        if self.inner.borrow().open_widget_id.as_deref() == Some(widget_id) {
            self.hide();
            return;
        }
        let Some(view) = project_widget_dashboard(data) else {
            self.hide();
            return;
        };

        let stale_on_other_monitor = {
            let mut inner = self.inner.borrow_mut();
            let was_open = inner.open_widget_id.is_some();
            let switching_monitor = was_open
                && monitor.is_some()
                && inner.widgets.as_ref().is_some_and(|w| {
                    w.window.is_layer_window()
                        && w.window.is_visible()
                        && w.window.monitor().as_ref() != monitor
                });
            if switching_monitor {
                inner.open_widget_id = None;
                inner.last_view = None;
                Some((
                    inner.backdrop.clone(),
                    inner.widgets.take().map(|w| w.window),
                ))
            } else {
                None
            }
        };
        if let Some((backdrop, old_window)) = stale_on_other_monitor {
            backdrop.hide();
            if let Some(win) = old_window {
                win.destroy();
            }
        }

        let (was_open, backdrop, widgets, bar_width) = {
            let mut inner = self.inner.borrow_mut();
            let was_open = inner.open_widget_id.is_some()
                && inner
                    .widgets
                    .as_ref()
                    .is_some_and(|w| w.window.is_visible());
            if inner.widgets.is_none() {
                let widgets =
                    build_dashboard_widgets(&inner.app, inner.bar_width, Rc::clone(&self.inner));
                inner.widgets = Some(widgets);
            }
            inner.open_widget_id = Some(widget_id.to_owned());
            inner.last_view = Some(view.clone());
            (
                was_open,
                inner.backdrop.clone(),
                inner.widgets.clone(),
                inner.bar_width,
            )
        };

        let Some(widgets) = widgets else { return };
        self.render(&widgets, widget_id, data, &view, monitor);
        widgets.scroll.vadjustment().set_value(0.0);
        let win = &widgets.window;
        if win.is_layer_window() {
            win.set_margin(Edge::Left, bar_width as i32 + POPUP_GAP_PX);
            if let Some(mon) = monitor
                && !win.is_visible()
            {
                win.set_monitor(Some(mon));
            }
        }

        if !was_open {
            // Present transparent backdrop BEFORE the popup so the popup always maps on top.
            backdrop.show(monitor);
            if bar_width == 0 {
                crate::bar::ember::reveal::prepare_panel(win);
            }
            win.present();
        }
    }

    fn render(
        &self,
        widgets: &DashboardWidgets,
        id: &str,
        data: &WidgetData,
        view: &WidgetDashboardView,
        monitor: Option<&gdk::Monitor>,
    ) {
        let DashboardWidgets {
            root,
            header,
            scroll,
            ..
        } = widgets;
        for container in [root, header] {
            while let Some(child) = container.first_child() {
                container.remove(&child);
            }
        }
        let packages = updates::packages(id, data);
        let has_header = packages.is_some();
        header.set_visible(has_header);
        let width = if packages.is_some() {
            510
        } else {
            DASHBOARD_WIDTH_PX
        };
        let width = monitor.map_or(width, |m| {
            width.min((m.geometry().width() - self.inner.borrow().bar_width as i32 - 24).max(160))
        });
        root.set_size_request(width, -1);
        root.set_spacing(if packages.is_some() { 0 } else { 8 });
        let max_h = monitor.map_or(DASHBOARD_MAX_HEIGHT_PX, |m| {
            (m.geometry().height() - 32).clamp(160, DASHBOARD_MAX_HEIGHT_PX)
        });
        if let Some(rows) = packages {
            updates::render(
                &self.inner,
                header,
                root,
                view,
                rows,
                data.class == "checking",
            );
        } else {
            render_dashboard_contents(root, id, view);
        }
        let reserved = if has_header {
            header.measure(Orientation::Vertical, width).1
        } else {
            0
        };
        scroll.set_max_content_height((max_h - reserved).max(48));
    }

    /// Synchronizes an open dashboard when live data arrives for `widget_id` (or hides it
    /// if the widget was hidden, removed, or cleared its panel).
    pub fn sync_widget(&self, widget_id: &str, data: Option<&WidgetData>) {
        let action = {
            let mut inner = self.inner.borrow_mut();
            if inner.open_widget_id.as_deref() != Some(widget_id) {
                return;
            }
            match data.and_then(project_widget_dashboard) {
                Some(view) => {
                    if widget_id != "updates" && inner.last_view.as_ref() == Some(&view) {
                        return;
                    }
                    inner.last_view = Some(view.clone());
                    inner.widgets.clone().map(|w| (w, view))
                }
                None => None,
            }
        };

        if let (Some((widgets, view)), Some(data)) = (action, data) {
            let monitor = widgets
                .window
                .is_layer_window()
                .then(|| widgets.window.monitor())
                .flatten();
            self.render(&widgets, widget_id, data, &view, monitor.as_ref());
        } else {
            self.hide();
        }
    }

    /// Returns the ID of the widget whose dashboard is currently open, if any.
    #[must_use]
    pub fn open_widget_id(&self) -> Option<String> {
        self.inner.borrow().open_widget_id.clone()
    }

    /// Hides the dashboard popup and its shared backdrop.
    pub fn hide(&self) {
        hide_dashboard_inner(&self.inner);
    }

    /// Destroys any lazily created GTK window on daemon shutdown.
    pub fn shutdown(&self) {
        let window = {
            let mut inner = self.inner.borrow_mut();
            inner.open_widget_id = None;
            inner.last_view = None;
            inner.widgets.take().map(|w| w.window)
        };
        if let Some(win) = window {
            win.destroy();
        }
    }
}

fn build_dashboard_widgets(
    app: &Application,
    bar_width: u32,
    inner: Rc<RefCell<DashboardInner>>,
) -> DashboardWidgets {
    let window = ApplicationWindow::builder()
        .application(app)
        .decorated(false)
        .resizable(false)
        .build();
    window.add_css_class("rusti-widget-dashboard");
    window.set_default_size(DASHBOARD_WIDTH_PX, -1);

    if gtk4_layer_shell::is_supported() {
        window.init_layer_shell();
        window.set_namespace(Some("rusti-popup"));
        window.set_layer(Layer::Overlay);
        window.set_keyboard_mode(KeyboardMode::OnDemand);
        window.set_exclusive_zone(-1);
        window.set_anchor(Edge::Left, true);
        window.set_anchor(Edge::Top, true);
        window.set_margin(Edge::Left, bar_width as i32 + POPUP_GAP_PX);
        window.set_margin(Edge::Top, POPUP_GAP_PX);
    }

    let weak_close = Rc::downgrade(&inner);
    attach_escape_and_close_handlers(&window, move || {
        if let Some(rc) = weak_close.upgrade() {
            hide_dashboard_inner(&rc);
        }
    });

    let root = GtkBox::new(Orientation::Vertical, 8);
    root.add_css_class("wd-root");
    root.set_size_request(DASHBOARD_WIDTH_PX, -1);

    let scroll = ScrolledWindow::new();
    let surface = GtkBox::new(Orientation::Vertical, 0);
    surface.add_css_class("rusti-popup");
    let header = GtkBox::new(Orientation::Vertical, 8);
    header.add_css_class("wd-update-header");
    surface.append(&header);
    surface.append(&scroll);
    crate::access::label(&scroll, "Widget details");
    scroll.set_policy(PolicyType::Never, PolicyType::Automatic);
    scroll.set_propagate_natural_height(true);
    scroll.set_max_content_height(DASHBOARD_MAX_HEIGHT_PX);
    scroll.set_child(Some(&root));

    window.set_child(Some(&surface));

    DashboardWidgets {
        header,
        window,
        scroll,
        root,
    }
}

fn render_dashboard_contents(root: &GtkBox, id: &str, view: &WidgetDashboardView) {
    let header = GtkBox::new(Orientation::Horizontal, 6);
    header.add_css_class("wd-header");

    let title = Label::new(Some(&view.title));
    title.add_css_class("wd-title");
    title.set_halign(Align::Start);
    title.set_hexpand(true);
    title.set_single_line_mode(true);
    title.set_ellipsize(pango::EllipsizeMode::End);
    header.append(&title);

    if let Some(badge_text) = view.state_badge {
        header.append(&build_state_badge(badge_text, view.state));
    }
    root.append(&header);

    if let Some(sub) = &view.subtitle {
        let subtitle = Label::new(Some(sub));
        subtitle.add_css_class("wd-subtitle");
        subtitle.set_halign(Align::Start);
        subtitle.set_wrap(true);
        subtitle.set_wrap_mode(pango::WrapMode::WordChar);
        subtitle.set_xalign(0.0);
        subtitle.set_max_width_chars(38);
        root.append(&subtitle);
    }

    if let Some(warning) = &view.warning {
        let banner = Label::new(Some(warning));
        banner.add_css_class("wd-warning-banner");
        banner.add_css_class(state_css_class(view.state));
        banner.set_halign(Align::Fill);
        banner.set_xalign(0.0);
        banner.set_wrap(true);
        banner.set_wrap_mode(pango::WrapMode::WordChar);
        banner.set_max_width_chars(36);
        root.append(&banner);
    }

    if let Some(empty) = &view.empty_notice {
        let notice = Label::new(Some(empty));
        notice.add_css_class("wd-empty");
        notice.set_halign(Align::Start);
        notice.set_xalign(0.0);
        notice.set_wrap(true);
        notice.set_wrap_mode(pango::WrapMode::WordChar);
        notice.set_max_width_chars(36);
        root.append(&notice);
        return;
    }

    for section in &view.sections {
        root.append(&build_section_card(section, id));
    }
}

fn build_state_badge(text: &str, state: WidgetPanelState) -> Label {
    let badge = Label::new(Some(text));
    badge.add_css_class("wd-badge");
    badge.add_css_class(state_css_class(state));
    badge.set_halign(Align::End);
    badge.set_valign(Align::Center);
    badge.set_single_line_mode(true);
    badge
}

pub(crate) fn provider_logo(id: &str, title: &str) -> Option<&'static [u8]> {
    match (id, title) {
        ("ai-usage", "Claude (Anthropic)") => {
            Some(include_bytes!("widget_dashboard/logos/claude.png"))
        }
        ("ai-usage", "OpenAI") => Some(include_bytes!("widget_dashboard/logos/openai.png")),
        ("ai-usage", "Antigravity") => {
            Some(include_bytes!("widget_dashboard/logos/antigravity.png"))
        }
        _ => None,
    }
}

fn build_section_card(section: &DashboardSectionView, id: &str) -> GtkBox {
    let card = GtkBox::new(Orientation::Vertical, 6);
    card.add_css_class("wd-section");
    card.add_css_class(state_css_class(section.state));

    let head = GtkBox::new(Orientation::Horizontal, 6);
    if let Some(bytes) = provider_logo(id, &section.title)
        && let Ok(texture) = gdk::Texture::from_bytes(&gtk4::glib::Bytes::from_static(bytes))
    {
        let logo = gtk4::Image::from_paintable(Some(&texture));
        logo.set_pixel_size(18);
        logo.set_valign(Align::Center);
        if section.title == "OpenAI" {
            logo.add_css_class("wd-openai");
        }
        head.append(&logo);
    }
    let title = Label::new(Some(&section.title));
    title.add_css_class("wd-section-title");
    title.set_halign(Align::Start);
    title.set_hexpand(true);
    title.set_single_line_mode(true);
    title.set_ellipsize(pango::EllipsizeMode::End);
    head.append(&title);

    if let Some(badge_text) = section.badge {
        head.append(&build_state_badge(badge_text, section.state));
    }
    card.append(&head);

    if let Some(summary) = &section.summary {
        let sub = Label::new(Some(summary));
        sub.add_css_class("wd-section-summary");
        sub.set_halign(Align::Start);
        sub.set_xalign(0.0);
        sub.set_single_line_mode(true);
        sub.set_ellipsize(pango::EllipsizeMode::End);
        card.append(&sub);
    }

    if let Some(empty) = &section.empty_message {
        let msg = Label::new(Some(empty));
        msg.add_css_class("wd-empty");
        msg.set_halign(Align::Start);
        msg.set_xalign(0.0);
        msg.set_wrap(true);
        msg.set_wrap_mode(pango::WrapMode::WordChar);
        msg.set_max_width_chars(34);
        card.append(&msg);
        return card;
    }

    for meter in &section.meters {
        card.append(&build_meter_row(meter));
    }

    card
}

fn build_meter_row(meter: &DashboardMeterView) -> GtkBox {
    let row = GtkBox::new(Orientation::Vertical, 3);
    row.add_css_class("wd-meter");
    row.add_css_class(state_css_class(meter.state));

    let top = GtkBox::new(Orientation::Horizontal, 6);
    let label = Label::new(Some(&meter.label));
    label.add_css_class("wd-meter-label");
    label.set_halign(Align::Start);
    label.set_hexpand(true);
    label.set_single_line_mode(true);
    label.set_ellipsize(pango::EllipsizeMode::End);

    let value = Label::new(Some(&meter.value_text));
    value.add_css_class("wd-meter-value");
    value.add_css_class(state_css_class(meter.state));
    value.set_halign(Align::End);
    value.set_single_line_mode(true);

    top.append(&label);
    top.append(&value);
    row.append(&top);

    if let Some(fraction) = meter.fraction {
        let bar = ProgressBar::new();
        crate::access::label(&bar, &meter.label);
        bar.update_property(&[gtk4::accessible::Property::ValueText(&meter.value_text)]);
        bar.add_css_class("wd-meter-bar");
        bar.add_css_class(state_css_class(meter.state));
        bar.set_fraction(fraction.clamp(0.0, 1.0));
        row.append(&bar);
    }

    if let Some(detail_text) = &meter.detail {
        let detail = Label::new(Some(detail_text));
        detail.add_css_class("wd-meter-detail");
        detail.set_halign(Align::Start);
        detail.set_xalign(0.0);
        detail.set_single_line_mode(true);
        detail.set_ellipsize(pango::EllipsizeMode::End);
        row.append(&detail);
    }

    row
}

#[cfg(test)]
mod tests {
    use super::provider_logo;

    #[test]
    fn logos_are_local_and_scoped_to_known_ai_sections() {
        for title in ["Claude (Anthropic)", "OpenAI", "Antigravity"] {
            let png = provider_logo("ai-usage", title).expect("bundled provider logo");
            assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
            assert!(provider_logo("updates", title).is_none());
        }
        assert!(provider_logo("ai-usage", "openai.png").is_none());
    }
}
