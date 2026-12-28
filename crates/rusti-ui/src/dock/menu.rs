//! Dock context menu and multi-window picker models and GTK4 layer-shell popover host.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;

use gtk4::prelude::*;
use gtk4::{
    Align, Box as GtkBox, Button, Image, Label, Orientation, PolicyType, Popover, PositionType,
    ScrolledWindow, Separator, gdk, glib, pango,
};

use super::previews::Previews;
use crate::bar::UiAction;
use crate::dock::{
    DockAction, DockPickerRefresh, DockPickerToggleGuard, DockWindowPickerItem,
    DockWindowPickerModel, picker_rows_reusable, reconcile_open_context_menu,
    reconcile_open_window_picker,
};
use crate::model::DockEntry;

const DOCK_MENU_MIN_WIDTH_PX: i32 = 188;
const DOCK_WINDOW_PICKER_MIN_WIDTH_PX: i32 = 224;
const DOCK_WINDOW_PICKER_MAX_SCROLL_HEIGHT_PX: i32 = 320;
const MAX_UNSCROLLED_PICKER_ROWS: usize = 8;
const DOCK_MENU_ICON_SIZE: i32 = 14;
const MISSING_DESKTOP_TEXT: &str = "Desktop entry not found";

/// Single clickable item inside a dock application context menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockMenuItem {
    pub label: String,
    pub icon_name: &'static str,
    pub enabled: bool,
    pub tooltip: Option<String>,
    pub action: DockAction,
}

/// Pure headless view-model for a dock application's right-click context menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockMenuModel {
    pub title: String,
    pub subtitle: Option<String>,
    pub primary_items: Vec<DockMenuItem>,
    pub pin_item: DockMenuItem,
    pub reset_item: Option<DockMenuItem>,
}

/// Builds the context menu model for `entry`.
///
/// - Unpinned apps with a launchable desktop entry offer **Pin to dock**.
/// - Unpinned apps without a desktop entry disable **Pin to dock** with an explanation.
/// - Pinned apps always offer **Unpin from dock** (even if the desktop entry is missing),
///   and offer **Move up** / **Move down** when multiple pinned apps exist.
/// - When `can_reset_pins` is true, offers **Reset pinned apps** to restore `config.toml`.
#[must_use]
pub fn build_dock_menu_model(
    entry: &DockEntry,
    pinned_position: Option<(usize, usize)>,
    can_reset_pins: bool,
) -> DockMenuModel {
    let subtitle = (!entry.has_desktop_entry).then(|| MISSING_DESKTOP_TEXT.to_owned());
    let mut primary_items = Vec::new();

    if entry.pinned
        && let Some((index, total)) = pinned_position
        && total > 1
    {
        primary_items.push(DockMenuItem {
            label: "Move up".to_owned(),
            icon_name: "go-up-symbolic",
            enabled: index > 0,
            tooltip: None,
            action: DockAction::ShiftPinned {
                app_id: entry.app_id.clone(),
                delta: -1,
            },
        });
        primary_items.push(DockMenuItem {
            label: "Move down".to_owned(),
            icon_name: "go-down-symbolic",
            enabled: index + 1 < total,
            tooltip: None,
            action: DockAction::ShiftPinned {
                app_id: entry.app_id.clone(),
                delta: 1,
            },
        });
    }

    let pin_item = if entry.pinned {
        DockMenuItem {
            label: "Unpin from dock".to_owned(),
            icon_name: "list-remove-symbolic",
            enabled: true,
            tooltip: None,
            action: DockAction::Unpin {
                app_id: entry.app_id.clone(),
            },
        }
    } else {
        DockMenuItem {
            label: "Pin to dock".to_owned(),
            icon_name: "view-pin-symbolic",
            enabled: entry.has_desktop_entry,
            tooltip: (!entry.has_desktop_entry).then(|| MISSING_DESKTOP_TEXT.to_owned()),
            action: DockAction::Pin {
                app_id: entry.app_id.clone(),
            },
        }
    };

    let reset_item = can_reset_pins.then(|| DockMenuItem {
        label: "Reset pinned apps".to_owned(),
        icon_name: "view-refresh-symbolic",
        enabled: true,
        tooltip: Some("Restore pinned applications from config.toml".to_owned()),
        action: DockAction::ResetPinned,
    });

    DockMenuModel {
        title: entry.display_name.clone(),
        subtitle,
        primary_items,
        pin_item,
        reset_item,
    }
}

