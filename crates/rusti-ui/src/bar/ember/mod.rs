//! Ember Slim, an optional bottom layout sharing the same models as the sidebar.
use super::*;
use gtk4::{
    Orientation::{Horizontal, Vertical},
    PolicyType, ScrolledWindow,
};
pub(crate) use stage::Kind;
use stage::Stage;
pub(crate) mod reveal;
use std::cell::Cell;

mod media;
mod quota;
mod resources;
mod spaces;
mod stage;
mod system;
mod weather;

const GAP: i32 = 10;
const HEIGHT: i32 = 44;
pub(crate) const ZONE: i32 = HEIGHT + GAP;

pub(super) fn zone(config: &BarConfig) -> i32 {
    if config.auto_hide { 0 } else { ZONE }
}

pub(crate) fn append_css(out: &mut String, opacity: f64) {
    for s in [
        include_str!("ember.css"),
        media::CSS,
        system::CSS,
        spaces::CSS,
    ] {
        out.push_str(s);
    }
    // Neutral glass tint and a narrow top reflection. Keep the middle of
    // the card darker so the smaller labels survive light wallpapers.
    let top = 0.36 + opacity * 0.64;
    let mid = 0.21 + opacity * 0.79;
    let base = 0.44 + opacity * 0.56;
    out.push_str(&format!(
        r#"
.ember-card, .ember-menu-body {{
    background:
       linear-gradient(162deg, alpha(@rusti_fg,0.11),transparent 46%,alpha(@rusti_accent,0.075)),
       linear-gradient(180deg,
           alpha(mix(@rusti_surface,@rusti_fg,0.14),{top:.3}),
           alpha(mix(@rusti_surface,@rusti_accent,0.075),{mid:.3}) 41%,
           alpha(mix(@rusti_surface,@rusti_accent,0.028),{base:.3}));
}}
"#
    ));
}

pub(super) struct Ember {
    stage: Rc<Stage>,
    spaces: spaces::Spaces,
    media: media::Media,
    system: system::System,
    quota: Option<quota::Quota>,
    monitor: Option<resources::Monitor>,
    windows: GtkBox,
    footer: AppsFooter,
    tx: async_channel::Sender<UiAction>,
    mic: Button,
    mic_icon: Image,
    camera: Image,
    screen: Image,
    capturing: Cell<i32>,
    recording: Cell<bool>,
    fullscreen: Cell<bool>,
    apps: Cell<usize>,
    updates: Option<UpdateShortcut>,
    badge: Cell<bool>,
    forecast: Option<weather::Forecast>,
}

// Do not replay a label on every service poll, clock tick or artwork update.
fn change_label(label: &Label, text: &str) {
    if label.text() == text {
        return;
    }
    let animate = label.is_mapped() && !text.is_empty() && crate::motion::duration() > 0;
    let second = label.has_css_class("ink-change-a");
    label.set_text(text);
    set_css_class_active(label, "ink-change-a", animate && !second);
    set_css_class_active(label, "ink-change-b", animate && second);
}

fn simple_button(name: &str, title: &str, click: impl Fn() + 'static) -> Button {
    let b = Button::builder()
        .has_frame(false)
        .tooltip_text(title)
        .build();
    if !name.is_empty() {
        b.set_icon_name(name);
    }
    b.add_css_class("ember-button");
    access::label(&b, title);
    b.connect_clicked(move |_| click());
    b
}

fn horizontal_scroll(content: &GtkBox) -> ScrolledWindow {
    let clip = ScrolledWindow::builder()
        .child(content)
        .hexpand(true)
        .hscrollbar_policy(PolicyType::External)
        .vscrollbar_policy(PolicyType::Never)
        .build();
    let adjustment = clip.hadjustment();
    let controller = EventControllerScroll::new(EventControllerScrollFlags::VERTICAL);
    controller.connect_scroll(move |_, _, dy| {
        if adjustment.upper() <= adjustment.page_size() {
            return glib::Propagation::Proceed;
        }
        adjustment.set_value(adjustment.value() + dy * 36.);
        glib::Propagation::Stop
    });
    clip.add_controller(controller);
    clip
}

