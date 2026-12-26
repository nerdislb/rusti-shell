//! Plain-text views of immutable snapshots. Widgets capture the exact displayed revision.
use crate::bar::UiAction;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Application, ApplicationWindow, Box as GtkBox, Button, Image, Label, Orientation, PolicyType,
    ScrolledWindow, gdk, pango,
};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use rusti_services::notifications::{
    NotificationCommand, NotificationEntry, NotificationKey, NotificationSnapshot,
};
use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

pub fn history(snapshot: &NotificationSnapshot) -> impl Iterator<Item = &NotificationEntry> {
    snapshot
        .entries
        .iter()
        .map(AsRef::as_ref)
        .filter(|e| !e.transient)
}

/// History is bounded at 50 entries. Keep the original revision and arrival order
/// within each app; order groups by their most recent non-transient entry.
pub fn groups(snapshot: &NotificationSnapshot) -> Vec<Vec<&NotificationEntry>> {
    let mut groups: Vec<Vec<&NotificationEntry>> = Vec::new();
    for entry in history(snapshot) {
        if let Some(group) = groups.iter_mut().find(|g| g[0].app_name == entry.app_name) {
            group.push(entry);
        } else {
            groups.push(vec![entry]);
        }
    }
    groups
}

pub fn focused_fullscreen(state: &rusti_umbriel::CompositorState) -> bool {
    state
        .globally_focused_window()
        .is_some_and(|w| w.visible && !w.minimized && w.fullscreen)
}

pub fn toasts(snapshot: &NotificationSnapshot) -> impl Iterator<Item = &NotificationEntry> {
    snapshot.toasts.iter().take(3).filter_map(|key| {
        snapshot
            .entries
            .iter()
            .find(|e| e.key == *key && e.active)
            .map(AsRef::as_ref)
    })
}

pub fn toast_state(s: &NotificationSnapshot) -> Vec<(NotificationKey, bool)> {
    toasts(s).map(|row| (row.key, row.unread)).collect()
}

pub fn badge(snapshot: &NotificationSnapshot) -> Option<String> {
    snapshot.available.then(|| {
        if snapshot.dnd {
            "–".into()
        } else if snapshot.unread > 9 {
            "9+".into()
        } else {
            snapshot.unread.to_string()
        }
    })
}

pub fn invoke(entry: &NotificationEntry, key: &str) -> Option<NotificationCommand> {
    (entry.active && entry.actions.iter().any(|(k, _)| k == key))
        .then(|| NotificationCommand::Invoke(entry.key, key.to_owned()))
}

pub fn plain(text: &str, limit: usize) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        .take(limit)
        .collect()
}

type Sender = async_channel::Sender<UiAction>;

fn label(text: &str, class: &str) -> Label {
    let l = Label::new(Some(text));
    l.set_xalign(0.0);
    l.set_hexpand(true);
    l.set_ellipsize(pango::EllipsizeMode::End);
    l.set_max_width_chars(1);
    l.add_css_class(class);
    l
}

pub(crate) fn bind(button: &Button, cmd: NotificationCommand, tx: &Sender) {
    let tx = tx.clone();
    button.connect_clicked(move |_| {
        if tx.try_send(UiAction::Notification(cmd.clone())).is_err() {
            tracing::warn!("notification UI queue unavailable");
        }
    });
}