#[derive(Clone)]
struct WindowPickerRowWidgets {
    button: Button,
    title: Label,
    meta: Label,
}

#[derive(Clone)]
struct WindowPickerWidgets {
    content_box: GtkBox,
    title_label: Label,
    subtitle_label: Label,
    rows: Vec<WindowPickerRowWidgets>,
}

enum ActiveDockMenuKind {
    ContextMenu {
        app_id: String,
    },
    WindowPicker {
        app_id: String,
        widgets: WindowPickerWidgets,
        explicit_close: Rc<Cell<bool>>,
        last_model: DockWindowPickerModel,
    },
}

struct ActiveDockMenu {
    popover: Popover,
    kind: ActiveDockMenuKind,
}

#[derive(Default)]
struct DockMenuHostState {
    active_menu: Option<ActiveDockMenu>,
    toggle_guard: DockPickerToggleGuard,
}

/// Manages a single active dock context menu or window picker [`Popover`] parented to a
/// bar's stable root container so live dock button rebuilds never detach an open menu.
#[derive(Clone)]
pub struct DockMenuHost {
    pub(crate) previews: Rc<Previews>,
    state: Rc<RefCell<DockMenuHostState>>,
}

impl Default for DockMenuHost {
    fn default() -> Self {
        Self::new()
    }
}