fn row_action(
    stage: &Rc<Stage>,
    tx: &async_channel::Sender<UiAction>,
    title: &str,
    icon: &str,
    action: UiAction,
) -> Button {
    let tx = tx.clone();
    let weak = Rc::downgrade(stage);
    let nested = matches!(action, UiAction::DockPage(..));
    let b = simple_button("", title, move || {
        if !nested && let Some(stage) = weak.upgrade() {
            stage.close();
        }
        send_ui_action(&tx, action.clone());
    });
    let row = GtkBox::new(Horizontal, 10);
    row.append(&Image::from_icon_name(icon));
    row.append(
        &Label::builder()
            .label(title)
            .single_line_mode(true)
            .ellipsize(pango::EllipsizeMode::End)
            .xalign(0.)
            .hexpand(true)
            .build(),
    );
    b.set_child(Some(&row));
    if nested {
        b.add_css_class("ember-next-page");
    }
    b.add_css_class("ember-command");
    b
}

// Keep the helper and dashboard shared with the drawer. Only pin the
// standard dashboard action, never a custom widget's command.
pub(super) const UPDATES_ICON: &str = "folder-download-symbolic";

struct UpdateShortcut {
    button: Button,
    badge: Label,
}

impl UpdateShortcut {
    fn new(instance: u64, tx: &async_channel::Sender<UiAction>) -> Self {
        let tx = tx.clone();
        let button = simple_button("", "System updates", move || {
            send_ui_action(
                &tx,
                UiAction::Widget(instance, "updates".into(), crate::widget::Action::Click),
            )
        });
        button.add_css_class("ember-next-page");
        button.add_css_class("ember-updates");
        button.set_valign(Align::Center);
        let icon = Image::from_icon_name(UPDATES_ICON);
        icon.set_pixel_size(18);
        let content = Overlay::new();
        content.set_child(Some(&icon));
        let badge = Label::builder()
            .halign(Align::End)
            .valign(Align::Start)
            .css_classes(["update-count"])
            .can_target(false)
            .build();
        content.add_overlay(&badge);
        button.set_child(Some(&content));
        Self { button, badge }
    }

    fn sync(&self, report: Option<&rusti_core::widget::WidgetData>) {
        self.button.set_visible(report.is_none_or(|d| d.visible));
        self.button
            .set_sensitive(report.is_some_and(|d| d.panel.is_some()));
        let (mark, hint) = match report {
            None => ("…", "Checking for updates…".to_owned()),
            Some(d) => {
                let badge = match d.class.as_str() {
                    "checking" => "…",
                    "unavailable" => "?",
                    "new"
                        if d.text == "99+"
                            || (!d.text.is_empty()
                                && d.text.len() <= 2
                                && d.text.bytes().all(|c| c.is_ascii_digit())) =>
                    {
                        &d.text
                    }
                    "new" => "•",
                    _ => "",
                };
                let detail = if d.tooltip.is_empty() {
                    &d.text
                } else {
                    &d.tooltip
                };
                (badge, format!("System updates · {detail}"))
            }
        };
        set_css_class_active(&self.button, "has-count", !mark.is_empty());
        self.badge.set_label(mark);
        self.badge.set_visible(!mark.is_empty());
        set_css_class_active(&self.button, "unavailable", mark == "?");
        self.button.set_tooltip_text(Some(&hint));
        access::label(&self.button, &hint);
    }
}

const APPS_INNER_WIDTH: i32 = 320;
const WINDOW_ROWS: usize = 5;

fn apps_panel_size(windows: usize, tool_width: i32, footer_height: i32) -> (i32, i32) {
    // Keep at least one window row and leave the footer outside the list.
    let width = APPS_INNER_WIDTH.max(tool_width) + 2 * 16;
    let height = 150 + 39 * windows.clamp(1, WINDOW_ROWS) as i32 + footer_height;
    (width, height)
}