fn card(e: &NotificationEntry, tx: &Sender) -> GtkBox {
    let outer = GtkBox::new(Orientation::Vertical, 5);
    outer.add_css_class("notification-card");
    let head = GtkBox::new(Orientation::Horizontal, 7);
    let theme = gtk4::IconTheme::for_display(&outer.display());
    let icon_name = if !e.app_icon.is_empty() && theme.has_icon(&e.app_icon) {
        &e.app_icon
    } else {
        "preferences-system-notifications-symbolic"
    };
    let icon = Image::from_icon_name(icon_name);
    icon.set_pixel_size(16);
    head.append(&icon);
    let app = plain(&e.app_name, 48);
    let source = label(
        if app.is_empty() { "Notification" } else { &app },
        "notification-source",
    );
    if e.unread {
        source.add_css_class("unread");
    }
    if e.urgency == 2 {
        source.set_label(&format!("!  {}", source.text()));
        source.add_css_class("error");
    }
    head.append(&source);
    let dismiss = Button::from_icon_name("window-close-symbolic");
    dismiss.set_tooltip_text(Some("Dismiss"));
    dismiss.add_css_class("notification-dismiss");
    bind(&dismiss, NotificationCommand::Dismiss(e.key), tx);
    head.append(&dismiss);
    outer.append(&head);
    let content = GtkBox::new(Orientation::Vertical, 3);
    let title = plain(&e.summary, 128);
    let subject = if title.is_empty() {
        source.text().to_string()
    } else {
        format!("{} · {title}", source.text())
    };
    crate::access::label(&dismiss, &format!("Dismiss · {subject}"));
    if !title.is_empty() {
        content.append(&label(&title, "notification-title"));
    }
    let body = plain(&e.body, 320);
    if !body.is_empty() {
        let text = label(&body, "notification-body");
        text.set_wrap(true);
        text.set_wrap_mode(pango::WrapMode::WordChar);
        text.set_lines(2);
        content.append(&text);
    }
    if let Some(cmd) = invoke(e, "default") {
        let open = Button::new();
        open.add_css_class("notification-open");
        let caption = e
            .actions
            .iter()
            .find(|(k, _)| k == "default")
            .map(|(_, v)| plain(v, 48))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Open".into());
        if content.first_child().is_none() {
            content.append(&label(&caption, "notification-title"));
        }
        open.set_tooltip_text(Some(&caption));
        open.set_child(Some(&content));
        crate::access::label(&open, &format!("{caption} · {subject}"));
        bind(&open, cmd, tx);
        outer.append(&open);
    } else if content.first_child().is_some() {
        outer.append(&content);
    }

    // Keep at most two labels on a line; disclose the rest inside the scroller.
    let extra = GtkBox::new(Orientation::Vertical, 4);
    let mut row = GtkBox::new(Orientation::Horizontal, 5);
    for (i, (key, name)) in e.actions.iter().filter(|(k, _)| k != "default").enumerate() {
        let Some(cmd) = invoke(e, key) else { continue };
        if i % 2 == 0 {
            row = GtkBox::new(Orientation::Horizontal, 5);
            row.set_homogeneous(true);
            if i == 0 {
                outer.append(&row);
            } else {
                extra.append(&row);
            }
        }
        let b = Button::new();
        let caption = plain(name, 48);
        b.set_child(Some(&label(
            if caption.is_empty() {
                "Action"
            } else {
                &caption
            },
            "notification-caption",
        )));
        let action = if caption.is_empty() {
            "Action"
        } else {
            &caption
        };
        crate::access::label(&b, &format!("{action} · {subject}"));
        b.add_css_class("notification-action");
        bind(&b, cmd, tx);
        row.append(&b);
    }
    if extra.first_child().is_some() {
        let more = gtk4::Expander::new(Some("More actions"));
        more.set_child(Some(&extra));
        outer.append(&more);
    }
    outer
}

pub(crate) fn scroll(child: &impl IsA<gtk4::Widget>, height: i32) -> ScrolledWindow {
    ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .propagate_natural_height(true)
        .max_content_height(height)
        .child(child)
        .build()
}

// Do not keep replaced revisions or evicted rows visible alongside a new toast.
fn departing(old: &[(NotificationKey, bool)], new: &[(NotificationKey, bool)]) -> Vec<usize> {
    if new
        .iter()
        .any(|(key, _)| !old.iter().any(|(prev, _)| key == prev))
    {
        return Vec::new();
    }
    old.iter()
        .enumerate()
        .filter_map(|(idx, (key, _))| (!new.iter().any(|(next, _)| key == next)).then_some(idx))
        .collect()
}