impl DockMenuHost {
    /// Creates an empty [`DockMenuHost`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            previews: Rc::default(),
            state: Rc::new(RefCell::new(DockMenuHostState::default())),
        }
    }

    /// Returns `true` when any dock context menu or window picker popover is currently open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.state.borrow().active_menu.is_some()
    }

    /// Returns `true` when clicking `app_id`'s dock icon should toggle its window picker
    /// closed (either because the picker is still open, or because Wayland autohide
    /// dismissed it just before button release).
    #[must_use]
    pub fn should_toggle_closed_for(&self, app_id: &str) -> bool {
        let mut state = self.state.borrow_mut();
        let currently_open = state
            .active_menu
            .as_ref()
            .is_some_and(|active| match &active.kind {
                ActiveDockMenuKind::WindowPicker {
                    app_id: open_id, ..
                } => open_id.eq_ignore_ascii_case(app_id) && active.popover.is_visible(),
                ActiveDockMenuKind::ContextMenu { .. } => false,
            });
        if currently_open {
            state.toggle_guard.clear();
            return true;
        }
        state
            .toggle_guard
            .should_suppress_reopen(app_id, Instant::now())
    }

    /// Closes and unparents any active dock popover safely.
    pub fn close(&self) {
        let taken = {
            let mut state = self.state.borrow_mut();
            state.toggle_guard.clear();
            state.active_menu.take()
        };
        if let Some(active) = taken {
            active.popover.popdown();
            if active.popover.parent().is_some() {
                active.popover.unparent();
            }
        }
    }

    /// Reconciles any open dock window picker or context menu with the latest dock entries.
    ///
    /// - When an open window picker has the same live window IDs, updates labels and
    ///   focus/urgent classes in place without dropping clicks or resetting scroll position.
    /// - When windows open, close, or reorder while the picker is open, rebuilds rows in place.
    /// - When all windows for that app close, closes the picker immediately.
    /// - When an unpinned app closes while its context menu is open, closes the menu.
    pub fn sync_entries(&self, entries: &[DockEntry], action_tx: &async_channel::Sender<UiAction>) {
        enum SyncPlan {
            Noop,
            Close,
            UpdateInPlace {
                widgets: WindowPickerWidgets,
                model: DockWindowPickerModel,
            },
            Rebuild {
                popover: Popover,
                content_box: GtkBox,
                explicit_close: Rc<Cell<bool>>,
                model: DockWindowPickerModel,
            },
        }

        let plan = {
            let mut state = self.state.borrow_mut();
            let Some(active) = state.active_menu.as_mut() else {
                return;
            };
            match &mut active.kind {
                ActiveDockMenuKind::ContextMenu { app_id } => {
                    if reconcile_open_context_menu(app_id, entries) {
                        SyncPlan::Noop
                    } else {
                        SyncPlan::Close
                    }
                }
                ActiveDockMenuKind::WindowPicker {
                    app_id,
                    widgets,
                    explicit_close,
                    last_model,
                } => match reconcile_open_window_picker(app_id, entries) {
                    DockPickerRefresh::Close => SyncPlan::Close,
                    DockPickerRefresh::Update(next_model) => {
                        if *last_model == next_model {
                            SyncPlan::Noop
                        } else if picker_rows_reusable(last_model, &next_model) {
                            *last_model = next_model.clone();
                            SyncPlan::UpdateInPlace {
                                widgets: widgets.clone(),
                                model: next_model,
                            }
                        } else {
                            *last_model = next_model.clone();
                            SyncPlan::Rebuild {
                                popover: active.popover.clone(),
                                content_box: widgets.content_box.clone(),
                                explicit_close: Rc::clone(explicit_close),
                                model: next_model,
                            }
                        }
                    }
                },
            }
        };

        match plan {
            SyncPlan::Noop => {}
            SyncPlan::Close => self.close(),
            SyncPlan::UpdateInPlace { widgets, model } => {
                update_window_picker_in_place(&widgets, &model);
            }
            SyncPlan::Rebuild {
                popover,
                content_box,
                explicit_close,
                model,
            } => {
                // A keyboard selection is tied to this exact list of window
                // IDs. Dismiss it rather than selecting a different window.
                if !popover.is_autohide() {
                    self.close();
                    return;
                }
                clear_box(&content_box);
                let rebuilt = populate_window_picker_box(
                    &self.previews,
                    &content_box,
                    &model,
                    action_tx,
                    &popover,
                    &explicit_close,
                );
                let mut state = self.state.borrow_mut();
                if let Some(active) = state.active_menu.as_mut()
                    && active.popover == popover
                    && let ActiveDockMenuKind::WindowPicker { widgets, .. } = &mut active.kind
                {
                    *widgets = rebuilt;
                }
            }
        }
    }

    /// Displays context menu `model` inside a [`Popover`] parented to `stable_parent` and
    /// anchored at `pointing_to`, replacing any previously open dock popover.
    pub fn show(
        &self,
        stable_parent: &gtk4::Widget,
        pointing_to: Option<gdk::Rectangle>,
        app_id: &str,
        model: &DockMenuModel,
        action_tx: &async_channel::Sender<UiAction>,
    ) {
        self.close();

        let menu_box = GtkBox::new(Orientation::Vertical, 2);
        menu_box.add_css_class("dock-menu-box");
        menu_box.set_size_request(DOCK_MENU_MIN_WIDTH_PX, -1);

        let _ = append_menu_header(&menu_box, &model.title, model.subtitle.as_deref());
        append_separator(&menu_box);

        let popover = build_dock_popover();
        let explicit_close = Rc::new(Cell::new(false));

        if !model.primary_items.is_empty() {
            for item in &model.primary_items {
                menu_box.append(&build_menu_button(
                    item,
                    action_tx,
                    &popover,
                    &explicit_close,
                ));
            }
            append_separator(&menu_box);
        }

        menu_box.append(&build_menu_button(
            &model.pin_item,
            action_tx,
            &popover,
            &explicit_close,
        ));

        if let Some(reset) = &model.reset_item {
            append_separator(&menu_box);
            menu_box.append(&build_menu_button(
                reset,
                action_tx,
                &popover,
                &explicit_close,
            ));
        }

        self.present_popover(
            popover,
            &menu_box,
            stable_parent,
            pointing_to,
            explicit_close,
            ActiveDockMenuKind::ContextMenu {
                app_id: app_id.to_owned(),
            },
        );
    }

    /// Displays multi-window picker `model` inside a [`Popover`] parented to `stable_parent`
    /// and anchored at `pointing_to`, replacing any previously open dock popover.
    pub fn show_window_picker(
        &self,
        stable_parent: &gtk4::Widget,
        pointing_to: Option<gdk::Rectangle>,
        model: &DockWindowPickerModel,
        action_tx: &async_channel::Sender<UiAction>,
    ) {
        self.close();

        let content_box = GtkBox::new(Orientation::Vertical, 2);
        content_box.add_css_class("dock-menu-box");
        content_box.add_css_class("dock-window-picker-box");
        content_box.set_size_request(DOCK_WINDOW_PICKER_MIN_WIDTH_PX, -1);

        let popover = build_dock_popover();
        popover.add_css_class("rusti-dock-window-picker");
        let explicit_close = Rc::new(Cell::new(false));
        let widgets = populate_window_picker_box(
            &self.previews,
            &content_box,
            model,
            action_tx,
            &popover,
            &explicit_close,
        );

        self.present_popover(
            popover,
            &content_box,
            stable_parent,
            pointing_to,
            Rc::clone(&explicit_close),
            ActiveDockMenuKind::WindowPicker {
                app_id: model.app_id.clone(),
                widgets,
                explicit_close,
                last_model: model.clone(),
            },
        );
    }

    fn present_popover(
        &self,
        popover: Popover,
        child: &GtkBox,
        stable_parent: &gtk4::Widget,
        pointing_to: Option<gdk::Rectangle>,
        explicit_close: Rc<Cell<bool>>,
        kind: ActiveDockMenuKind,
    ) {
        popover.set_child(Some(child));
        if stable_parent.has_css_class("ember-stage") {
            popover.set_position(PositionType::Top);
        }
        popover.set_parent(stable_parent);
        if let Some(rect) = pointing_to {
            popover.set_pointing_to(Some(&rect));
        }

        let host_state = Rc::clone(&self.state);
        popover.connect_closed(move |pop| {
            let removed = {
                let mut state = host_state.borrow_mut();
                if state
                    .active_menu
                    .as_ref()
                    .is_some_and(|cur| cur.popover == *pop)
                {
                    let taken = state.active_menu.take();
                    if !explicit_close.get()
                        && let Some(ActiveDockMenu {
                            kind: ActiveDockMenuKind::WindowPicker { app_id, .. },
                            ..
                        }) = taken.as_ref()
                    {
                        state
                            .toggle_guard
                            .note_autohide_closed(app_id, Instant::now());
                    }
                    taken
                } else {
                    None
                }
            };
            drop(removed);
            let pop_clone = pop.clone();
            glib::idle_add_local_once(move || {
                if !pop_clone.is_visible() && pop_clone.parent().is_some() {
                    pop_clone.unparent();
                }
            });
        });

        self.state.borrow_mut().active_menu = Some(ActiveDockMenu {
            popover: popover.clone(),
            kind,
        });
        // A non-keyboard bar may have no GTK focus child. GTK checks the
        // current focus's ancestry when opening an autohiding popover.
        // Set only the bar's local focus, without requesting a Wayland grab.
        if let Some(root) = stable_parent.root()
            && root.focus().is_none()
        {
            root.set_focus(Some(stable_parent));
        }
        crate::bar::keyboard::show_menu(&popover);
    }
}