struct AppsFooter {
    root: GtkBox,
    tools: GtkBox,
    icons: GtkBox,
    strip: ScrolledWindow,
    scrollbar: gtk4::Scrollbar,
}

impl AppsFooter {
    fn new(tools: GtkBox, icons: GtkBox) -> Self {
        let root = GtkBox::new(Vertical, 6);
        root.add_css_class("ember-extras");
        root.append(&tools);
        icons.set_halign(Align::Center);
        let strip = horizontal_scroll(&icons);
        root.append(&strip);
        // A theme can reserve more than 20 px for an automatic scrollbar.
        // Make it a sibling so it can never take height from the buttons.
        let scrollbar = gtk4::Scrollbar::new(Horizontal, Some(&strip.hadjustment()));
        root.append(&scrollbar);
        Self {
            root,
            tools,
            icons,
            strip,
            scrollbar,
        }
    }

    fn size(&self, windows: usize) -> (i32, i32) {
        self.tools
            .set_visible(access::children(self.tools.upcast_ref()).any(|w| w.get_visible()));
        let tool_width = self.tools.measure(Horizontal, -1).1;
        let icons_width = self.icons.measure(Horizontal, -1).1;
        self.strip.set_visible(icons_width > 0);
        self.scrollbar
            .set_visible(icons_width > tool_width.max(APPS_INNER_WIDTH));
        apps_panel_size(windows, tool_width, self.root.measure(Vertical, -1).1)
    }
}

fn header_link(
    header: &GtkBox,
    caption: &str,
    glyph: &str,
    hint: &str,
    tx: &async_channel::Sender<UiAction>,
    action: UiAction,
) {
    let tx = tx.clone();
    let link = simple_button("", hint, move || send_ui_action(&tx, action.clone()));
    let row = GtkBox::new(Horizontal, 6);
    row.append(&Image::from_icon_name(glyph));
    row.append(&Label::new(Some(caption)));
    link.set_child(Some(&row));
    link.add_css_class("ember-page-link");
    link.add_css_class("ember-next-page");
    header.insert_child_after(&link, header.first_child().as_ref());
}

fn header(title: &str, close: impl Fn() + 'static) -> GtkBox {
    let row = GtkBox::new(Horizontal, 4);
    row.append(
        &Label::builder()
            .label(title)
            .ellipsize(pango::EllipsizeMode::End)
            .hexpand(true)
            .xalign(0.)
            .css_classes(["ember-title"])
            .build(),
    );
    let collapse = simple_button("pan-down-symbolic", "Collapse", close);
    collapse.add_css_class("opens-menu");
    row.append(&collapse);
    row
}

// Both surfaces are full-output during a panel visit. GTK resolves
// transforms, clipping and compact layouts using the current frame.
pub(crate) fn neighbor_at(bar: &ApplicationWindow, x: f64, y: f64) -> Option<Button> {
    let mut node = bar.pick(x, y, gtk4::PickFlags::DEFAULT)?;
    loop {
        if let Some(button) = node.downcast_ref::<Button>() {
            let face = button.parent()?;
            return (face.has_css_class("ember-face")
                && face.can_target()
                && (button.has_css_class("opens-menu")
                    || button.has_css_class("ember-clock-button")
                    || button.has_css_class("ember-search")
                    || button.has_css_class("ember-updates")
                    || button.has_css_class("notification-badge")))
            .then(|| button.clone());
        }
        node = node.parent()?;
    }
}

fn covers_output(window: &rusti_umbriel::Window, output: &str) -> bool {
    window.fullscreen
        && !window.windowed_fullscreen
        && window.visible
        && !window.minimized
        && window.output == output
}

impl BarWindow {
    pub(crate) fn ember_sample(&self, sample: rusti_services::SystemMetrics) {
        if let Some(view) = self.ember.as_ref().and_then(|e| e.monitor.as_ref()) {
            view.sample(sample);
        }
    }