pub(crate) struct Toasts {
    app: Application,
    surface: Option<ToastSurface>,
    exit: Rc<RefCell<Option<glib::SourceId>>>,
}
struct ToastSurface {
    window: ApplicationWindow,
    monitor: gdk::Monitor,
    rows: Vec<(NotificationKey, bool)>,
    cards: GtkBox,
    size: (i32, i32),
}
impl Toasts {
    pub(crate) fn new(app: &Application) -> Self {
        Self {
            app: app.clone(),
            surface: None,
            exit: Default::default(),
        }
    }
    pub(crate) fn clear(&mut self) {
        if let Some(id) = self.exit.take() {
            id.remove();
        }
        if let Some(surface) = self.surface.take() {
            surface.window.destroy();
        }
    }
    pub(crate) fn sync(
        &mut self,
        monitor: Option<gdk::Monitor>,
        bar_width: i32,
        s: &NotificationSnapshot,
        tx: &Sender,
    ) {
        let rows = toast_state(s);
        let Some(mon) =
            monitor.filter(|_| s.available && !s.dnd && gtk4_layer_shell::is_supported())
        else {
            self.clear();
            return;
        };
        if self
            .surface
            .as_ref()
            .is_some_and(|surface| surface.monitor != mon)
        {
            self.clear();
        }
        let ms = crate::motion::duration();
        if rows.is_empty() && (self.surface.is_none() || ms == 0) {
            self.clear();
            return;
        }
        if self.surface.as_ref().is_some_and(|s| s.rows.is_empty()) {
            if rows.is_empty() {
                return;
            }
            self.clear();
        }
        let surface = self.surface.get_or_insert_with(|| {
            let win = ApplicationWindow::builder()
                .application(&self.app)
                .decorated(false)
                .resizable(false)
                .build();
            win.add_css_class("rusti-notification");
            win.init_layer_shell();
            win.set_namespace(Some("rusti-notification"));
            win.set_layer(Layer::Overlay);
            win.set_anchor(Edge::Top, true);
            win.set_margin(Edge::Top, 16);
            win.set_exclusive_zone(-1);
            win.set_keyboard_mode(KeyboardMode::None);
            win.set_focusable(false);
            win.set_monitor(Some(&mon));
            ToastSurface {
                window: win,
                monitor: mon.clone(),
                rows: Vec::new(),
                cards: GtkBox::new(Orientation::Vertical, 8),
                size: (0, 0),
            }
        });
        let geometry = mon.geometry();
        let size = (
            (geometry.width() - 2 * (bar_width + 8)).clamp(1, 356),
            (geometry.height() - 32).max(1),
        );
        if surface.rows == rows && surface.size == size && (ms > 0 || self.exit.borrow().is_none())
        {
            return;
        }
        // A newer snapshot supersedes any pending removal. Rebuild in that
        // case: the widget tree still contains the outgoing rows.
        let pending = self.exit.take();
        if let Some(id) = pending {
            id.remove();
        } else if ms > 0 && surface.size == size && surface.window.is_mapped() {
            let indices = departing(&surface.rows, &rows);
            if !indices.is_empty() && rows.iter().all(|row| surface.rows.contains(row)) {
                let mut leaving = Vec::new();
                let mut child = surface.cards.first_child();
                for index in 0..surface.rows.len() {
                    let Some(widget) = child else { break };
                    child = widget.next_sibling();
                    if indices.contains(&index) {
                        widget.set_sensitive(false);
                        widget.set_can_target(false);
                        widget.remove_css_class("entering");
                        widget.add_css_class("leaving");
                        leaving.push(widget);
                    }
                }
                let last = rows.is_empty();
                if last {
                    surface.window.set_can_target(false);
                    if let Some(native) = surface.window.surface() {
                        native.set_input_region(Some(&gtk4::cairo::Region::create()));
                        native.connect_layout(|surf, _width, _height| {
                            surf.set_input_region(Some(&gtk4::cairo::Region::create()));
                        });
                    }
                }
                surface.rows = rows;
                let win = surface.window.downgrade();
                let cards = surface.cards.clone();
                let exit = self.exit.clone();
                let id =
                    glib::timeout_add_local_once(Duration::from_millis(ms.into()), move || {
                        exit.take();
                        for row in leaving {
                            cards.remove(&row);
                        }
                        if last && let Some(win) = win.upgrade() {
                            win.set_visible(false);
                        }
                    });
                self.exit.replace(Some(id));
                return;
            }
        }
        if rows.is_empty() {
            self.clear();
            return;
        }
        let cards = GtkBox::new(Orientation::Vertical, 8);
        for entry in toasts(s) {
            let row = card(entry, tx);
            if ms > 0 && !surface.rows.iter().any(|(key, _)| key.id == entry.key.id) {
                row.add_css_class("entering");
            }
            cards.append(&row);
        }
        let list = scroll(&cards, size.1);
        list.set_size_request(size.0, -1);
        let win = &surface.window;
        win.set_child(Some(&list));
        surface.cards = cards;
        surface.rows = rows;
        surface.size = size;
        if !win.is_visible() {
            win.set_visible(true);
        }
    }
}