fn build_dock_popover() -> Popover {
    let popover = Popover::new();
    popover.set_has_arrow(false);
    popover.set_autohide(true);
    popover.set_position(PositionType::Right);
    popover.add_css_class("rusti-dock-menu");
    popover
}

fn append_menu_header(
    container: &GtkBox,
    title_text: &str,
    subtitle_text: Option<&str>,
) -> (Label, Option<Label>) {
    let title = Label::new(Some(title_text));
    title.add_css_class("dock-menu-title");
    title.set_halign(Align::Start);
    title.set_hexpand(true);
    title.set_single_line_mode(true);
    title.set_ellipsize(pango::EllipsizeMode::End);
    title.set_max_width_chars(28);
    container.append(&title);

    let subtitle = subtitle_text.map(|sub| {
        let subtitle = Label::new(Some(sub));
        subtitle.add_css_class("dock-menu-subtitle");
        subtitle.set_halign(Align::Start);
        subtitle.set_hexpand(true);
        subtitle.set_single_line_mode(true);
        subtitle.set_ellipsize(pango::EllipsizeMode::End);
        subtitle.set_max_width_chars(32);
        container.append(&subtitle);
        subtitle
    });

    (title, subtitle)
}

fn append_separator(container: &GtkBox) {
    let sep = Separator::new(Orientation::Horizontal);
    sep.add_css_class("dock-menu-separator");
    container.append(&sep);
}