    pub(super) fn sync_ember_state(&self, state: &CompositorState) {
        let Some(ember) = &self.ember else { return };
        // A layout or floating change need not change the workspace buttons.
        ember.spaces.sync_layout(state, self.output_name());
        let covered = state
            .windows()
            .iter()
            .any(|w| covers_output(w, self.output_name()));
        // Release only this output on entry. A covered layer may receive no
        // frame callbacks until fullscreen exits, so finish the collapse now.
        if !ember.fullscreen.replace(covered) && covered {
            ember.stage.close_panel();
            self.release_bar();
            self.settle_ember();
        }
    }

    pub(crate) fn sync_ember_focus(&self, profile: &crate::profiles::Profiles) {
        if let Some(ember) = &self.ember {
            ember
                .spaces
                .sync_focus(profile.focus, profile.deadline, profile.focus_duration);
        }
    }
    pub(super) fn set_ember_presenting(&self, active: bool) {
        if let Some(ember) = &self.ember {
            ember.system.set_presenting(active);
        }
    }

    pub(crate) fn bind_countdown(&self, controller: &crate::reminders::Controller) {
        if let Some(ember) = &self.ember {
            controller.bind_countdown(&ember.system.upcoming);
        }
    }

    pub(super) fn remember_keyboard_origin(&self) {
        if let Some(ember) = &self.ember {
            ember.stage.remember_keyboard_origin(&self.window);
        }
    }

    pub(crate) fn settle_ember(&self) {
        if let Some(ember) = &self.ember {
            ember.stage.finish_motion();
            if let Some(surface) = self.window.surface() {
                surface.queue_render();
            }
        }
    }

    pub(super) fn restore_focus_row(&self) {
        if let Some(ember) = &self.ember {
            ember.stage.restore_focus_row();
        }
    }

    pub(crate) fn can_anchor_menu(&self) -> bool {
        self.ember
            .as_ref()
            .is_some_and(|e| !e.fullscreen.get() && e.stage.root.is_mapped())
    }

    pub(crate) fn selected_card(&self) -> Option<Kind> {
        self.ember.as_ref()?.stage.selected()
    }

    pub(crate) fn follow_dock(
        &self,
        window: &ApplicationWindow,
        kind: Kind,
        backdrop: &crate::popup::PopupBackdrop,
    ) {
        if let Some(ember) = &self.ember
            && !ember.fullscreen.get()
        {
            ember.stage.follow_dock(window, kind);
            if window.has_css_class("ember-attached") {
                backdrop.link_dock(&self.window);
            }
        }
    }

    pub(crate) fn collapse_ember(&self) {
        if let Some(ember) = &self.ember {
            ember.stage.close();
        }
    }

    fn set_layout(&self, config: &Config) {
        let win = &self.window;
        let bottom = config.bar.ember();
        set_css_class_active(win, "rusti-ember", bottom);
        set_css_class_active(win, "rusti-bar", !bottom);
        if win.is_layer_window() {
            win.set_anchor(Edge::Right, bottom);
            win.set_anchor(Edge::Top, !bottom);
            win.set_margin(Edge::Left, if bottom { 0 } else { inset(config) });
            if bottom {
                win.set_exclusive_zone(zone(&config.bar));
            } else {
                win.auto_exclusive_zone_enable();
            }
        }
        let width = config.bar.clamped_width() as i32;
        win.set_default_size(
            if bottom { -1 } else { width },
            if bottom { stage::REST } else { -1 },
        );
        if !bottom {
            self.root.set_width_request(width);
            if let Some(surface) = win.surface() {
                surface.set_input_region(None);
            }
        }
        win.queue_resize();
    }

    pub(super) fn restore_left(&self, config: &Config) {
        self.set_layout(config);
        if self.root.parent().is_none() {
            self.window.set_child(Some(&self.root));
        }
        if self.recording.parent().is_none() {
            self.recording_host.prepend(&self.recording);
        }
    }

