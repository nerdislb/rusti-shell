//! Per-monitor GTK4 layer-shell bar window and section builders.

pub(crate) mod ember;
pub(crate) mod keyboard;
use crate::access;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, CenterBox, EventControllerScroll,
    EventControllerScrollFlags, EventSequenceState, GestureClick, GestureDrag, IconTheme, Image,
    Justification, Label, Orientation, Overlay, PropagationPhase, Revealer, RevealerTransitionType,
    gdk, gio, glib, pango,
};
use gtk4_layer_shell::{Edge, Layer, LayerShell};
use rusti_core::config::{BarConfig, Config, DockConfig, GroupConfig, ModuleId};
use rusti_services::{ServiceCommand, ServicesState, TrayPixmap};
use rusti_umbriel::{CompositorState, UmbrielAction};

use crate::desktop::{DesktopIndex, FALLBACK_ICON_NAME, IconSpec};
use crate::dock::{
    DRAG_THRESHOLD_PX, DockAction, DockInteractionGuard, DockPrimaryClick, DropIndicator, SlotSpan,
    compute_drop_target, dock_entry_tooltip, dock_window_badge_text, resolve_dock_primary_click,
};
use crate::model::{
    ClockView, DockEntry, StatusIconsView, SystemMetricsView, TrayItemView, WorkspaceView,
    any_metrics_visible, is_valid_tray_pixmap, project_dock, project_status_icons,
    project_system_metrics, project_tray_items, project_workspaces, sync_group_expanded_state,
};

const STATUS_ICON_SIZE: i32 = 15;
const PILL_ICON_SIZE: i32 = 14;
const CHEVRON_ICON_SIZE: i32 = 14;
const TRAY_ICON_SIZE: i32 = 16;

/// Existing Control Center pages available directly from dock cards.
#[derive(Debug, Clone, Copy)]
pub enum SystemLink {
    Settings,
    Displays,
    Session,
    Monitor,
}

/// Pages presented in place of an expanded dock card.
#[derive(Debug, Clone, Copy)]
pub enum DockPage {
    Controls,
    SystemLink(SystemLink),
    History,
    Badge,
    Search,
    QuickCenter,
    Apps,
    Agents,
    AppAgents,
}

/// Unified UI callback action emitted by bar widgets to the daemon main loop.
#[derive(Debug, Clone)]
pub enum UiAction {
    /// Compositor action forwarded to `rusti-umbriel`.
    Umbriel(UmbrielAction),
    /// System service command forwarded to `rusti-services`.
    Service(ServiceCommand),
    SettleLaptop(u64),
    ExtensionTaskCount(u64, Option<usize>),
    Widget(u64, String, crate::widget::Action),
    DockPage(u64, DockPage),
    /// Toggle the Control Center popup anchored to the bar.
    ToggleControlCenter,
    FocusBar(ApplicationWindow, bool),
    DismissCard(ApplicationWindow),
    ToggleOverview,
    Desk(Option<&'static str>),
    Notification(rusti_services::notifications::NotificationCommand),
    History(bool),
    /// Toggle the Calendar popup anchored to the clock.
    ToggleCalendar(u64),
    Focus(Option<bool>, Option<u16>),
    /// Notify the daemon that collapsible group visibility changed so it can
    /// recompute `metrics_active_tx` across all active monitor bars.
    MetricsVisibilityChanged,
    /// Open a `com.canonical.dbusmenu` popover for a tray item anchored at `anchor_widget`.
    OpenTrayMenu {
        item_id: String,
        anchor_widget: gtk4::Widget,
    },
    /// Open the dock context menu for `app_id` anchored at `anchor_widget`.
    OpenDockMenu {
        app_id: String,
        anchor_widget: gtk4::Widget,
    },
    /// Open (or toggle) the dock multi-window picker for `app_id` anchored at `anchor_widget`.
    OpenDockWindowPicker {
        app_id: String,
        anchor_widget: gtk4::Widget,
    },
    /// Close any open dock context menu or window picker (e.g. when a drag reorder begins).
    CloseDockMenu,
    /// Apply a dock management or window-focus action.
    Dock(DockAction),
    /// Notify the daemon that a wallpaper file was applied via the launcher.
    WallpaperApplied(std::path::PathBuf),
    /// Reload configuration, theme, and stylesheet on explicit user request.
    ReloadConfig,
    /// Acknowledge the normal live reload after a Settings write.
    SettingsSaved(async_channel::Sender<bool>),
    /// Open the launcher at the requested built-in page.
    OpenLauncher(rusti_core::control::LauncherMode),
    /// Focus the configured window after an agent was shown in it.
    FocusAgentWindow,
    /// Refresh the recording indicator on every bar.
    RecordingChanged,
    /// Stop the running screen recording from the bar.
    StopRecording,
}

/// Render-ready dock icon resolved against the active GTK icon theme and decoded file cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedIcon<T> {
    /// Themed icon name verified present in the active icon theme, or [`FALLBACK_ICON_NAME`].
    Named(String),
    /// Decoded image texture loaded from an absolute file path.
    Texture(T),
}

/// Lightweight per-bar cache for decoded file-backed dock icons and once-only
/// diagnostic deduplication for missing theme icons.
#[derive(Debug)]
pub struct DockIconCache<T> {
    files: HashMap<PathBuf, Option<T>>,
    warned_missing_names: HashSet<String>,
}

impl<T> Default for DockIconCache<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> DockIconCache<T> {
    /// Creates an empty [`DockIconCache`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            files: HashMap::new(),
            warned_missing_names: HashSet::new(),
        }
    }

    /// Clears all cached textures and logged-missing diagnostics (e.g. on config reload).
    pub fn clear(&mut self) {
        self.files.clear();
        self.warned_missing_names.clear();
    }
}

impl<T: Clone> DockIconCache<T> {
    /// Resolves `spec` to either a verified themed icon name, a cached decoded texture,
    /// or [`FALLBACK_ICON_NAME`] when a themed icon is absent or an image file fails to decode.
    pub fn resolve<FHasIcon, FLoadFile, E>(
        &mut self,
        spec: &IconSpec,
        has_theme_icon: FHasIcon,
        load_file: FLoadFile,
    ) -> ResolvedIcon<T>
    where
        FHasIcon: FnOnce(&str) -> bool,
        FLoadFile: FnOnce(&Path) -> Result<T, E>,
        E: fmt::Display,
    {
        match spec {
            IconSpec::Named(name) => {
                if name == FALLBACK_ICON_NAME || has_theme_icon(name) {
                    ResolvedIcon::Named(name.clone())
                } else {
                    if self.warned_missing_names.insert(name.clone()) {
                        tracing::debug!(
                            icon = %name,
                            fallback = FALLBACK_ICON_NAME,
                            "dock icon name not found in active GTK icon theme; using fallback"
                        );
                    }
                    ResolvedIcon::Named(FALLBACK_ICON_NAME.to_owned())
                }
            }
            IconSpec::File(path) => {
                if let Some(cached) = self.files.get(path) {
                    return match cached {
                        Some(texture) => ResolvedIcon::Texture(texture.clone()),
                        None => ResolvedIcon::Named(FALLBACK_ICON_NAME.to_owned()),
                    };
                }

                match load_file(path) {
                    Ok(texture) => {
                        self.files.insert(path.clone(), Some(texture.clone()));
                        ResolvedIcon::Texture(texture)
                    }
                    Err(err) => {
                        tracing::warn!(
                            path = %path.display(),
                            error = %err,
                            fallback = FALLBACK_ICON_NAME,
                            "failed to decode dock icon image file; using fallback"
                        );
                        self.files.insert(path.clone(), None);
                        ResolvedIcon::Named(FALLBACK_ICON_NAME.to_owned())
                    }
                }
            }
        }
    }
}

/// Decodes an image file at `path` into a GTK4 [`gdk::Texture`].
pub fn load_dock_texture(path: &Path) -> Result<gdk::Texture, glib::Error> {
    gdk::Texture::from_file(&gio::File::for_path(path))
}

/// Minimum allowed dock icon pixel size.
pub const MIN_DOCK_ICON_SIZE: i32 = 12;
/// Maximum allowed dock icon pixel size.
pub const MAX_DOCK_ICON_SIZE: i32 = 64;

/// Clamps configured dock icon pixel size to [`MIN_DOCK_ICON_SIZE`]..=[`MAX_DOCK_ICON_SIZE`].
#[must_use]
pub fn clamp_dock_icon_size(size: i32) -> i32 {
    size.clamp(MIN_DOCK_ICON_SIZE, MAX_DOCK_ICON_SIZE)
}

/// Resolved entry inside a bar section: either a standalone leaf module or
/// a 1-level collapsible module group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SectionEntry {
    /// Standalone non-group module rendered directly inside the section.
    Leaf(ModuleId),
    /// Collapsible accordion container wrapping validated direct leaf modules.
    Group {
        id: String,
        collapsed_default: bool,
        modules: Vec<ModuleId>,
    },
}

/// Resolves a configured bar section into standalone leaf modules and 1-level collapsible
/// [`SectionEntry::Group`] containers, safely skipping unknown, empty, nested, or recursive
/// `ModuleId::Group(id)` references.
#[must_use]
pub fn resolve_section_entries(modules: &[ModuleId], groups: &[GroupConfig]) -> Vec<SectionEntry> {
    let mut entries = Vec::new();
    for module in modules {
        match module {
            ModuleId::Group(id) => {
                let Some(group) = groups.iter().find(|g| g.id == *id) else {
                    tracing::warn!(
                        group_id = %id,
                        "skipping unknown bar module group reference"
                    );
                    continue;
                };

                let mut visited = HashSet::new();
                visited.insert(group.id.as_str());

                let mut children = Vec::new();
                for child in &group.modules {
                    match child {
                        ModuleId::Group(nested_id) => {
                            if visited.contains(nested_id.as_str()) {
                                tracing::warn!(
                                    group_id = %id,
                                    nested_group_id = %nested_id,
                                    "skipping recursive bar module group reference"
                                );
                            } else {
                                tracing::warn!(
                                    group_id = %id,
                                    nested_group_id = %nested_id,
                                    "skipping nested bar module group (max flatten depth is 1)"
                                );
                            }
                        }
                        leaf => children.push(leaf.clone()),
                    }
                }

                if children.is_empty() {
                    continue;
                }

                entries.push(SectionEntry::Group {
                    id: group.id.clone(),
                    collapsed_default: group.collapsed,
                    modules: children,
                });
            }
            leaf => entries.push(SectionEntry::Leaf(leaf.clone())),
        }
    }
    entries
}

fn resolve_bar_sections(bar: &BarConfig) -> [Vec<SectionEntry>; 3] {
    // Expansion state is keyed by group ID, so only its first placement owns a toggle.
    let mut placed = HashSet::new();
    [&bar.start, &bar.center, &bar.end].map(|modules| {
        let mut entries = resolve_section_entries(modules, &bar.groups);
        entries.retain(|entry| match entry {
            SectionEntry::Leaf(_) => true,
            SectionEntry::Group { id, .. } => placed.insert(id.clone()),
        });
        entries
    })
}