fn clear_box(container: &GtkBox) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

fn populate_window_picker_box(
    previews: &Previews,
    container: &GtkBox,
    model: &DockWindowPickerModel,
    action_tx: &async_channel::Sender<UiAction>,
    popover: &Popover,
    explicit_close: &Rc<Cell<bool>>,
) -> WindowPickerWidgets {
    let (title_label, subtitle_opt) =
        append_menu_header(container, &model.title, Some(&model.subtitle));
    let subtitle_label = subtitle_opt.unwrap_or_else(|| Label::new(Some(&model.subtitle)));
    append_separator(container);

    let rows_box = GtkBox::new(Orientation::Vertical, 2);
    let mut rows = Vec::with_capacity(model.windows.len());
    let limit = if previews.allowed() {
        3
    } else {
        MAX_UNSCROLLED_PICKER_ROWS
    };
    let scroll = (model.windows.len() > limit).then(ScrolledWindow::new);
    for item in &model.windows {
        let preview = previews.allowed().then(|| {
            previews.picker_panel(&item.window_id, scroll.as_ref().map(|s| (s, &rows_box)))
        });
        let row = build_window_picker_row(item, action_tx, popover, explicit_close, preview);
        rows_box.append(&row.button);
        rows.push(row);
    }

    if let Some(scroller) = scroll {
        scroller.set_policy(PolicyType::Never, PolicyType::Automatic);
        scroller.set_propagate_natural_height(true);
        scroller.set_max_content_height(DOCK_WINDOW_PICKER_MAX_SCROLL_HEIGHT_PX);
        scroller.set_child(Some(&rows_box));
        container.append(&scroller);
    } else {
        container.append(&rows_box);
    }

    WindowPickerWidgets {
        content_box: container.clone(),
        title_label,
        subtitle_label,
        rows,
    }
}

fn update_window_picker_in_place(widgets: &WindowPickerWidgets, model: &DockWindowPickerModel) {
    widgets.title_label.set_label(&model.title);
    widgets.subtitle_label.set_label(&model.subtitle);
    for (row, item) in widgets.rows.iter().zip(&model.windows) {
        crate::access::label(&row.button, &item.title);
        row.title.set_label(&item.title);
        if let Some(meta_text) = &item.meta {
            row.meta.set_label(meta_text);
            row.meta.set_visible(true);
        } else {
            row.meta.set_label("");
            row.meta.set_visible(false);
        }
        set_css_class_active(&row.button, "focused", item.focused);
        set_css_class_active(&row.button, "urgent", item.urgent);
    }
}

fn set_css_class_active(widget: &impl IsA<gtk4::Widget>, class: &str, active: bool) {
    if active {
        widget.add_css_class(class);
    } else {
        widget.remove_css_class(class);
    }
}