    pub(super) fn build_ember(&mut self, config: &Config, tucked: bool) {
        self.set_layout(config);
        let dock = GtkBox::new(Horizontal, 0);
        let stage = Stage::new(
            &self.window,
            &self.monitor,
            config.bar.auto_hide.then_some(&dock),
            tucked,
        );
        let tx = self.action_tx.clone();
        let apps = GtkBox::new(Horizontal, 4);
        apps.add_css_class("ember-apps");
        let instance = self.instance;
        let launch = simple_button(
            "view-grid-symbolic",
            "Apps & windows",
            stage.toggle(Kind::Apps),
        );
        launch.add_css_class("opens-menu");
        launch.add_css_class("ember-launch");
        launch.set_valign(Align::Center);
        apps.append(&launch);
        apps.append(
            &gtk4::Separator::builder()
                .orientation(Vertical)
                .height_request(22)
                .valign(Align::Center)
                .build(),
        );
        self.populate_leaf_module(&dock, &ModuleId::Dock);
        apps.append(&horizontal_scroll(&dock));
        let search = simple_button("system-search-symbolic", "Search · Super + Space", {
            let tx = tx.clone();
            move || send_ui_action(&tx, UiAction::DockPage(instance, DockPage::Search))
        });
        search.add_css_class("ember-next-page");
        search.add_css_class("ember-search");
        search.set_valign(Align::Center);
        apps.append(&search);
        self.populate_leaf_module(&apps, &ModuleId::Notifications);
        if let Some((b, _)) = self.badges.last() {
            b.set_visible(false);
            b.set_valign(Align::Center);
        }

        let panel = GtkBox::new(Vertical, 6);
        panel.add_css_class("ember-desk");
        let title = header("Apps", stage.toggle(Kind::Apps));
        header_link(
            &title,
            "Notifications",
            "preferences-system-notifications-symbolic",
            "Notification history",
            &tx,
            UiAction::DockPage(instance, DockPage::History),
        );
        panel.append(&title);
        let shortcuts = GtkBox::new(Horizontal, 6);
        shortcuts.set_homogeneous(true);
        shortcuts.append(&row_action(
            &stage,
            &tx,
            "Search",
            "system-search-symbolic",
            UiAction::DockPage(instance, DockPage::Apps),
        ));
        shortcuts.append(&row_action(
            &stage,
            &tx,
            "Rusti Desk",
            "view-grid-symbolic",
            UiAction::Desk(None),
        ));
        panel.append(&shortcuts);
        let heading = Label::builder()
            .label("Windows")
            .xalign(0.)
            .margin_start(6)
            .margin_top(6)
            .css_classes(["ember-muted"])
            .build();
        panel.append(&heading);
        let windows = GtkBox::new(Vertical, 2);
        panel.append(
            &ScrolledWindow::builder()
                .child(&windows)
                .css_classes(["ember-window-list"])
                .margin_bottom(10)
                .overlay_scrolling(false)
                .vexpand(true)
                .hscrollbar_policy(PolicyType::Never)
                .vscrollbar_policy(PolicyType::Automatic)
                .build(),
        );
        let tools = GtkBox::new(Horizontal, 6);
        let extras = GtkBox::new(Horizontal, 4);
        let mut seen = HashSet::new();
        let mut show_quota = false;
        let mut show_monitor = false;
        for section in [&config.bar.start, &config.bar.center, &config.bar.end] {
            for m in resolve_section_modules(section, &config.bar.groups) {
                if m == ModuleId::System {
                    show_monitor = true;
                    continue;
                }
                if matches!(&m, ModuleId::Widget(id) if id == "ai-usage")
                    && config.widget_visibility.get("ai-usage") != Some(&false)
                    && config
                        .widgets
                        .get("ai-usage")
                        .is_some_and(|w| w.on_click.is_empty())
                {
                    show_quota = true;
                    continue;
                }
                if !matches!(
                    m,
                    ModuleId::Clock
                        | ModuleId::Workspaces
                        | ModuleId::Dock
                        | ModuleId::Status
                        | ModuleId::Notifications
                ) && seen.insert(m.to_string())
                {
                    // The sidebar uses icon-only buttons. Give bundled tools
                    // a name in the drawer without replacing their handlers.
                    let named = match &m {
                        ModuleId::LidAwake => Some("Lid Awake"),
                        ModuleId::Caffeine => Some("Caffeine"),
                        ModuleId::Agents => Some("Agents"),
                        ModuleId::Widget(id) if id == "updates" => Some("Updates"),
                        _ => None,
                    };
                    self.populate_leaf_module(if named.is_some() { &tools } else { &extras }, &m);
                    if let Some(name) = named
                        && let Some(b) = tools.last_child().and_downcast::<Button>()
                        && let Some(child) = b.child()
                    {
                        b.set_hexpand(true);
                        b.set_halign(Align::Fill);
                        let item = GtkBox::new(Horizontal, 4);
                        item.set_halign(Align::Center);
                        item.set_valign(Align::Center);
                        item.add_css_class("ember-tool");
                        b.set_child(None::<&gtk4::Widget>);
                        if let Some(content) = child.downcast_ref::<GtkBox>() {
                            content.set_orientation(Horizontal);
                            content.set_spacing(4);
                        }
                        item.append(&child);
                        item.append(&Label::new(Some(name)));
                        b.set_child(Some(&item));
                    }
                    if let ModuleId::Widget(id) = &m
                        && config
                            .widgets
                            .get(id)
                            .is_some_and(|w| w.on_click.is_empty())
                        && let Some(view) = self.custom.last().filter(|v| v.id == *id)
                    {
                        view.button.add_css_class("ember-next-page");
                    }
                }
            }
        }
        self.extensions.attach(&extras);
        let updates = self
            .custom
            .iter()
            .find(|view| view.id == "updates")
            .filter(|_| {
                config.widget_visibility.get("updates") != Some(&false)
                    && config
                        .widgets
                        .get("updates")
                        .is_some_and(|w| w.stream && w.on_click.is_empty())
            })
            .map(|view| {
                tools.reorder_child_after(&view.button, gtk4::Widget::NONE);
                let shortcut = UpdateShortcut::new(instance, &tx);
                shortcut.sync(None);
                apps.insert_child_after(&shortcut.button, search.prev_sibling().as_ref());
                shortcut
            });
        let footer = AppsFooter::new(tools, extras);
        panel.append(&footer.root);
        let (w, h) = footer.size(0);
        stage.add(Kind::Apps, &apps, 52, Some((&panel, w, h)));

        let spaces = spaces::Spaces::new(&tx, stage.toggle(Kind::Spaces), instance);
        self.overview_buttons.push(spaces.overview.clone());
        let (w, h) = spaces::panel_size(1);
        stage.add(
            Kind::Spaces,
            &spaces.compact,
            spaces::WIDTH,
            Some((&spaces.detail, w, h)),
        );

        let capture = GtkBox::new(Horizontal, 4);
        capture.add_css_class("ember-capture");
        let mic = simple_button("", "Microphone", {
            let tx = tx.clone();
            move || send_ui_action(&tx, UiAction::Service(ServiceCommand::ToggleMicMute))
        });
        let mic_icon = Image::from_icon_name("audio-input-microphone-symbolic");
        mic.set_child(Some(&mic_icon));
        capture.append(&mic);
        let camera = Image::from_icon_name("camera-web-symbolic");
        let screen = Image::from_icon_name("video-display-symbolic");
        for (i, hint) in [(&camera, "Camera in use"), (&screen, "Screen sharing")] {
            i.set_pixel_size(18);
            i.set_tooltip_text(Some(hint));
            access::label(i, hint);
            capture.append(i);
        }
        if let Some(host) = self.recording.parent().and_downcast::<GtkBox>() {
            host.remove(&self.recording);
        }
        capture.append(&self.recording);
        stage.add(Kind::Capture, &capture, 60, None);
        let media = media::Media::new(&tx, stage.toggle(Kind::Music));
        stage.add(
            Kind::Music,
            &media.compact,
            222,
            Some((&media.detail, 312, 257)),
        );
        let quota = show_quota.then(|| quota::Quota::attach(&stage));
        let monitor = show_monitor.then(|| resources::Monitor::attach(&stage, &tx, instance));
        let forecast = config
            .bar
            .weather
            .as_ref()
            .and_then(|loc| weather::attach(&stage, loc));
        let system = system::System::new(&tx, stage.toggle(Kind::System), self.instance, config);
        self.clock_widgets.push(ClockWidgets {
            privacy: Rc::default(),
            button: system.clock_button.clone(),
            label: system.clock_label.clone(),
        });
        stage.add(
            Kind::System,
            &system.compact,
            156,
            Some((&system.detail, 282, system::PANEL_HEIGHT)),
        );
        stage.init();
        let ember = Ember {
            stage,
            spaces,
            media,
            system,
            windows,
            footer,
            tx,
            mic,
            mic_icon,
            camera,
            screen,
            capturing: Cell::default(),
            recording: Cell::new(self.recording.is_visible()),
            fullscreen: Cell::default(),
            apps: Cell::default(),
            updates,
            badge: Cell::default(),
            forecast,
            quota,
            monitor,
        };
        ember.update_capture();
        self.window.set_child(Some(&ember.stage.root));
        self.ember = Some(ember);
    }
}