pub(crate) struct History {
    pub page: GtkBox,
    pub scroll: ScrolledWindow,
    list: GtkBox,
    clear: Button,
    filter: gtk4::ToggleButton,
    read: Button,
    last: Option<Arc<NotificationSnapshot>>,
    filtered: bool,
}
impl History {
    pub(crate) fn new(tx: &Sender) -> Self {
        let page = GtkBox::new(Orientation::Vertical, 10);
        page.add_css_class("cc-root");
        let header = GtkBox::new(Orientation::Horizontal, 6);
        page.add_css_class("cc-history-page");
        let back = crate::popup::pages::back_button();
        let actions = tx.clone();
        back.connect_clicked(move |_| {
            let _ = actions.try_send(UiAction::History(false));
        });
        header.append(&back);
        header.append(&label("Notifications", "cc-heading"));
        let clear = Button::with_label("Clear all");
        clear.add_css_class("cc-sink-toggle");
        bind(&clear, NotificationCommand::Clear, tx);
        header.append(&clear);
        page.append(&header);
        let list = GtkBox::new(Orientation::Vertical, 8);
        let scroll = crate::popup::pages::scrolling_body(&list);
        page.append(&scroll);
        let tools = GtkBox::new(Orientation::Horizontal, 6);
        let filter = gtk4::ToggleButton::with_label("Unread");
        filter.add_css_class("cc-sink-toggle");
        let read = Button::with_label("Mark all read");
        read.add_css_class("cc-sink-toggle");
        read.add_css_class("cc-read-all");
        bind(&read, NotificationCommand::MarkRead, tx);
        tools.append(&filter);
        tools.append(&read);
        page.insert_child_after(&tools, Some(&header));
        let actions = tx.clone();
        filter.connect_toggled(move |_| {
            let _ = actions.try_send(UiAction::History(true));
        });
        Self {
            filter,
            read,
            page,
            scroll,
            list,
            clear,
            filtered: false,
            last: None,
        }
    }
    pub(crate) fn reset(&mut self) {
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }
        self.last = None;
    }
    pub(crate) fn sync(&mut self, s: &Arc<NotificationSnapshot>, tx: &Sender) {
        if self.filtered == self.filter.is_active()
            && self.last.as_ref().is_some_and(|last| Arc::ptr_eq(last, s))
        {
            return;
        }
        // Removed rows carry revision-specific actions. Never leave Enter
        // pointing at the next notification after someone replaces a card.
        if self
            .list
            .root()
            .and_then(|root| root.focus())
            .is_some_and(|w| w.is_ancestor(&self.list))
        {
            self.filter.grab_focus();
        }
        self.reset();
        self.filtered = self.filter.is_active();
        self.read.set_sensitive(s.unread > 0);
        let mut sections = groups(s);
        sections.sort_by_key(|rows| !rows.iter().any(|e| e.urgency == 2 && e.unread));
        for mut group in sections {
            group.retain(|e| !self.filtered || e.unread);
            if group.is_empty() {
                continue;
            }
            group.sort_by_key(|e| !(e.urgency == 2 && e.unread));
            if group.len() > 1 {
                let name = plain(&group[0].app_name, 48);
                let name = if name.is_empty() {
                    "Notifications"
                } else {
                    &name
                };
                let heading = label(&format!("{name} · {}", group.len()), "cc-section-title");
                heading.add_css_class("cc-app-group");
                let row = GtkBox::new(Orientation::Horizontal, 4);
                row.append(&heading);
                let remove = Button::with_label("Dismiss group");
                remove.add_css_class("cc-sink-toggle");
                remove.update_property(&[gtk4::accessible::Property::Description(name)]);
                remove.add_css_class("cc-dismiss-group");
                bind(
                    &remove,
                    NotificationCommand::DismissGroup(group.iter().map(|e| e.key).collect()),
                    tx,
                );
                row.append(&remove);
                self.list.append(&row);
            }
            for entry in group {
                self.list.append(&card(entry, tx));
            }
        }
        let empty = self.list.first_child().is_none();
        self.clear
            .set_sensitive(s.available && !empty && !self.filtered);
        if empty {
            self.list.append(&Label::new(Some(if s.available {
                if self.filtered {
                    "No unread notifications"
                } else {
                    "No notifications"
                }
            } else {
                "Notifications unavailable"
            })));
        }
        self.last = Some(s.clone());
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toast_fades_only_on_removal_not_replacement_or_eviction() {
        let row = |id, revision| (NotificationKey { id, revision }, true);
        let old = [row(3, 1), row(2, 1), row(1, 1)];
        assert_eq!(departing(&old, &[old[0], old[2]]), vec![1]);
        assert_eq!(departing(&old, &[]), vec![0, 1, 2]);
        assert!(departing(&old, &[row(3, 2), old[1], old[2]]).is_empty());
        assert!(departing(&old, &[row(4, 1), old[0], old[1]]).is_empty());
        assert_eq!(departing(&old, &[(old[1].0, false)]), vec![0, 2]);
    }
}