fn build_window_picker_row(
    item: &DockWindowPickerItem,
    action_tx: &async_channel::Sender<UiAction>,
    popover: &Popover,
    explicit_close: &Rc<Cell<bool>>,
    preview: Option<gtk4::Overlay>,
) -> WindowPickerRowWidgets {
    let text_col = GtkBox::new(Orientation::Vertical, 1);
    text_col.set_hexpand(true);

    let title = Label::new(Some(&item.title));
    title.add_css_class("dock-window-title");
    title.set_halign(Align::Start);
    title.set_hexpand(true);
    title.set_single_line_mode(true);
    title.set_ellipsize(pango::EllipsizeMode::End);
    title.set_max_width_chars(34);
    text_col.append(&title);

    let meta = Label::new(item.meta.as_deref());
    meta.add_css_class("dock-window-meta");
    meta.set_halign(Align::Start);
    meta.set_hexpand(true);
    meta.set_single_line_mode(true);
    meta.set_ellipsize(pango::EllipsizeMode::End);
    meta.set_max_width_chars(34);
    meta.set_visible(item.meta.is_some());
    text_col.append(&meta);

    let button = Button::new();
    let row = GtkBox::new(Orientation::Horizontal, 10);
    if let Some(panel) = preview {
        row.append(&panel);
    }
    text_col.set_valign(Align::Center);
    row.append(&text_col);
    button.set_child(Some(&row));
    button.set_has_frame(false);
    crate::access::label(&button, &item.title);
    button.add_css_class("dock-window-item");
    if item.focused {
        button.add_css_class("focused");
    }
    if item.urgent {
        button.add_css_class("urgent");
    }

    let tx = action_tx.clone();
    let window_id = item.window_id.clone();
    let pop_weak = popover.downgrade();
    let explicit_flag = Rc::clone(explicit_close);
    button.connect_clicked(move |_| {
        explicit_flag.set(true);
        if let Some(pop) = pop_weak.upgrade() {
            pop.popdown();
        }
        if let Err(err) = tx.try_send(UiAction::Dock(DockAction::FocusWindow {
            window_id: window_id.clone(),
        })) {
            tracing::warn!(error = %err, "failed to queue dock window focus action");
        }
    });

    WindowPickerRowWidgets {
        button,
        title,
        meta,
    }
}

fn build_menu_button(
    item: &DockMenuItem,
    action_tx: &async_channel::Sender<UiAction>,
    popover: &Popover,
    explicit_close: &Rc<Cell<bool>>,
) -> Button {
    let row = GtkBox::new(Orientation::Horizontal, 8);
    let icon = Image::from_icon_name(item.icon_name);
    icon.set_pixel_size(DOCK_MENU_ICON_SIZE);
    let label = Label::new(Some(&item.label));
    label.set_halign(Align::Start);
    label.set_hexpand(true);
    label.set_single_line_mode(true);
    label.set_ellipsize(pango::EllipsizeMode::End);
    label.set_max_width_chars(30);
    row.append(&icon);
    row.append(&label);

    let button = Button::new();
    button.set_child(Some(&row));
    button.set_has_frame(false);
    button.set_sensitive(item.enabled);
    crate::access::label(&button, &item.label);
    button.add_css_class("dock-menu-item");
    if let Some(tip) = &item.tooltip {
        button.set_tooltip_text(Some(tip));
    }

    let tx = action_tx.clone();
    let action = item.action.clone();
    let pop_weak = popover.downgrade();
    let explicit_flag = Rc::clone(explicit_close);
    button.connect_clicked(move |_| {
        explicit_flag.set(true);
        if let Some(pop) = pop_weak.upgrade() {
            pop.popdown();
        }
        if let Err(err) = tx.try_send(UiAction::Dock(action.clone())) {
            tracing::warn!(error = %err, "failed to queue dock menu action");
        }
    });

    button
}