impl Ember {
    pub(super) fn tucked(&self) -> bool {
        self.stage.root.has_css_class("tucked")
    }

    pub(super) fn monitor_visible(&self) -> bool {
        self.monitor
            .as_ref()
            .is_some_and(resources::Monitor::is_mapped)
    }
    pub(super) fn workspaces(
        &self,
        ws: &[WorkspaceView],
        colors: &crate::launcher::colors::Colors,
        previews: &HashMap<String, Vec<String>>,
    ) {
        self.spaces.update(ws, colors, previews);
        self.stage
            .fit_detail(Kind::Spaces, spaces::panel_size(ws.len()));
    }
    pub(super) fn update_quota(&self, hub: &crate::widget::Hub) {
        if let Some(view) = &self.quota {
            view.update(&self.stage, hub.get("ai-usage"));
        }
    }

    pub(super) fn agents(&self, list: &rusti_services::agents::AgentList) {
        self.spaces.update_agents(list);
    }
    pub(super) fn clock(&self, view: &ClockView) {
        self.system.update_clock(view);
        if let Some(weather) = &self.forecast {
            weather.tick();
        }
        if let Some(quota) = &self.quota {
            quota.tick(&self.stage);
        }
    }
    pub(super) fn recording(&self, on: bool) {
        if self.recording.replace(on) != on {
            self.update_capture();
        }
    }
    fn update_capture(&self) {
        let w = self.capturing.get() + if self.recording.get() { 48 } else { 0 };
        self.stage.adjust(Kind::Capture, Some(w + 16), w > 0);
        self.stage.sync_auto_hide();
    }
    pub(super) fn update_packages(&self, hub: &crate::widget::Hub) {
        if let Some(pin) = &self.updates {
            pin.sync(hub.get("updates"));
            self.fit_apps();
        }
    }