/// Expands a configured bar section's [`ModuleId`] list against `groups`,
/// flattening at most one level while safely skipping unknown or recursive
/// `ModuleId::Group(id)` references.
#[must_use]
pub fn resolve_section_modules(modules: &[ModuleId], groups: &[GroupConfig]) -> Vec<ModuleId> {
    let mut resolved = Vec::new();
    for entry in resolve_section_entries(modules, groups) {
        match entry {
            SectionEntry::Leaf(leaf) => resolved.push(leaf),
            SectionEntry::Group { modules, .. } => resolved.extend(modules),
        }
    }
    resolved
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BarSection {
    Start,
    Center,
    End,
}

struct WidgetView {
    id: String,
    button: Button,
    icon: Image,
    text: Label,
    percent: Label,
}

impl WidgetView {
    fn new(instance: u64, id: &str, tx: &async_channel::Sender<UiAction>) -> Self {
        use crate::widget::Action;
        let content = GtkBox::new(Orientation::Vertical, 0);
        let icon = Image::new();
        icon.set_pixel_size(PILL_ICON_SIZE);
        // Pango counts average glyph widths. Allow for wide capitals and
        // the percent sign in "100%"; the bar allocation still clips long text.
        let text = build_compact_label(None, "widget-text", 1, 4);
        let percent = build_compact_label(None, "widget-percent", 1, 6);
        content.append(&icon);
        content.append(&text);
        content.append(&percent);
        let button = build_compact_button(&content, &["pill-btn", "custom-widget"]);
        button.set_visible(false);
        let (sender, target) = (tx.clone(), id.to_owned());
        button.connect_clicked(move |_| {
            send_ui_action(
                &sender,
                UiAction::Widget(instance, target.clone(), Action::Click),
            )
        });
        let scroll = EventControllerScroll::new(
            EventControllerScrollFlags::VERTICAL | EventControllerScrollFlags::DISCRETE,
        );
        let (sender, target) = (tx.clone(), id.to_owned());
        scroll.connect_scroll(move |_, _, dy| {
            if dy == 0.0 {
                return glib::Propagation::Proceed;
            }
            let action = if dy < 0.0 {
                Action::ScrollUp
            } else {
                Action::ScrollDown
            };
            send_ui_action(&sender, UiAction::Widget(instance, target.clone(), action));
            glib::Propagation::Stop
        });
        button.add_controller(scroll);
        Self {
            id: id.to_owned(),
            button,
            icon,
            text,
            percent,
        }
    }

    fn update(&self, data: Option<&rusti_core::widget::WidgetData>) {
        let Some(d) = data.filter(|d| {
            d.visible && (!d.text.is_empty() || !d.icon.is_empty() || d.percent.is_some())
        }) else {
            self.button.set_visible(false);
            return;
        };
        access::label(&self.button, &format!("{} · {}", self.id, d.text));
        self.text.set_label(&d.text);
        self.text.set_visible(!d.text.is_empty());
        self.percent.set_visible(d.percent.is_some());
        if let Some(value) = d.percent {
            self.percent.set_label(&format!("{value}%"));
        }
        self.icon.set_visible(!d.icon.is_empty());
        if !d.icon.is_empty() {
            let theme = IconTheme::for_display(&self.icon.display());
            let name = if self.id == "updates"
                && self.button.has_css_class("ember-next-page")
                && d.icon == "software-update-available-symbolic"
                && theme.has_icon(ember::UPDATES_ICON)
            {
                ember::UPDATES_ICON
            } else {
                &d.icon
            };
            self.icon.set_icon_name(Some(if theme.has_icon(name) {
                name
            } else {
                FALLBACK_ICON_NAME
            }));
        }
        self.button
            .set_tooltip_text((!d.tooltip.is_empty()).then_some(d.tooltip.as_str()));
        let id_class = format!("widget-{}", self.id);
        // Preserve the F6 page handoff on each new widget report.
        let nested = self.button.has_css_class("ember-next-page");
        self.button
            .set_css_classes(&["pill-btn", "custom-widget", &id_class]);
        if nested {
            self.button.add_css_class("ember-next-page");
        }
        if !d.class.is_empty() {
            self.button.add_css_class(&format!("state-{}", d.class));
        }
        self.button.set_visible(true);
    }
}

#[derive(Default)]
struct ClockPrivacy {
    presenting: std::cell::Cell<bool>,
    preview: glib::WeakRef<Label>,
}

impl ClockPrivacy {
    fn event(&self, lookup: impl FnOnce() -> Option<String>) -> Option<String> {
        if self.presenting.get() {
            None
        } else {
            lookup()
        }
    }

    fn set_presenting(&self, active: bool) -> bool {
        if self.presenting.replace(active) == active {
            return false;
        }
        // A custom tooltip can remain mapped while the pointer is stationary.
        if active && let Some(label) = self.preview.upgrade() {
            label.set_text("");
        }
        true
    }
}

struct ClockWidgets {
    privacy: Rc<ClockPrivacy>,
    button: Button,
    label: Label,
}

struct StatusWidgets {
    microphone: Image,
    camera: Image,
    screen: Image,
    network_btn: Button,
    network_img: Image,
    bluetooth_btn: Button,
    bluetooth_img: Image,
    bluetooth_label: Label,
    audio_btn: Button,
    audio_img: Image,
    battery_btn: Button,
    battery_img: Image,
    battery_label: Label,
}

struct SystemMetricsWidgets {
    container: GtkBox,
    cpu_label: Label,
    mem_label: Label,
}

struct ActiveDockDrag {
    from_idx: usize,
    app_id: String,
    start_axis: f64,
    slots: Vec<SlotSpan>,
    buttons: Vec<Button>,
    active: bool,
    target_idx: usize,
    indicator: Option<DropIndicator>,
}

struct DockContainer {
    container: GtkBox,
    interaction: Rc<RefCell<DockInteractionGuard>>,
    pinned_apps: Rc<RefCell<Vec<String>>>,
    active_drag: Rc<RefCell<Option<ActiveDockDrag>>>,
}

/// One layer-shell window per monitor, shared by both bar layouts.
pub struct BarWindow {
    // Connector names may arrive late or be reused after a reconnect.
    pub(crate) instance: u64,
    window: ApplicationWindow,
    monitor: gdk::Monitor,
    recording_host: GtkBox,
    root: CenterBox,
    ember: Option<ember::Ember>,
    start_box: GtkBox,
    center_box: GtkBox,
    end_box: GtkBox,
    recording: Button,
    recording_label: Label,
    output_name: String,
    bar_config: BarConfig,
    project_colors: crate::launcher::colors::Colors,
    dock_config: DockConfig,
    audio_step_percent: u8,
    action_tx: async_channel::Sender<UiAction>,
    group_expanded: Rc<RefCell<HashMap<String, bool>>>,
    custom: Vec<WidgetView>,
    pub(crate) extensions: crate::extensions::Strip,
    agents: Vec<crate::agents::BarView>,
    clock_widgets: Vec<ClockWidgets>,
    workspace_containers: Vec<GtkBox>,
    overview_buttons: Vec<Button>,
    workspace_icons: Rc<RefCell<HashMap<String, Vec<String>>>>,
    pub(crate) previews: Rc<crate::dock::previews::Previews>,
    dock_containers: Vec<DockContainer>,
    status_widgets: Vec<StatusWidgets>,
    metrics_widgets: Vec<SystemMetricsWidgets>,
    lid_awake_buttons: Vec<Button>,
    caffeine_buttons: Vec<Button>,
    badges: Vec<(Button, Label)>,
    tray_containers: Vec<GtkBox>,
    last_clock: RefCell<Option<ClockView>>,
    last_workspaces: Option<Vec<WorkspaceView>>,
    last_dock: Option<Vec<DockEntry>>,
    last_services: Option<ServicesState>,
    last_status: Option<StatusIconsView>,
    last_metrics: Option<SystemMetricsView>,
    last_tray: Option<Vec<TrayItemView>>,
    icon_cache: DockIconCache<gdk::Texture>,
}

pub(crate) fn sidebar_width(config: &Config) -> u32 {
    if config.bar.ember() {
        0
    } else {
        config.bar.clamped_width() + inset(config) as u32
    }
}

pub(crate) fn inset(config: &Config) -> i32 {
    if config.appearance.profile == rusti_core::config::ColorProfile::Ink {
        6
    } else {
        0
    }
}
impl BarWindow {
    /// Creates a layer-shell bar window bound to `monitor`.
    #[must_use]
    pub fn new(
        app: &Application,
        monitor: &gdk::Monitor,
        output_name: String,
        config: &Config,
        action_tx: async_channel::Sender<UiAction>,
    ) -> Self {
        let window = ApplicationWindow::builder()
            .application(app)
            .decorated(false)
            .build();
        window.add_css_class("rusti-bar");
        window.set_title(Some("Rusti bar"));
        keyboard::attach(&window, &action_tx);

        if gtk4_layer_shell::is_supported() {
            window.init_layer_shell();
            window.set_namespace(Some("rusti-bar"));
            window.set_margin(Edge::Left, inset(config));
            window.set_layer(Layer::Top);
            window.set_monitor(Some(monitor));
            window.set_anchor(Edge::Left, true);
            window.set_anchor(Edge::Top, true);
            window.set_anchor(Edge::Bottom, true);
            window.auto_exclusive_zone_enable();
        } else {
            tracing::warn!(
                output = %output_name,
                "gtk4-layer-shell is not supported on this display; using standard window"
            );
        }

        let width = config.bar.clamped_width() as i32;
        window.set_default_size(width, -1);

        let root = CenterBox::new();
        root.set_orientation(Orientation::Vertical);
        root.set_hexpand(true);
        root.set_vexpand(true);
        root.set_width_request(width);
        root.add_css_class("bar-root");

        let start_box = GtkBox::new(Orientation::Vertical, 4);
        start_box.set_halign(Align::Center);
        start_box.add_css_class("start-modules");

        let center_box = GtkBox::new(Orientation::Vertical, 4);
        center_box.set_halign(Align::Center);
        center_box.set_valign(Align::Center);
        center_box.add_css_class("center-modules");

        let end_box = GtkBox::new(Orientation::Vertical, 4);
        end_box.set_halign(Align::Center);
        end_box.add_css_class("end-modules");

        root.set_start_widget(Some(&start_box));
        root.set_center_widget(Some(&center_box));
        // Independent of the configured modules and of section rebuilds.
        let (recording, recording_label) = build_recording_indicator(&action_tx);
        let end = GtkBox::new(Orientation::Vertical, 4);
        end.append(&recording);
        end.append(&end_box);
        root.set_end_widget(Some(&end));
        window.set_child(Some(&root));

        let mut initial_expanded = HashMap::new();
        sync_group_expanded_state(&mut initial_expanded, None, &config.bar.groups);

        let mut bar = Self {
            window,
            root,
            monitor: monitor.clone(),
            recording_host: end,
            ember: None,
            start_box,
            center_box,
            end_box,
            recording,
            recording_label,
            instance: {
                use std::sync::atomic::{AtomicU64, Ordering};
                static NEXT: AtomicU64 = AtomicU64::new(1);
                NEXT.fetch_add(1, Ordering::Relaxed)
            },
            output_name,
            bar_config: config.bar.clone(),
            project_colors: Default::default(),
            dock_config: config.dock.clone(),
            audio_step_percent: config.services.audio_step_percent,
            action_tx,
            group_expanded: Rc::new(RefCell::new(initial_expanded)),
            custom: Vec::new(),
            extensions: crate::extensions::Strip::new(),
            agents: Vec::new(),
            clock_widgets: Vec::new(),
            workspace_containers: Vec::new(),
            overview_buttons: Vec::new(),
            workspace_icons: Rc::default(),
            previews: Rc::default(),
            dock_containers: Vec::new(),
            status_widgets: Vec::new(),
            metrics_widgets: Vec::new(),
            lid_awake_buttons: Vec::new(),
            caffeine_buttons: Vec::new(),
            badges: Vec::new(),
            tray_containers: Vec::new(),
            last_clock: RefCell::new(None),
            last_workspaces: None,
            last_dock: None,
            last_services: None,
            last_status: None,
            last_metrics: None,
            last_tray: None,
            icon_cache: DockIconCache::new(),
        };
        bar.rebuild_sections(config);

        let default_services = ServicesState::default();
        bar.render_status(&project_status_icons(&default_services));
        bar.render_metrics(&project_system_metrics(&default_services));
        bar
    }

    /// Returns the underlying [`ApplicationWindow`].
    #[must_use]
    pub fn window(&self) -> &ApplicationWindow {
        &self.window
    }

    /// Returns the Wayland output name associated with this bar window.
    #[must_use]
    pub fn output_name(&self) -> &str {
        &self.output_name
    }

    /// Reports whether any [`ModuleId::System`] widget is currently visible (either
    /// top-level or inside an expanded collapsible group) on this bar window.
    #[must_use]
    pub fn has_expanded_metrics(&self) -> bool {
        if let Some(ember) = &self.ember {
            return ember.monitor_visible();
        }
        let expanded = self.group_expanded.borrow();
        any_metrics_visible(&self.bar_config, &expanded)
    }

    pub(crate) fn set_project_colors(&mut self, colors: &crate::launcher::colors::Colors) {
        if self.project_colors != *colors {
            self.project_colors.clone_from(colors);
            self.last_workspaces = None;
        }
    }

    /// Updates the output name if the compositor advertises `connector` asynchronously.
    pub fn set_output_name(&mut self, output_name: String) {
        if self.output_name != output_name {
            self.output_name = output_name;
            self.last_workspaces = None;
        }
    }

    /// Rebuilds the Start/Center/End sections cleanly after a configuration reload,
    /// resetting any group whose `collapsed` default changed while preserving
    /// manual toggle states for groups whose `collapsed` default stayed unchanged.
    pub fn rebuild(
        &mut self,
        config: &Config,
        state: &CompositorState,
        desktop_index: &DesktopIndex,
    ) {
        if config.bar.ember() != self.bar_config.ember() {
            self.release_bar();
        }
        sync_group_expanded_state(
            &mut self.group_expanded.borrow_mut(),
            Some(&self.bar_config.groups),
            &config.bar.groups,
        );
        self.bar_config = config.bar.clone();
        self.dock_config = config.dock.clone();
        self.audio_step_percent = config.services.audio_step_percent;
        self.icon_cache.clear();
        // Every DesktopIndex rescan rebuilds the bar. Re-resolve icons even
        // when no windows have moved since the previous scan.
        self.last_workspaces = None;
        self.last_dock = None;
        self.last_status = None;
        self.last_metrics = None;
        self.last_tray = None;

        self.rebuild_sections(config);

        if let Some(clock_view) = self.last_clock.borrow().clone() {
            self.apply_clock_to_labels(&clock_view);
        }
        self.update_compositor(state, desktop_index);
        if let Some(services) = self.last_services.clone() {
            self.update_services(&services);
        } else {
            let default_services = ServicesState::default();
            self.render_status(&project_status_icons(&default_services));
            self.render_metrics(&project_system_metrics(&default_services));
        }
    }

    /// Updates workspace indicators and dock entries from the latest compositor snapshot.
    pub fn update_compositor(&mut self, state: &CompositorState, desktop_index: &DesktopIndex) {
        self.sync_ember_state(state);
        let workspaces = project_workspaces(state, &self.output_name);
        if self.last_workspaces.as_ref() != Some(&workspaces) {
            // Keep existing buttons (and their hover state) on window changes.
            let mut previews = self.workspace_icons.borrow_mut();
            previews.clear();
            for ws in &workspaces {
                let names = workspace_preview_icons(&ws.preview_apps, desktop_index);
                previews.insert(ws.id.clone(), names);
            }
            drop(previews);
            if let Some(ember) = &self.ember {
                ember.workspaces(
                    &workspaces,
                    &self.project_colors,
                    &self.workspace_icons.borrow(),
                );
            }
            self.render_workspaces(&workspaces);
            self.last_workspaces = Some(workspaces);
        }

        let dock_entries = project_dock(state, &self.dock_config, desktop_index);
        if self.last_dock.as_ref() != Some(&dock_entries) {
            self.render_dock(&dock_entries);
            if let Some(ember) = &self.ember {
                ember.apps(&dock_entries, self.last_dock.as_deref().unwrap_or_default());
            }
            self.last_dock = Some(dock_entries);
        }
    }

    /// Updates the active pinned app list and re-renders only the dock when changed.
    pub fn set_pinned_apps(
        &mut self,
        pinned: Vec<String>,
        state: &CompositorState,
        desktop_index: &DesktopIndex,
    ) {
        if self.dock_config.pinned == pinned {
            return;
        }
        self.dock_config.pinned = pinned;
        self.update_compositor(state, desktop_index);
    }

    /// Updates status icons, inhibitor pills, system metrics, and tray buttons from `state`.
    pub fn update_services(&mut self, state: &ServicesState) {
        if let Some(ember) = &self.ember {
            ember.services(state);
        }
        let s = &state.notifications;
        let text = crate::notifications::badge(s).filter(|_| self.ember.is_none() || s.unread > 0);
        for (button, label) in &self.badges {
            button.set_visible(text.is_some());
            if let Some(value) = &text {
                if label.text() != value.as_str() {
                    label.set_text(value);
                }
                access::label(button, &format!("Notifications · {} unread", s.unread));
                set_css_class_active(button, "active", s.unread > 0 && !s.dnd);
                button.set_tooltip_text(Some(&format!(
                    "Notifications · {} unread{}",
                    s.unread,
                    if s.dnd { " · Do Not Disturb" } else { "" }
                )));
            }
        }
        let status = project_status_icons(state);
        let mut any_changed = false;
        if self.last_status.as_ref() != Some(&status) {
            self.render_status(&status);
            self.last_status = Some(status);
            any_changed = true;
        }

        let metrics = project_system_metrics(state);
        if self.last_metrics.as_ref() != Some(&metrics) {
            self.render_metrics(&metrics);
            self.last_metrics = Some(metrics);
            any_changed = true;
        }

        let tray = project_tray_items(&state.tray);
        if self.last_tray.as_ref() != Some(&tray) {
            self.render_tray(&tray);
            self.fit_apps_panel();
            self.last_tray = Some(tray);
            any_changed = true;
        }

        remember_services(&mut self.last_services, state, any_changed);
    }

    pub(crate) fn sync_overview(&self, open: bool, allowed: bool) {
        let hint = if open {
            "Close workspace overview"
        } else if allowed {
            "Workspace overview · Drag windows between workspaces"
        } else {
            "Workspace overview unavailable while previews are off"
        };
        for button in &self.overview_buttons {
            set_css_class_active(button, "focused", open);
            button.set_sensitive(open || allowed);
            if button.tooltip_text().as_deref() != Some(hint) {
                button.set_tooltip_text(Some(hint));
            }
        }
    }

    pub(crate) fn set_presenting(&self, active: bool) {
        self.set_ember_presenting(active);
        for clock in &self.clock_widgets {
            if clock.privacy.set_presenting(active) {
                clock.button.trigger_tooltip_query();
            }
        }
    }

    pub(crate) fn bind_calendar(&self, calendar: &Rc<crate::reminders::Controller>) {
        self.bind_countdown(calendar);
        for clock in &self.clock_widgets {
            let weak = Rc::downgrade(calendar);
            let privacy = clock.privacy.clone();
            clock
                .button
                .connect_query_tooltip(move |button, _, _, _, tooltip| {
                    let Some(next) = privacy.event(|| weak.upgrade()?.next_event()) else {
                        return false;
                    };
                    let date = button.tooltip_text().unwrap_or_default();
                    let label = Label::builder()
                        .label(format!("{date}\n{next}"))
                        .max_width_chars(38)
                        .ellipsize(pango::EllipsizeMode::End)
                        .css_classes(["icloud-next"])
                        .build();
                    privacy.preview.set(Some(&label));
                    tooltip.set_custom(Some(&label));
                    true
                });
        }
    }

    /// Updates all vertical clock labels and tooltips from `view`.
    pub fn update_clock(&self, view: &ClockView) {
        *self.last_clock.borrow_mut() = Some(view.clone());
        self.apply_clock_to_labels(view);
    }

    /// Shows the elapsed recording time while a recorder is running.
    pub(crate) fn set_recording(&self, recording: Option<crate::capture::Recording>) {
        use crate::capture::Recording;
        access::label(&self.recording, "Stop screen recording");
        self.recording.set_visible(recording.is_some());
        if let Some(ember) = &self.ember {
            ember.recording(recording.is_some());
        }
        self.recording
            .set_sensitive(matches!(recording, Some(Recording::Running { .. })));
        match recording {
            Some(Recording::Running { minutes }) => {
                self.recording_label
                    .set_text(&format!("{}m", minutes.min(999)));
                self.recording.set_tooltip_text(Some(&format!(
                    "Recording the screen · {minutes} min · Click to stop"
                )));
            }
            Some(Recording::Saving) => {
                self.recording_label.set_text("…");
                self.recording
                    .set_tooltip_text(Some("Saving the recording"));
            }
            None => {}
        }
    }

    /// Toggles bar visibility and layer-shell exclusive zone cleanly.
    pub fn set_visible_bar(&self, visible: bool) {
        if !visible {
            self.window.set_visible(false);
            self.release_bar();
            if self.window.is_layer_window() {
                self.window.set_exclusive_zone(0);
            }
            return;
        }
        // A tall layer remapped at rest can retain an unfinished GTK frame.
        // Keep its surface alive for pending pointer events while hidden, then
        // start a fresh frame clock immediately before showing it again.
        if self.ember.is_some() && !self.window.is_mapped() && self.window.is_realized() {
            WidgetExt::unrealize(&self.window);
        }
        if self.window.is_layer_window() {
            if self.ember.is_some() {
                self.window
                    .set_exclusive_zone(ember::zone(&self.bar_config));
            } else {
                self.window.auto_exclusive_zone_enable();
            }
        }
        self.window.present();
    }

    pub(crate) fn update_widgets(&self, hub: &crate::widget::Hub, changed: Option<&str>) {
        if changed.is_none_or(|id| id == "ai-usage")
            && let Some(e) = &self.ember
        {
            e.update_quota(hub);
        }
        if changed.is_none_or(|id| id == "updates")
            && let Some(e) = &self.ember
        {
            e.update_packages(hub);
        }
        for view in &self.custom {
            if changed.is_none_or(|id| id == view.id) {
                view.update(hub.get(&view.id));
            }
        }
        self.fit_apps_panel();
    }

    pub(crate) fn update_agents(&self, list: &rusti_services::agents::AgentList) {
        if let Some(ember) = &self.ember {
            ember.agents(list);
        }
        for view in &self.agents {
            view.update(list);
        }
        self.fit_apps_panel();
    }

    pub(crate) fn fit_apps_panel(&self) {
        if let Some(ember) = &self.ember {
            ember.fit_apps_panel();
        }
    }

    fn rebuild_sections(&mut self, config: &Config) {
        let tucked = self.ember.as_ref().is_some_and(ember::Ember::tucked);
        if self.ember.take().is_some() {
            if let Some(host) = self.recording.parent().and_downcast::<GtkBox>() {
                host.remove(&self.recording);
            }
            self.window.set_child(gtk4::Widget::NONE);
        }
        clear_box(&self.start_box);
        clear_box(&self.center_box);
        clear_box(&self.end_box);
        self.custom.clear();
        self.agents.clear();
        self.clock_widgets.clear();
        self.workspace_containers.clear();
        self.overview_buttons.clear();
        self.dock_containers.clear();
        self.status_widgets.clear();
        self.metrics_widgets.clear();
        self.lid_awake_buttons.clear();
        self.caffeine_buttons.clear();
        self.badges.clear();
        self.tray_containers.clear();

        if config.bar.ember() {
            self.build_ember(config, tucked);
            return;
        }
        self.restore_left(config);
        let [start_entries, center_entries, end_entries] = resolve_bar_sections(&config.bar);

        let start_box = self.start_box.clone();
        let center_box = self.center_box.clone();
        let end_box = self.end_box.clone();

        self.populate_section(&start_box, &start_entries, BarSection::Start);
        self.extensions.attach(&start_box);
        self.populate_section(&center_box, &center_entries, BarSection::Center);
        self.populate_section(&end_box, &end_entries, BarSection::End);
    }

    fn populate_section(
        &mut self,
        container: &GtkBox,
        entries: &[SectionEntry],
        section: BarSection,
    ) {
        for entry in entries {
            match entry {
                SectionEntry::Leaf(module) => self.populate_leaf_module(container, module),
                SectionEntry::Group {
                    id,
                    collapsed_default,
                    modules,
                } => {
                    self.populate_group(container, id, *collapsed_default, modules, section);
                }
            }
        }
    }

    fn populate_group(
        &mut self,
        container: &GtkBox,
        group_id: &str,
        collapsed_default: bool,
        modules: &[ModuleId],
        section: BarSection,
    ) {
        let is_expanded = self
            .group_expanded
            .borrow()
            .get(group_id)
            .copied()
            .unwrap_or(!collapsed_default);

        let group_box = GtkBox::new(Orientation::Vertical, 2);
        group_box.set_halign(Align::Center);
        group_box.set_hexpand(false);
        group_box.add_css_class("bar-group");

        let content_box = GtkBox::new(Orientation::Vertical, 2);
        content_box.set_halign(Align::Center);
        content_box.set_hexpand(false);
        content_box.add_css_class("group-content");

        for leaf in modules {
            self.populate_leaf_module(&content_box, leaf);
        }

        let revealer = Revealer::new();
        revealer.add_css_class("group-revealer");
        revealer.set_transition_type(match section {
            BarSection::End => RevealerTransitionType::SlideUp,
            BarSection::Start | BarSection::Center => RevealerTransitionType::SlideDown,
        });
        revealer.set_transition_duration(crate::motion::duration());
        revealer.set_reveal_child(is_expanded);
        revealer.set_child(Some(&content_box));

        let chevron_image = Image::from_icon_name(group_chevron_icon(is_expanded, section));
        chevron_image.set_pixel_size(CHEVRON_ICON_SIZE);

        let toggle_btn = Button::new();
        toggle_btn.set_child(Some(&chevron_image));
        toggle_btn.set_has_frame(false);
        toggle_btn.set_focusable(false);
        toggle_btn.set_halign(Align::Center);
        toggle_btn.set_hexpand(false);
        toggle_btn.add_css_class("group-toggle");
        access::label(&toggle_btn, &format!("Group {group_id}"));
        toggle_btn.update_state(&[gtk4::accessible::State::Expanded(Some(is_expanded))]);
        set_css_class_active(&toggle_btn, "expanded", is_expanded);
        toggle_btn.set_tooltip_text(Some(&group_toggle_tooltip(group_id, is_expanded)));

        let expanded_map = Rc::clone(&self.group_expanded);
        let group_id_owned = group_id.to_owned();
        let revealer_for_click = revealer.clone();
        let chevron_for_click = chevron_image.clone();
        let tx = self.action_tx.clone();
        toggle_btn.connect_clicked(move |btn| {
            let next_expanded = {
                let mut map = expanded_map.borrow_mut();
                let current = map
                    .get(&group_id_owned)
                    .copied()
                    .unwrap_or(!collapsed_default);
                let next = !current;
                map.insert(group_id_owned.clone(), next);
                next
            };
            revealer_for_click.set_reveal_child(next_expanded);
            chevron_for_click.set_icon_name(Some(group_chevron_icon(next_expanded, section)));
            btn.update_state(&[gtk4::accessible::State::Expanded(Some(next_expanded))]);
            set_css_class_active(btn, "expanded", next_expanded);
            btn.set_tooltip_text(Some(&group_toggle_tooltip(&group_id_owned, next_expanded)));
            send_ui_action(&tx, UiAction::MetricsVisibilityChanged);
        });

        match section {
            BarSection::End => {
                group_box.append(&revealer);
                group_box.append(&toggle_btn);
            }
            BarSection::Start | BarSection::Center => {
                group_box.append(&toggle_btn);
                group_box.append(&revealer);
            }
        }

        container.append(&group_box);
    }

    fn populate_leaf_module(&mut self, container: &GtkBox, module: &ModuleId) {
        match module {
            ModuleId::Clock => {
                let label = Label::new(None);
                label.add_css_class("clock");
                label.set_justify(Justification::Center);
                label.set_halign(Align::Center);
                label.set_hexpand(false);
                label.set_max_width_chars(3);

                let button = Button::new();
                button.set_child(Some(&label));
                button.set_has_frame(false);
                button.set_focusable(false);
                button.set_halign(Align::Center);
                button.set_hexpand(false);
                button.add_css_class("clock-btn");

                let tx = self.action_tx.clone();
                let instance = self.instance;
                button.connect_clicked(move |_| {
                    send_ui_action(&tx, UiAction::ToggleCalendar(instance));
                });

                container.append(&button);
                self.clock_widgets.push(ClockWidgets {
                    button,
                    label,
                    privacy: Rc::default(),
                });
            }
            ModuleId::Workspaces => {
                let ws_box = GtkBox::new(Orientation::Vertical, 2);
                ws_box.add_css_class("workspaces");
                ws_box.set_halign(Align::Center);
                ws_box.set_hexpand(false);

                let scroll = EventControllerScroll::new(
                    EventControllerScrollFlags::VERTICAL | EventControllerScrollFlags::DISCRETE,
                );
                let tx = self.action_tx.clone();
                scroll.connect_scroll(move |_, _dx, dy| {
                    if dy > 0.0 {
                        send_ui_action(&tx, UiAction::Umbriel(UmbrielAction::WorkspaceNext));
                        glib::Propagation::Stop
                    } else if dy < 0.0 {
                        send_ui_action(&tx, UiAction::Umbriel(UmbrielAction::WorkspacePrevious));
                        glib::Propagation::Stop
                    } else {
                        glib::Propagation::Proceed
                    }
                });
                ws_box.add_controller(scroll);

                container.append(&ws_box);
                self.workspace_containers.push(ws_box);

                let icon = Image::from_icon_name("view-paged-symbolic");
                icon.set_pixel_size(16);
                let overview = build_compact_button(&icon, &["workspace", "workspace-overview"]);
                let tx = self.action_tx.clone();
                overview.connect_clicked(move |_| send_ui_action(&tx, UiAction::ToggleOverview));
                container.append(&overview);
                access::label(&overview, "Workspace overview");
                self.overview_buttons.push(overview);
            }
            ModuleId::Dock => {
                let horizontal = self.bar_config.ember();
                let dock_box = GtkBox::new(
                    if horizontal {
                        Orientation::Horizontal
                    } else {
                        Orientation::Vertical
                    },
                    2,
                );
                dock_box.add_css_class("dock");
                dock_box.set_halign(Align::Center);
                dock_box.set_hexpand(false);

                let interaction = Rc::new(RefCell::new(DockInteractionGuard::default()));
                let pinned_apps: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
                let active_drag: Rc<RefCell<Option<ActiveDockDrag>>> = Rc::new(RefCell::new(None));

                let drag = GestureDrag::new();
                drag.set_button(gdk::BUTTON_PRIMARY);
                drag.set_propagation_phase(PropagationPhase::Capture);

                {
                    // Weak: the gesture belongs to the dock and must not keep it alive.
                    let dock_for_begin = dock_box.downgrade();
                    let interaction = Rc::clone(&interaction);
                    let pinned_apps = Rc::clone(&pinned_apps);
                    let active_drag = Rc::clone(&active_drag);
                    drag.connect_drag_begin(move |_gesture, start_x, start_y| {
                        let Some(dock_for_begin) = dock_for_begin.upgrade() else {
                            return;
                        };
                        interaction.borrow_mut().clear_click_suppression();
                        clear_active_drag(&active_drag, &dock_for_begin);

                        let pinned = pinned_apps.borrow();
                        if pinned.len() < 2 {
                            return;
                        }

                        let mut buttons = Vec::with_capacity(pinned.len());
                        let mut slots = Vec::with_capacity(pinned.len());
                        let mut hit_idx = None;
                        let mut child = dock_for_begin.first_child();
                        for idx in 0..pinned.len() {
                            let Some(widget) = child else {
                                return;
                            };
                            let next = widget.next_sibling();
                            let Ok(button) = widget.downcast::<Button>() else {
                                return;
                            };
                            let Some(bounds) = button.compute_bounds(&dock_for_begin) else {
                                return;
                            };
                            let left = f64::from(bounds.x());
                            let right = left + f64::from(bounds.width());
                            let top = f64::from(bounds.y());
                            let bottom = top + f64::from(bounds.height());
                            if start_x >= left
                                && start_x <= right
                                && start_y >= top
                                && start_y <= bottom
                            {
                                hit_idx = Some(idx);
                            }
                            slots.push(if horizontal {
                                SlotSpan {
                                    top: left,
                                    bottom: right,
                                }
                            } else {
                                SlotSpan { top, bottom }
                            });
                            buttons.push(button);
                            child = next;
                        }

                        let Some(from_idx) = hit_idx else {
                            return;
                        };
                        let Some(app_id) = pinned.get(from_idx).cloned() else {
                            return;
                        };
                        if slots.len() < 2 || from_idx >= slots.len() {
                            return;
                        }

                        *active_drag.borrow_mut() = Some(ActiveDockDrag {
                            from_idx,
                            app_id,
                            start_axis: if horizontal { start_x } else { start_y },
                            slots,
                            buttons,
                            active: false,
                            target_idx: from_idx,
                            indicator: None,
                        });
                    });
                }

                {
                    let dock_for_update = dock_box.downgrade();
                    let interaction = Rc::clone(&interaction);
                    let active_drag = Rc::clone(&active_drag);
                    let tx = self.action_tx.clone();
                    drag.connect_drag_update(move |gesture, offset_x, offset_y| {
                        let Some(dock_for_update) = dock_for_update.upgrade() else {
                            return;
                        };
                        // Compute all state transitions inside a short borrow and drop `slot`
                        // before calling GTK methods that can re-entrantly fire `cancel`.
                        let transition = {
                            let mut slot = active_drag.borrow_mut();
                            let Some(drag_state) = slot.as_mut() else {
                                return;
                            };

                            let mut just_activated = None;
                            if !drag_state.active {
                                if offset_x.hypot(offset_y) < DRAG_THRESHOLD_PX {
                                    return;
                                }
                                drag_state.active = true;
                                just_activated =
                                    drag_state.buttons.get(drag_state.from_idx).cloned();
                            }

                            let pointer_axis = drag_state.start_axis
                                + if horizontal { offset_x } else { offset_y };
                            let indicator_change = compute_drop_target(
                                drag_state.from_idx,
                                pointer_axis,
                                &drag_state.slots,
                            )
                            .and_then(
                                |(target_idx, next_indicator)| {
                                    drag_state.target_idx = target_idx;
                                    if drag_state.indicator != next_indicator {
                                        let prev = drag_state.indicator;
                                        drag_state.indicator = next_indicator;
                                        Some((
                                            prev.and_then(|ind| {
                                                drop_indicator_button(&drag_state.buttons, ind)
                                            }),
                                            next_indicator.and_then(|ind| {
                                                drop_indicator_button(&drag_state.buttons, ind)
                                            }),
                                        ))
                                    } else {
                                        None
                                    }
                                },
                            );

                            (just_activated, indicator_change)
                        };

                        if let Some(dragged_btn) = transition.0 {
                            interaction.borrow_mut().begin_drag();
                            gesture.set_state(EventSequenceState::Claimed);
                            // If `set_state` synchronously cancelled the drag, avoid re-adding CSS.
                            if active_drag.borrow().is_none() {
                                return;
                            }
                            dock_for_update.add_css_class("dock-dragging");
                            dragged_btn.add_css_class("dragging");
                            send_ui_action(&tx, UiAction::CloseDockMenu);
                        }

                        if let Some((prev_btn, next_btn)) = transition.1 {
                            if let Some((btn, class)) = prev_btn {
                                btn.remove_css_class(class);
                            }
                            if let Some((btn, class)) = next_btn {
                                btn.add_css_class(class);
                            }
                        }
                    });
                }

                {
                    let dock_for_end = dock_box.downgrade();
                    let interaction = Rc::clone(&interaction);
                    let active_drag = Rc::clone(&active_drag);
                    let tx = self.action_tx.clone();
                    drag.connect_drag_end(move |_gesture, _offset_x, _offset_y| {
                        let Some(dock_for_end) = dock_for_end.upgrade() else {
                            return;
                        };
                        let Some(finished) = active_drag.borrow_mut().take() else {
                            return;
                        };
                        clear_drag_classes(&finished, &dock_for_end);
                        if finished.active {
                            interaction.borrow_mut().end_drag();
                            if finished.target_idx != finished.from_idx {
                                send_ui_action(
                                    &tx,
                                    UiAction::Dock(DockAction::MovePinned {
                                        app_id: finished.app_id,
                                        target_index: finished.target_idx,
                                    }),
                                );
                            }
                        }
                    });
                }

                {
                    let dock_for_cancel = dock_box.downgrade();
                    let interaction = Rc::clone(&interaction);
                    let active_drag = Rc::clone(&active_drag);
                    drag.connect_cancel(move |_gesture, _seq| {
                        let Some(dock_for_cancel) = dock_for_cancel.upgrade() else {
                            return;
                        };
                        let Some(cancelled) = active_drag.borrow_mut().take() else {
                            return;
                        };
                        clear_drag_classes(&cancelled, &dock_for_cancel);
                        if cancelled.active {
                            interaction.borrow_mut().cancel_drag();
                        }
                    });
                }

                dock_box.add_controller(drag);
                container.append(&dock_box);
                self.dock_containers.push(DockContainer {
                    container: dock_box,
                    interaction,
                    pinned_apps,
                    active_drag,
                });
            }
            ModuleId::Status => {
                let widgets = self.build_status_widgets();
                let status_box = GtkBox::new(Orientation::Vertical, 2);
                status_box.add_css_class("status-module");
                status_box.set_halign(Align::Center);
                status_box.set_hexpand(false);
                status_box.append(&widgets.microphone);
                status_box.append(&widgets.camera);
                status_box.append(&widgets.screen);
                status_box.append(&widgets.network_btn);
                status_box.append(&widgets.bluetooth_btn);
                status_box.append(&widgets.audio_btn);
                status_box.append(&widgets.battery_btn);
                container.append(&status_box);
                self.status_widgets.push(widgets);
            }
            ModuleId::System => {
                let metrics_box = GtkBox::new(Orientation::Vertical, 1);
                if self.bar_config.ember() {
                    let tx = self.action_tx.clone();
                    metrics_box.connect_map(move |_| {
                        send_ui_action(&tx, UiAction::MetricsVisibilityChanged)
                    });
                    let tx = self.action_tx.clone();
                    metrics_box.connect_unmap(move |_| {
                        send_ui_action(&tx, UiAction::MetricsVisibilityChanged)
                    });
                }
                metrics_box.add_css_class("metrics-box");
                metrics_box.set_halign(Align::Center);
                metrics_box.set_hexpand(false);

                let cpu_tag = build_static_tag_label("CPU", "metrics-tag");
                let cpu_label = build_compact_label(Some("00"), "metrics-label", 2, 3);
                let mem_tag = build_static_tag_label("MEM", "metrics-tag");
                let mem_label = build_compact_label(Some("00"), "metrics-label", 2, 3);

                metrics_box.append(&cpu_tag);
                metrics_box.append(&cpu_label);
                metrics_box.append(&mem_tag);
                metrics_box.append(&mem_label);

                container.append(&metrics_box);
                self.metrics_widgets.push(SystemMetricsWidgets {
                    container: metrics_box,
                    cpu_label,
                    mem_label,
                });
            }
            ModuleId::LidAwake => {
                let img = Image::from_icon_name("computer-symbolic");
                img.set_pixel_size(PILL_ICON_SIZE);

                let button = build_compact_button(&img, &["pill-btn", "lid-awake-btn"]);
                let tx = self.action_tx.clone();
                button.connect_clicked(move |_| {
                    send_ui_action(&tx, UiAction::Service(ServiceCommand::ToggleLidAwake));
                });

                container.append(&button);
                self.lid_awake_buttons.push(button);
            }
            ModuleId::Caffeine => {
                let img = Image::from_icon_name("weather-clear-symbolic");
                img.set_pixel_size(PILL_ICON_SIZE);

                let button = build_compact_button(&img, &["pill-btn", "caffeine-btn"]);
                let tx = self.action_tx.clone();
                button.connect_clicked(move |_| {
                    send_ui_action(&tx, UiAction::Service(ServiceCommand::ToggleCaffeine));
                });

                container.append(&button);
                self.caffeine_buttons.push(button);
            }
            ModuleId::Tray => {
                let tray_box = GtkBox::new(
                    if self.bar_config.ember() {
                        Orientation::Horizontal
                    } else {
                        Orientation::Vertical
                    },
                    2,
                );
                tray_box.add_css_class("tray");
                tray_box.set_halign(Align::Center);
                tray_box.set_hexpand(false);
                container.append(&tray_box);
                self.tray_containers.push(tray_box);
            }
            ModuleId::Notifications => {
                let label = Label::new(None);
                let button = build_compact_button(&label, &["notification-badge"]);
                let tx = self.action_tx.clone();
                let instance = self.instance;
                if self.bar_config.ember() {
                    button.add_css_class("ember-next-page");
                    button.connect_clicked(move |_| {
                        send_ui_action(&tx, UiAction::DockPage(instance, DockPage::Badge))
                    });
                } else {
                    button.connect_clicked(move |_| send_ui_action(&tx, UiAction::History(true)));
                }
                container.append(&button);
                self.badges.push((button, label));
            }
            ModuleId::Agents => {
                let view = crate::agents::BarView::new(
                    &self.action_tx,
                    self.bar_config.ember().then_some(self.instance),
                );
                container.append(&view.button);
                self.agents.push(view);
            }
            ModuleId::Widget(id) => {
                let view = WidgetView::new(self.instance, id, &self.action_tx);
                container.append(&view.button);
                self.custom.push(view);
            }
            ModuleId::Group(_) => {}
        }
    }

    fn build_status_widgets(&self) -> StatusWidgets {
        let network_img = Image::from_icon_name("network-offline-symbolic");
        network_img.set_pixel_size(STATUS_ICON_SIZE);
        let network_btn = build_compact_button(&network_img, &["status-btn", "status-network"]);
        {
            let tx = self.action_tx.clone();
            network_btn.connect_clicked(move |_| {
                send_ui_action(&tx, UiAction::ToggleControlCenter);
            });
        }

        let bluetooth_img = Image::from_icon_name("bluetooth-symbolic");
        bluetooth_img.set_pixel_size(STATUS_ICON_SIZE);
        let bluetooth_label = build_compact_label(None, "status-bluetooth-label", 2, 3);
        bluetooth_label.set_visible(false);
        let bluetooth_inner = GtkBox::new(Orientation::Vertical, 1);
        bluetooth_inner.set_halign(Align::Center);
        bluetooth_inner.set_hexpand(false);
        bluetooth_inner.append(&bluetooth_img);
        bluetooth_inner.append(&bluetooth_label);
        let bluetooth_btn =
            build_compact_button(&bluetooth_inner, &["status-btn", "status-bluetooth"]);
        bluetooth_btn.set_visible(false);
        {
            let tx = self.action_tx.clone();
            bluetooth_btn.connect_clicked(move |_| {
                send_ui_action(&tx, UiAction::ToggleControlCenter);
            });
        }

        let audio_img = Image::from_icon_name("audio-volume-muted-symbolic");
        audio_img.set_pixel_size(STATUS_ICON_SIZE);
        let audio_btn = build_compact_button(&audio_img, &["status-btn", "status-audio"]);
        {
            let tx = self.action_tx.clone();
            audio_btn.connect_clicked(move |_| {
                send_ui_action(&tx, UiAction::ToggleControlCenter);
            });
        }
        {
            let middle_click = GestureClick::new();
            middle_click.set_button(gdk::BUTTON_MIDDLE);
            let tx = self.action_tx.clone();
            middle_click.connect_pressed(move |gesture, _n_press, _x, _y| {
                gesture.set_state(EventSequenceState::Claimed);
                send_ui_action(&tx, UiAction::Service(ServiceCommand::ToggleMute));
            });
            audio_btn.add_controller(middle_click);
        }
        {
            let step = i16::from(self.audio_step_percent.clamp(1, 50));
            let scroll = EventControllerScroll::new(
                EventControllerScrollFlags::VERTICAL | EventControllerScrollFlags::DISCRETE,
            );
            let tx = self.action_tx.clone();
            scroll.connect_scroll(move |_, _dx, dy| {
                if dy < 0.0 {
                    send_ui_action(&tx, UiAction::Service(ServiceCommand::AdjustVolume(step)));
                    glib::Propagation::Stop
                } else if dy > 0.0 {
                    send_ui_action(&tx, UiAction::Service(ServiceCommand::AdjustVolume(-step)));
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
            audio_btn.add_controller(scroll);
        }

        let battery_img = Image::from_icon_name("battery-level-100-symbolic");
        battery_img.set_pixel_size(STATUS_ICON_SIZE);
        let battery_label = build_compact_label(None, "status-battery-label", 2, 3);
        let battery_inner = GtkBox::new(Orientation::Vertical, 1);
        battery_inner.set_halign(Align::Center);
        battery_inner.set_hexpand(false);
        battery_inner.append(&battery_img);
        battery_inner.append(&battery_label);

        let battery_btn = build_compact_button(&battery_inner, &["status-btn", "status-battery"]);
        battery_btn.set_visible(false);
        {
            let tx = self.action_tx.clone();
            battery_btn.connect_clicked(move |_| {
                send_ui_action(&tx, UiAction::ToggleControlCenter);
            });
        }

        let indicator = |icon: &str, class: &str, tooltip: &str| {
            let image = Image::from_icon_name(icon);
            image.set_pixel_size(14);
            image.set_halign(Align::Center);
            image.add_css_class("privacy-indicator");
            image.add_css_class(class);
            image.set_tooltip_text(Some(tooltip));
            image.set_visible(false);
            image
        };
        for (button, name) in [
            (&network_btn, "Network"),
            (&bluetooth_btn, "Bluetooth"),
            (&battery_btn, "Battery"),
            (&audio_btn, "Volume"),
        ] {
            access::label(button, &format!("{name} · Open Control Center"));
        }
        StatusWidgets {
            microphone: indicator(
                "audio-input-microphone-symbolic",
                "privacy-mic",
                "Microphone in use",
            ),
            camera: indicator("camera-web-symbolic", "privacy-camera", "Camera in use"),
            screen: indicator(
                "video-display-symbolic",
                "privacy-screen",
                "Screen capture active",
            ),
            network_btn,
            network_img,
            bluetooth_btn,
            bluetooth_img,
            bluetooth_label,
            audio_btn,
            audio_img,
            battery_btn,
            battery_img,
            battery_label,
        }
    }

    fn apply_clock_to_labels(&self, view: &ClockView) {
        if let Some(ember) = &self.ember {
            ember.clock(view);
            return;
        }
        for clock in &self.clock_widgets {
            access::label(
                &clock.button,
                &format!("Calendar · {}", view.label_vertical.replace('\n', ":")),
            );
            clock.label.set_text(&view.label_vertical);
            clock.button.set_tooltip_text(Some(&view.tooltip));
        }
    }

    fn render_status(&self, view: &StatusIconsView) {
        for status in &self.status_widgets {
            status.microphone.set_visible(view.privacy.microphone);
            status.camera.set_visible(view.privacy.camera);
            status.screen.set_visible(view.privacy.screen);
            status.network_img.set_icon_name(Some(&view.network_icon));
            status
                .network_btn
                .set_tooltip_text(Some(&view.network_tooltip));
            set_css_class_active(&status.network_btn, "disconnected", !view.network_connected);

            match &view.bluetooth_icon {
                Some(icon) => {
                    status.bluetooth_btn.set_visible(true);
                    status.bluetooth_img.set_icon_name(Some(icon));
                    status
                        .bluetooth_btn
                        .set_tooltip_text(view.bluetooth_tooltip.as_deref());
                    set_css_class_active(&status.bluetooth_btn, "muted", !view.bluetooth_powered);
                    set_css_class_active(&status.bluetooth_btn, "active", view.bluetooth_connected);
                    set_css_class_active(
                        &status.bluetooth_btn,
                        "warning",
                        view.bluetooth_battery_warning,
                    );
                    set_css_class_active(
                        &status.bluetooth_btn,
                        "critical",
                        view.bluetooth_battery_critical,
                    );
                    match &view.bluetooth_battery_label {
                        Some(label) => {
                            status.bluetooth_label.set_text(label);
                            status.bluetooth_label.set_visible(true);
                        }
                        None => {
                            status.bluetooth_label.set_text("");
                            status.bluetooth_label.set_visible(false);
                        }
                    }
                }
                None => {
                    status.bluetooth_btn.set_visible(false);
                    status.bluetooth_label.set_text("");
                    status.bluetooth_label.set_visible(false);
                    set_css_class_active(&status.bluetooth_btn, "warning", false);
                    set_css_class_active(&status.bluetooth_btn, "critical", false);
                }
            }

            status.audio_img.set_icon_name(Some(&view.audio_icon));
            status.audio_btn.set_tooltip_text(Some(&view.audio_tooltip));
            set_css_class_active(&status.audio_btn, "muted", view.audio_muted);

            match (&view.battery_icon, &view.battery_label) {
                (Some(icon), Some(label)) => {
                    status.battery_btn.set_visible(true);
                    status.battery_img.set_icon_name(Some(icon));
                    status.battery_label.set_text(label);
                    status
                        .battery_btn
                        .set_tooltip_text(view.battery_tooltip.as_deref());
                    set_css_class_active(&status.battery_btn, "charging", view.battery_charging);
                    set_css_class_active(&status.battery_btn, "warning", view.battery_warning);
                    set_css_class_active(&status.battery_btn, "critical", view.battery_critical);
                }
                _ => {
                    status.battery_btn.set_visible(false);
                }
            }
        }

        let lid_tooltip = if view.lid_awake_active {
            "Lid-Awake: ON (click to allow lid suspend)"
        } else {
            "Lid-Awake: OFF (click to stay awake on lid close)"
        };
        for btn in &self.lid_awake_buttons {
            set_css_class_active(btn, "pill-active", view.lid_awake_active);
            access::label(btn, "Lid Awake");
            access::pressed(btn, view.lid_awake_active);
            btn.set_tooltip_text(Some(lid_tooltip));
        }

        let caffeine_tooltip = if view.caffeine_active {
            "Caffeine: ON (click to allow idle sleep)"
        } else {
            "Caffeine: OFF (click to keep screen awake)"
        };
        for btn in &self.caffeine_buttons {
            set_css_class_active(btn, "pill-active", view.caffeine_active);
            access::label(btn, "Caffeine");
            access::pressed(btn, view.caffeine_active);
            btn.set_tooltip_text(Some(caffeine_tooltip));
        }
    }

    fn render_metrics(&self, view: &SystemMetricsView) {
        for widget in &self.metrics_widgets {
            widget.cpu_label.set_text(&view.cpu_label);
            widget.mem_label.set_text(&view.mem_label);
            widget.container.set_tooltip_text(Some(&view.tooltip));
        }
    }

    fn render_tray(&self, items: &[TrayItemView]) {
        if self.tray_containers.is_empty() {
            return;
        }
        let icon_theme = IconTheme::for_display(&WidgetExt::display(&self.window));
        for tray_box in &self.tray_containers {
            clear_box(tray_box);
            for item in items {
                let image = build_tray_image(item, &icon_theme);
                let button = build_compact_button(&image, &["tray-btn"]);
                // Always apply plain text; SNI tooltips may contain raw HTML/Pango tokens.
                access::label(
                    &button,
                    if item.tooltip.is_empty() {
                        "Tray item"
                    } else {
                        &item.tooltip
                    },
                );
                button.set_tooltip_text(Some(&item.tooltip));

                let tx_left = self.action_tx.clone();
                let item_id_left = item.id.clone();
                let has_menu = item.has_menu;
                let item_is_menu = item.item_is_menu;
                button.connect_clicked(move |btn| {
                    if item_is_menu && has_menu {
                        send_ui_action(
                            &tx_left,
                            UiAction::OpenTrayMenu {
                                item_id: item_id_left.clone(),
                                anchor_widget: btn.clone().upcast::<gtk4::Widget>(),
                            },
                        );
                    } else {
                        send_ui_action(
                            &tx_left,
                            UiAction::Service(ServiceCommand::TrayActivate {
                                item_id: item_id_left.clone(),
                                x: 0,
                                y: 0,
                            }),
                        );
                    }
                });

                let right_click = GestureClick::new();
                right_click.set_button(gdk::BUTTON_SECONDARY);
                if has_menu {
                    if item_is_menu {
                        button.add_css_class("opens-menu");
                    }
                    let (tx, id) = (self.action_tx.clone(), item.id.clone());
                    keyboard::context_menu(&button, move |anchor_widget| {
                        send_ui_action(
                            &tx,
                            UiAction::OpenTrayMenu {
                                item_id: id.clone(),
                                anchor_widget,
                            },
                        );
                    });
                }
                let tx_right = self.action_tx.clone();
                let item_id_right = item.id.clone();
                right_click.connect_pressed(move |gesture, _n_press, _x, _y| {
                    gesture.set_state(EventSequenceState::Claimed);
                    if has_menu {
                        if let Some(anchor_widget) = gesture.widget() {
                            send_ui_action(
                                &tx_right,
                                UiAction::OpenTrayMenu {
                                    item_id: item_id_right.clone(),
                                    anchor_widget,
                                },
                            );
                        }
                    } else {
                        tracing::debug!(
                            item_id = %item_id_right,
                            "ignoring right-click on tray item without DBusMenu path"
                        );
                    }
                });
                button.add_controller(right_click);

                tray_box.append(&button);
            }
        }
    }

    fn render_workspaces(&self, workspaces: &[WorkspaceView]) {
        // Preserve GTK's hover and transition state, but never a stale click target.
        let reuse = self
            .last_workspaces
            .as_deref()
            .is_some_and(|last| same_workspace_buttons(last, workspaces));
        for ws_box in &self.workspace_containers {
            if reuse {
                let mut child = ws_box.first_child();
                for ws in workspaces {
                    let Some(button) = child else { break };
                    update_workspace(&button, ws);
                    if button.state_flags().contains(gtk4::StateFlags::PRELIGHT) {
                        button.trigger_tooltip_query();
                    }
                    child = button.next_sibling();
                }
                continue;
            }
            clear_box(ws_box);
            for ws in workspaces {
                let short: String = ws.label.chars().take(2).collect();
                let button = Button::new();
                button.set_child(Some(&Label::new(Some(&short))));
                button.set_has_frame(false);
                button.set_focusable(false);
                button.add_css_class("workspace");
                if let Some(label) = button.child().and_downcast::<Label>() {
                    label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
                    label.set_max_width_chars(2);
                }
                if ws.unique_name {
                    crate::launcher::colors::apply(
                        &button,
                        self.project_colors.get(&ws.name).copied(),
                    );
                }
                update_workspace(&button, ws);
                let previews = self.workspace_icons.clone();
                let id = ws.id.clone();
                button.connect_query_tooltip(move |button, _, _, _, tooltip| {
                    let icons = previews.borrow();
                    let Some(names) = icons.get(&id).filter(|names| !names.is_empty()) else {
                        return false;
                    };
                    let theme = IconTheme::for_display(&button.display());
                    let row = GtkBox::new(Orientation::Horizontal, 6);
                    for name in names.iter().filter(|name| theme.has_icon(name)) {
                        let icon = Image::from_icon_name(name);
                        icon.set_pixel_size(20);
                        row.append(&icon);
                    }
                    if row.first_child().is_none() {
                        return false;
                    }
                    row.prepend(&Label::new(button.tooltip_text().as_deref()));
                    tooltip.set_custom(Some(&row));
                    true
                });

                let tx = self.action_tx.clone();
                let workspace_index = ws.index;
                let output = (!ws.output.is_empty()).then(|| ws.output.clone());
                button.connect_clicked(move |_| {
                    send_ui_action(
                        &tx,
                        UiAction::Umbriel(UmbrielAction::WorkspaceSwitch {
                            workspace: workspace_index,
                            output: output.clone(),
                        }),
                    );
                });

                ws_box.append(&button);
            }
        }
    }

    fn render_dock(&mut self, entries: &[DockEntry]) {
        // CSS can interpolate the activity stripe only on existing buttons.
        if self
            .last_dock
            .as_deref()
            .is_some_and(|last| dock_focus_only(last, entries))
        {
            for dock in &self.dock_containers {
                let mut child = dock.container.first_child();
                for entry in entries {
                    let Some(button) = child else { break };
                    set_css_class_active(&button, "focused", entry.focused);
                    child = button.next_sibling();
                }
            }
            return;
        }
        let icon_size = if self.bar_config.ember() {
            28
        } else {
            clamp_dock_icon_size(self.dock_config.icon_size)
        };
        let icon_theme = IconTheme::for_display(&WidgetExt::display(&self.window));
        let pinned_ids: Vec<String> = entries
            .iter()
            .filter(|entry| entry.pinned)
            .map(|entry| entry.app_id.clone())
            .collect();
        let Self {
            dock_containers,
            icon_cache,
            action_tx,
            ..
        } = self;

        for dock in dock_containers.iter() {
            cancel_active_drag_on_rebuild(&dock.active_drag, &dock.interaction, &dock.container);
            *dock.pinned_apps.borrow_mut() = pinned_ids.clone();
            clear_box(&dock.container);
            for entry in entries {
                let image = build_dock_image(&entry.icon, icon_size, &icon_theme, icon_cache);

                let button = Button::new();
                if let Some(badge_text) = dock_window_badge_text(entry.window_count()) {
                    let overlay = Overlay::new();
                    overlay.set_child(Some(&image));
                    let badge = Label::new(Some(&badge_text));
                    badge.add_css_class("dock-count-badge");
                    badge.set_halign(Align::End);
                    badge.set_valign(Align::End);
                    badge.set_can_target(false);
                    overlay.add_overlay(&badge);
                    overlay.set_measure_overlay(&badge, false);
                    button.set_child(Some(&overlay));
                } else {
                    button.set_child(Some(&image));
                }
                button.set_has_frame(false);
                button.set_focusable(false);
                let tooltip = dock_entry_tooltip(entry);
                access::label(&button, &tooltip);
                button.set_tooltip_text(Some(&tooltip));
                self.previews.bind_hover(&button, entry);
                button.add_css_class("dock-item");
                if entry.running {
                    button.add_css_class("running");
                }
                if entry.has_multiple_windows() {
                    button.add_css_class("multi-window");
                }
                if entry.focused {
                    button.add_css_class("focused");
                }
                if entry.pinned {
                    button.add_css_class("pinned");
                }
                if entry.pinned && !entry.running && !entry.has_desktop_entry {
                    button.add_css_class("missing-desktop");
                }

                let tx = action_tx.clone();
                let interaction_for_click = Rc::clone(&dock.interaction);
                let primary_click = resolve_dock_primary_click(entry);
                button.connect_clicked(move |btn| {
                    if !interaction_for_click.borrow_mut().allow_launch_click() {
                        return;
                    }
                    match &primary_click {
                        DockPrimaryClick::FocusWindow { window_id } => {
                            send_ui_action(
                                &tx,
                                UiAction::Dock(DockAction::FocusWindow {
                                    window_id: window_id.clone(),
                                }),
                            );
                        }
                        DockPrimaryClick::OpenWindowPicker { app_id } => {
                            send_ui_action(
                                &tx,
                                UiAction::OpenDockWindowPicker {
                                    app_id: app_id.clone(),
                                    anchor_widget: btn.clone().upcast::<gtk4::Widget>(),
                                },
                            );
                        }
                        DockPrimaryClick::Launch { command } => {
                            send_ui_action(
                                &tx,
                                UiAction::Umbriel(UmbrielAction::Spawn {
                                    command: command.clone(),
                                }),
                            );
                        }
                        DockPrimaryClick::Unavailable { app_id } => {
                            tracing::warn!(
                                app_id = %app_id,
                                "cannot spawn pinned dock app: no Exec command resolved"
                            );
                        }
                    }
                });

                let right_click = GestureClick::new();
                right_click.set_button(gdk::BUTTON_SECONDARY);
                let (context_tx, context_id) = (action_tx.clone(), entry.app_id.clone());
                keyboard::context_menu(&button, move |anchor_widget| {
                    send_ui_action(
                        &context_tx,
                        UiAction::OpenDockMenu {
                            app_id: context_id.clone(),
                            anchor_widget,
                        },
                    );
                });
                let tx_right = action_tx.clone();
                let app_id_right = entry.app_id.clone();
                let interaction_for_menu = Rc::clone(&dock.interaction);
                let active_drag_for_menu = Rc::clone(&dock.active_drag);
                let container_for_menu = dock.container.downgrade();
                right_click.connect_pressed(move |gesture, _n_press, _x, _y| {
                    gesture.set_state(EventSequenceState::Claimed);
                    if let Some(container) = container_for_menu.upgrade() {
                        clear_active_drag(&active_drag_for_menu, &container);
                    }
                    interaction_for_menu.borrow_mut().note_context_menu_opened();
                    if let Some(anchor_widget) = gesture.widget() {
                        send_ui_action(
                            &tx_right,
                            UiAction::OpenDockMenu {
                                app_id: app_id_right.clone(),
                                anchor_widget,
                            },
                        );
                    }
                });
                button.add_controller(right_click);

                dock.container.append(&button);
            }
        }
    }
}

fn remember_services(
    last: &mut Option<ServicesState>,
    state: &ServicesState,
    projections_changed: bool,
) {
    match last {
        // The badge changes independently. Keep its snapshot current without copying tray pixmaps.
        Some(cached) if !projections_changed => {
            cached.notifications.clone_from(&state.notifications)
        }
        _ => *last = Some(state.clone()),
    }
}

fn build_compact_button(child: &impl IsA<gtk4::Widget>, classes: &[&str]) -> Button {
    let button = Button::new();
    button.set_child(Some(child));
    button.set_has_frame(false);
    button.set_focusable(false);
    button.set_halign(Align::Center);
    button.set_hexpand(false);
    for class in classes {
        button.add_css_class(class);
    }
    button
}

fn build_recording_indicator(tx: &async_channel::Sender<UiAction>) -> (Button, Label) {
    let image = Image::from_icon_name("media-record-symbolic");
    image.set_pixel_size(STATUS_ICON_SIZE);
    let label = build_compact_label(None, "recording-label", 3, 4);
    let inner = GtkBox::new(Orientation::Vertical, 1);
    inner.append(&image);
    inner.append(&label);
    let button = build_compact_button(&inner, &["recording-indicator"]);
    button.set_visible(false);
    let tx = tx.clone();
    button.connect_clicked(move |_| send_ui_action(&tx, UiAction::StopRecording));
    (button, label)
}

fn build_static_tag_label(text: &str, css_class: &str) -> Label {
    let label = Label::new(Some(text));
    label.add_css_class(css_class);
    label.set_halign(Align::Center);
    label.set_hexpand(false);
    label.set_justify(Justification::Center);
    label
}

fn build_compact_label(
    initial: Option<&str>,
    css_class: &str,
    width_chars: i32,
    max_width_chars: i32,
) -> Label {
    let label = Label::new(initial);
    label.add_css_class(css_class);
    label.set_halign(Align::Center);
    label.set_hexpand(false);
    label.set_justify(Justification::Center);
    label.set_width_chars(width_chars);
    label.set_max_width_chars(max_width_chars);
    label.set_ellipsize(pango::EllipsizeMode::End);
    label
}

fn group_chevron_icon(expanded: bool, section: BarSection) -> &'static str {
    match (section, expanded) {
        (BarSection::End, true) | (BarSection::Start | BarSection::Center, false) => {
            "pan-down-symbolic"
        }
        (BarSection::End, false) | (BarSection::Start | BarSection::Center, true) => {
            "pan-up-symbolic"
        }
    }
}

fn group_toggle_tooltip(group_id: &str, expanded: bool) -> String {
    if expanded {
        format!("Collapse {group_id}")
    } else {
        format!("Expand {group_id}")
    }
}

fn set_css_class_active(widget: &impl IsA<gtk4::Widget>, class: &str, active: bool) {
    if active {
        widget.add_css_class(class);
    } else {
        widget.remove_css_class(class);
    }
}

fn tray_pixmap_to_texture(pixmap: &TrayPixmap) -> Option<gdk::Texture> {
    if !is_valid_tray_pixmap(pixmap) {
        return None;
    }
    let width = i32::try_from(pixmap.width).ok()?;
    let height = i32::try_from(pixmap.height).ok()?;
    let stride = usize::try_from(pixmap.width).ok()?.checked_mul(4)?;
    let bytes = glib::Bytes::from(&pixmap.rgba);
    let texture =
        gdk::MemoryTexture::new(width, height, gdk::MemoryFormat::R8g8b8a8, &bytes, stride);
    Some(texture.upcast::<gdk::Texture>())
}

fn build_tray_image(item: &TrayItemView, icon_theme: &IconTheme) -> Image {
    let image = if let Some(texture) = item.pixmap.as_ref().and_then(tray_pixmap_to_texture) {
        Image::from_paintable(Some(&texture))
    } else {
        Image::from_icon_name(tray_icon_name(item, |name| icon_theme.has_icon(name)))
    };
    image.set_pixel_size(TRAY_ICON_SIZE);
    image
}

// SNI clients are untrusted: never open their paths or extend the GTK theme search path.
fn tray_icon_name(item: &TrayItemView, has_icon: impl FnOnce(&str) -> bool) -> &str {
    let name = item.icon_name.as_str();
    if (1..=255).contains(&name.len())
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'))
        && has_icon(name)
    {
        name
    } else {
        FALLBACK_ICON_NAME
    }
}

fn workspace_preview_icons(apps: &[String], desktop_index: &DesktopIndex) -> Vec<String> {
    // At most six candidate IDs. Preserve window order across WM class aliases.
    let mut names = Vec::new();
    for name in apps
        .iter()
        .filter_map(|app| desktop_index.find_entry(app)?.icon.as_deref())
        .map(str::trim)
    {
        if !name.is_empty() && !name.contains('/') && !names.iter().any(|n| n == name) {
            names.push(name.to_owned());
        }
    }
    names
}

fn same_workspace_buttons(old: &[WorkspaceView], new: &[WorkspaceView]) -> bool {
    old.len() == new.len()
        && old.iter().zip(new).all(|(a, b)| {
            a.id == b.id
                && a.output == b.output
                && a.index == b.index
                && a.label == b.label
                && a.name == b.name
                && a.unique_name == b.unique_name
        })
}

fn update_workspace(button: &impl IsA<gtk4::Widget>, ws: &WorkspaceView) {
    let suffix = if ws.window_count == 1 { "" } else { "s" };
    access::label(
        button,
        &format!(
            "Workspace {} · {} window{suffix}{}{}",
            ws.label,
            ws.window_count,
            if ws.active { " · active" } else { "" },
            if ws.urgent { " · urgent" } else { "" }
        ),
    );
    set_css_class_active(button, "active", ws.active);
    set_css_class_active(button, "focused", ws.focused);
    set_css_class_active(button, "occupied", ws.occupied);
    set_css_class_active(button, "urgent", ws.urgent);
    button.set_tooltip_text(Some(&format!(
        "Workspace {} ({} window{suffix})",
        ws.label, ws.window_count
    )));
}

fn dock_focus_only(old: &[DockEntry], new: &[DockEntry]) -> bool {
    old.len() == new.len()
        && old.iter().zip(new).all(|(a, b)| {
            a.app_id == b.app_id
                && a.display_name == b.display_name
                && a.icon == b.icon
                && a.pinned == b.pinned
                && a.running == b.running
                && a.has_desktop_entry == b.has_desktop_entry
                && a.windows.len() == b.windows.len()
                && a.windows.iter().zip(&b.windows).all(|(x, y)| x.id == y.id)
                && a.launch_command == b.launch_command
        })
}

fn drop_indicator_button(
    buttons: &[Button],
    indicator: DropIndicator,
) -> Option<(Button, &'static str)> {
    match indicator {
        DropIndicator::Before(idx) => buttons.get(idx).cloned().map(|btn| (btn, "drop-before")),
        DropIndicator::After(idx) => buttons.get(idx).cloned().map(|btn| (btn, "drop-after")),
    }
}

fn clear_drop_indicator(buttons: &[Button], indicator: Option<DropIndicator>) {
    if let Some((btn, class)) = indicator.and_then(|ind| drop_indicator_button(buttons, ind)) {
        btn.remove_css_class(class);
    }
}

fn clear_drag_classes(drag: &ActiveDockDrag, dock_box: &GtkBox) {
    dock_box.remove_css_class("dock-dragging");
    if let Some(btn) = drag.buttons.get(drag.from_idx) {
        btn.remove_css_class("dragging");
    }
    clear_drop_indicator(&drag.buttons, drag.indicator);
}

fn clear_active_drag(active_drag: &RefCell<Option<ActiveDockDrag>>, dock_box: &GtkBox) {
    if let Some(drag) = active_drag.borrow_mut().take() {
        clear_drag_classes(&drag, dock_box);
    }
}

fn cancel_active_drag_on_rebuild(
    active_drag: &RefCell<Option<ActiveDockDrag>>,
    interaction: &Rc<RefCell<DockInteractionGuard>>,
    dock_box: &GtkBox,
) {
    if let Some(drag) = active_drag.borrow_mut().take() {
        clear_drag_classes(&drag, dock_box);
        if drag.active {
            interaction.borrow_mut().cancel_drag();
        }
    }
}

fn build_dock_image(
    spec: &IconSpec,
    icon_size: i32,
    icon_theme: &IconTheme,
    icon_cache: &mut DockIconCache<gdk::Texture>,
) -> Image {
    let image = match icon_cache.resolve(spec, |name| icon_theme.has_icon(name), load_dock_texture)
    {
        ResolvedIcon::Named(name) => Image::from_icon_name(&name),
        ResolvedIcon::Texture(texture) => Image::from_paintable(Some(&texture)),
    };
    image.set_pixel_size(icon_size);
    image
}

fn clear_box(container: &GtkBox) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

fn send_ui_action(tx: &async_channel::Sender<UiAction>, action: UiAction) {
    if let Err(err) = tx.try_send(action) {
        tracing::warn!(error = %err, "failed to queue UI action from bar widget");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_privacy_blocks_lookup_until_presentation_ends() {
        let gate = ClockPrivacy::default();
        let event = || Some(String::from("Test appointment"));
        assert_eq!(gate.event(event), event());
        assert!(gate.set_presenting(true));
        assert!(!gate.set_presenting(true));
        assert_eq!(gate.event(|| panic!("read private agenda")), None);
        assert!(gate.set_presenting(false));
        assert_eq!(gate.event(event), event());
        assert_eq!(gate.event(|| None), None);
    }

    #[test]
    fn workspace_preview_icons_merge_aliases_and_follow_a_rescan() {
        let dir = tempfile::tempdir().expect("tempdir");
        let write = |id: &str, icon: &str| {
            let data = format!(
                "[Desktop Entry]\nType=Application\nName={id}\nIcon={icon}\nStartupWMClass={id}-wm\n"
            );
            std::fs::write(dir.path().join(format!("{id}.desktop")), data)
                .expect("write desktop entry");
        };
        let preview = || {
            let index = DesktopIndex::scan_dirs(&[dir.path().to_owned()]);
            let apps =
                ["edit", "edit-wm", "web", "edit.desktop", "alias", "file"].map(String::from);
            workspace_preview_icons(&apps, &index)
        };
        write("edit", "editor");
        write("web", "browser");
        write("alias", "editor");
        write("file", "/tmp/private.png");
        assert_eq!(preview(), ["editor", "browser"]);
        write("edit", "new-editor");
        assert_eq!(preview(), ["new-editor", "browser", "editor"]);
    }

    #[test]
    fn workspace_updates_preserve_buttons_only_for_the_same_labels_and_targets() {
        let ws = WorkspaceView {
            id: "ws-1".into(),
            index: 1,
            name: "One".into(),
            unique_name: true,
            label: "One".into(),
            output: "DP-1".into(),
            active: false,
            focused: false,
            occupied: false,
            urgent: true,
            window_count: 0,
            preview_apps: Vec::new(),
        };
        let old = std::slice::from_ref(&ws);
        let next = WorkspaceView {
            active: true,
            focused: true,
            occupied: true,
            urgent: false,
            window_count: 2,
            ..ws.clone()
        };
        assert!(same_workspace_buttons(old, &[next]));
        assert!(!same_workspace_buttons(
            old,
            &[WorkspaceView {
                unique_name: false,
                ..ws.clone()
            }]
        ));
        assert!(!same_workspace_buttons(old, &[]));
        for changed in [
            WorkspaceView {
                id: "ws-2".into(),
                ..ws.clone()
            },
            WorkspaceView {
                index: 2,
                ..ws.clone()
            },
            WorkspaceView {
                output: "DP-2".into(),
                ..ws.clone()
            },
            WorkspaceView {
                label: "A".into(),
                ..ws.clone()
            },
        ] {
            assert!(!same_workspace_buttons(old, &[changed]));
        }
    }

    #[test]
    fn focus_transitions_reuse_only_unchanged_dock_targets() {
        let mut app = DockEntry {
            app_id: "foot".into(),
            display_name: "Terminal".into(),
            icon: IconSpec::Named("foot".into()),
            pinned: true,
            running: true,
            focused: false,
            has_desktop_entry: true,
            window_ids: vec!["2".into()],
            windows: vec![crate::model::DockWindow {
                id: "2".into(),
                title: "Terminal".into(),
                workspace_label: Some("1".into()),
                focused: false,
                urgent: false,
                minimized: false,
            }],
            launch_command: None,
        };
        let old = [app.clone()];
        app.focused = true;
        assert!(dock_focus_only(&old, std::slice::from_ref(&app)));
        app.window_ids[0] = "7".into();
        app.windows[0].id = "7".into();
        assert!(!dock_focus_only(&old, &[app]));
        assert!(!dock_focus_only(&old, &[]));
    }

    #[test]
    fn one_toggle_per_group_across_all_sections() {
        let group = ModuleId::Group("metrics".into());
        let bar = BarConfig {
            start: vec![group.clone(), group.clone()],
            center: vec![group.clone(), ModuleId::Clock],
            end: vec![group, ModuleId::Clock],
            groups: vec![GroupConfig {
                id: "metrics".into(),
                modules: vec![ModuleId::System],
                collapsed: true,
            }],
            ..Default::default()
        };
        let [start, center, end] = resolve_bar_sections(&bar);
        assert!(matches!(start.as_slice(), [SectionEntry::Group { .. }]));
        assert_eq!(center, [SectionEntry::Leaf(ModuleId::Clock)]);
        assert_eq!(end, center);
    }

    #[test]
    fn rebuild_uses_latest_badge_when_only_unread_or_dnd_changes() {
        let mut state = ServicesState::default();
        std::sync::Arc::make_mut(&mut state.notifications).available = true;
        let mut last = None;
        remember_services(&mut last, &state, true);

        let badges = [(3, false), (3, true), (0, true), (0, false)].map(|(unread, dnd)| {
            let snapshot = std::sync::Arc::make_mut(&mut state.notifications);
            snapshot.unread = unread;
            snapshot.dnd = dnd;
            remember_services(&mut last, &state, false);
            let restored = &last.as_ref().expect("cached snapshot").notifications;
            crate::notifications::badge(restored).expect("available notification service")
        });
        assert_eq!(badges, ["3", "–", "–", "0"]);
    }

    fn tray_item(name: &str) -> TrayItemView {
        TrayItemView {
            id: "test".into(),
            tooltip: String::new(),
            pixmap: None,
            icon_name: name.into(),
            icon_theme_path: None,
            has_menu: false,
            item_is_menu: false,
        }
    }

    #[test]
    fn tray_rejects_non_names_before_theme_lookup() {
        for name in [
            "/dev/zero",
            "../icon",
            "dir/icon",
            r"dir\icon",
            "file:icon",
            "",
            ".",
            "..",
            "bad\0name",
            &"a".repeat(256),
        ] {
            assert_eq!(
                tray_icon_name(&tray_item(name), |_| panic!("theme lookup for {name:?}")),
                FALLBACK_ICON_NAME,
            );
        }
    }

    #[test]
    fn tray_uses_only_the_active_theme_even_if_client_supplies_a_matching_file() {
        let dir = tempfile::tempdir().expect("test icon directory");
        let name = "org.example.App_2-symbolic";
        std::fs::write(dir.path().join(format!("{name}.svg")), b"test").expect("write test icon");
        let mut item = tray_item(name);
        item.icon_theme_path = Some(dir.path().to_string_lossy().into_owned());
        assert_eq!(tray_icon_name(&item, |n| n == name), name);
        assert_eq!(tray_icon_name(&item, |_| false), FALLBACK_ICON_NAME);
    }
}