    fn fit_apps(&self) {
        let pin = self
            .updates
            .as_ref()
            .is_some_and(|p| p.button.get_visible());
        self.stage
            .fit_apps(self.apps.get() + 1 + usize::from(pin), self.badge.get());
    }

    pub(super) fn fit_apps_panel(&self) {
        let rows = access::children(self.windows.upcast_ref())
            .take(WINDOW_ROWS)
            .count();
        self.stage.fit_detail(Kind::Apps, self.footer.size(rows));
    }

    pub(super) fn apps(&self, entries: &[DockEntry], previous: &[DockEntry]) {
        self.apps.set(entries.len());
        self.fit_apps();
        // A title change rebuilds the list. Follow the same window, never a
        // replacement row that happened to take its position.
        let selected = access::children(self.windows.upcast_ref())
            .zip(previous.iter().flat_map(|entry| &entry.windows))
            .find_map(|(button, w)| button.is_focus().then_some(&w.id));
        clear_box(&self.windows);
        for e in entries {
            for w in &e.windows {
                let b = row_action(
                    &self.stage,
                    &self.tx,
                    if w.title.trim().is_empty() {
                        &e.display_name
                    } else {
                        &w.title
                    },
                    if w.focused {
                        "object-select-symbolic"
                    } else {
                        "window-new-symbolic"
                    },
                    UiAction::Dock(DockAction::FocusWindow {
                        window_id: w.id.clone(),
                    }),
                );
                set_css_class_active(&b, "active", w.focused);
                self.windows.append(&b);
                if selected == Some(&w.id) {
                    b.grab_focus();
                }
            }
        }
        if self.windows.first_child().is_none() {
            self.windows.append(
                &Label::builder()
                    .label("No open windows")
                    .valign(Align::Center)
                    .vexpand(true)
                    .css_classes(["ember-muted"])
                    .build(),
            );
        }
        self.fit_apps_panel();
    }
    pub(super) fn services(&self, s: &ServicesState) {
        self.system.update(s);
        let present = self.media.update(s);
        self.stage.adjust(Kind::Music, None, present);
        let badge = s.notifications.available && s.notifications.unread > 0;
        if self.badge.replace(badge) != badge {
            self.fit_apps();
        }
        let p = &s.privacy;
        let mute = s.audio.as_ref().and_then(|a| a.mic_muted);
        self.mic.set_visible(p.microphone);
        self.mic.set_sensitive(mute.is_some());
        let hint = match mute {
            Some(false) => "Microphone in use · Mute",
            Some(true) => "Microphone muted · Unmute",
            None => "Microphone in use",
        };
        self.mic.set_tooltip_text(Some(hint));
        access::label(&self.mic, hint);
        self.mic_icon.set_icon_name(Some(if mute == Some(true) {
            "microphone-sensitivity-muted-symbolic"
        } else {
            "audio-input-microphone-symbolic"
        }));
        self.camera.set_visible(p.camera);
        self.screen.set_visible(p.screen);
        let width =
            36 * i32::from(p.microphone) + 24 * i32::from(p.camera) + 24 * i32::from(p.screen);
        if self.capturing.replace(width) != width {
            self.update_capture();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apps_panel_reserves_a_single_empty_row_and_scrolls_past_five() {
        assert_eq!(apps_panel_size(0, 306, 74), (352, 263));
        assert_eq!(apps_panel_size(1, 306, 74), apps_panel_size(0, 306, 74));
        assert_eq!(apps_panel_size(5, 306, 74), (352, 419));
        assert_eq!(apps_panel_size(5, 306, 74), apps_panel_size(50, 306, 74));
    }

    #[test]
    fn apps_panel_reserves_the_natural_width_and_height_of_tools() {
        assert_eq!(apps_panel_size(1, 390, 74), (422, 263));
        assert_eq!(apps_panel_size(1, 390, 104), (422, 293));
        assert_eq!(apps_panel_size(1, 210, 36), (352, 225));
    }

    #[test]
    fn only_visible_native_fullscreen_covers_this_output() {
        let mut window = rusti_umbriel::Window {
            output: "eDP-1".into(),
            visible: true,
            maximized: true,
            ..Default::default()
        };
        assert!(!covers_output(&window, "eDP-1"));
        window.fullscreen = true;
        assert!(covers_output(&window, "eDP-1"));
        assert!(!covers_output(&window, "DP-2"));
        window.windowed_fullscreen = true;
        assert!(!covers_output(&window, "eDP-1"));
        window.windowed_fullscreen = false;
        window.minimized = true;
        assert!(!covers_output(&window, "eDP-1"));
        window.minimized = false;
        window.visible = false;
        assert!(!covers_output(&window, "eDP-1"));
    }
}
