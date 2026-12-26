use super::{
    folders::Action,
    model::{Item, MODES, Target},
};
use crate::access;
use gtk4::{
    Application, ApplicationWindow, Box, Button, Entry, Image, Label,
    Orientation::{Horizontal, Vertical},
    gdk, pango,
    prelude::*,
};
use gtk4_layer_shell::{KeyboardMode, Layer, LayerShell};
use rusti_core::control::LauncherMode;

pub(super) const NAMES: [&str; MODES.len()] = [
    "Alle",
    "Windows",
    "Clipboard",
    "Wallpaper",
    "Calc",
    "Emoji",
    "Projects",
    "Actions",
    "Notes",
    "Files",
    "Agents",
];
const ICONS: [&str; MODES.len()] = [
    "system-search-symbolic",
    "window-new-symbolic",
    "edit-paste-symbolic",
    "image-x-generic-symbolic",
    "accessories-calculator-symbolic",
    "face-smile-symbolic",
    "folder-symbolic",
    "emblem-system-symbolic",
    "document-edit-symbolic",
    "system-file-manager-symbolic",
    "utilities-terminal-symbolic",
];
pub(super) const ACTIONS: [&str; MODES.len()] = [
    "Launch", "Focus", "Copy", "Apply", "Copy", "Copy", "Open", "Run", "Open", "Open", "Show",
];
fn label(text: &str, class: &str) -> Label {
    let l = Label::new(Some(text));
    l.add_css_class(class);
    l
}
fn flexible(l: &Label) {
    l.set_ellipsize(pango::EllipsizeMode::End);
    l.set_max_width_chars(1);
    l.set_hexpand(true);
    l.set_xalign(0.0);
}
fn button(child: &impl IsA<gtk4::Widget>, class: &str) -> Button {
    let b = Button::builder().child(child).focusable(false).build();
    b.add_css_class(class);
    b
}
fn select(b: &Button, active: bool) {
    if active {
        b.add_css_class("chosen")
    } else {
        b.remove_css_class("chosen")
    }
}

pub(super) struct Row {
    pub button: Button,
    icon: Image,
    name: Label,
    detail: Label,
    arrow: Label,
}
impl Row {
    fn new() -> Self {
        let content = Box::new(Horizontal, 12);
        let icon = Image::new();
        icon.set_pixel_size(26);
        content.append(&icon);
        let name = label("", "title-text");
        flexible(&name);
        content.append(&name);
        let detail = label("", "secondary");
        detail.set_ellipsize(pango::EllipsizeMode::End);
        detail.set_max_width_chars(24);
        content.append(&detail);
        let arrow = Label::new(Some("↵"));
        arrow.add_css_class("accent");
        content.append(&arrow);
        Self {
            button: button(&content, "result"),
            icon,
            name,
            detail,
            arrow,
        }
    }
    pub fn update(&self, item: Option<&Item>, active: bool, split: bool, combined: bool) {
        self.button.set_visible(item.is_some());
        let Some(item) = item else {
            self.button.reset_property(gtk4::AccessibleProperty::Label);
            self.button.reset_state(gtk4::AccessibleState::Selected);
            self.name.set_label("");
            self.detail.set_label("");
            self.icon.clear();
            return;
        };
        select(&self.button, active);
        if matches!(item.target, Target::PinnedClip(_)) {
            self.icon.set_icon_name(Some("starred-symbolic"))
        } else if std::path::Path::new(&item.icon).is_absolute() {
            self.icon.set_from_file(Some(&item.icon))
        } else {
            self.icon.set_icon_name(Some(&item.icon))
        }
        self.name.set_label(&item.name);
        // Both ends of a folder path identify it, so files get more room and a middle ellipsis.
        let file = matches!(item.target, Target::File(_));
        self.detail.set_max_width_chars(match item.target {
            Target::File(_) => 30,
            Target::Agent(_) => 40,
            _ => 24,
        });
        self.detail.set_ellipsize(if file {
            pango::EllipsizeMode::Middle
        } else {
            pango::EllipsizeMode::End
        });
        if combined {
            let kind = match item.target {
                Target::App(..) => "App",
                Target::Project { .. } => "Projekt",
                Target::Window(_) => "Fenster",
                Target::File(_) if item.icon == "folder-symbolic" => "Ordner",
                Target::File(_) => "Datei",
                Target::Note { .. } => "Notiz",
                Target::Agent(_) => "Agent",
                Target::System(_) => "Aktion",
                Target::CopyText(_) => "Rechner",
                _ => "",
            };
            let detail = !split
                && !item.detail.is_empty()
                && matches!(
                    item.target,
                    Target::File(_)
                        | Target::Window(_)
                        | Target::Note { .. }
                        | Target::Agent(_)
                        | Target::CopyText(_)
                );
            if detail {
                self.detail.set_label(&format!("{kind} · {}", item.detail));
            } else {
                self.detail.set_label(kind);
            }
        } else if matches!(item.target, Target::Project { .. }) {
            self.detail.set_label("Projekt");
        } else {
            self.detail.set_label(&item.detail);
        }
        self.detail
            .set_visible(combined || !split || matches!(item.target, Target::Project { .. }));
        self.arrow.set_visible(active);
        access::label(&self.button, &item.name);
        self.button
            .update_state(&[gtk4::accessible::State::Selected(Some(active))]);
    }

    pub fn announce(&self, position: usize, total: usize, private: bool) {
        let position = format!("{} of {total}", position + 1);
        let message = if private {
            position
        } else {
            format!(
                "{} · {position}",
                self.name.text().chars().take(100).collect::<String>()
            )
        };
        self.button
            .announce(&message, gtk4::AccessibleAnnouncementPriority::Medium);
    }
}

pub(super) struct Widgets {
    pub window: ApplicationWindow,
    pub entry: Entry,
    pub esc: Button,
    pub tabs: Vec<(Button, Label)>,
    pub rows: Vec<Row>,
    pub empty: Label,
    pub preview: Box,
    pub project: Box,
    pub fields: Vec<Label>,
    pub space: Button,
    pictures: gtk4::Stack,
    frames: [Image; 2],
    pub text: Label,
    hints: Box,
    file_hints: Box,
    pub pin: Button,
    pub pinned: Button,
    pub folders: Vec<(Button, Action)>,
    pub status: Label,
    pub action: Label,
    pub open: Button,
}
impl Widgets {
    pub fn new(app: &Application, mon: &gdk::Monitor) -> Self {
        let width = 772.min(mon.geometry().width());
        let height = 466.min(mon.geometry().height());
        let window = ApplicationWindow::builder()
            .application(app)
            .decorated(false)
            .resizable(false)
            .default_width(width)
            .default_height(height)
            .build();
        window.set_title(Some("Rusti Launcher"));
        window.add_css_class("rusti-launcher");
        window.init_layer_shell();
        window.set_namespace(Some("rusti-launcher"));
        window.set_layer(Layer::Overlay);
        window.set_keyboard_mode(KeyboardMode::Exclusive);
        window.set_exclusive_zone(-1);
        window.set_monitor(Some(mon));
        let root = Box::new(Vertical, 0);
        root.add_css_class("palette");
        window.set_child(Some(&root));
        let search = Box::new(Horizontal, 12);
        search.add_css_class("search-line");
        root.append(&search);
        let glass = Image::from_icon_name("system-search-symbolic");
        glass.set_pixel_size(20);
        glass.add_css_class("accent");
        search.append(&glass);
        let entry = Entry::builder()
            .hexpand(true)
            .has_frame(false)
            .max_length(256)
            .build();
        entry.set_enable_undo(false);
        entry.update_property(&[gtk4::accessible::Property::Description(
            "Tab changes source. Up and Down select a result. Enter activates it. Escape closes.",
        )]);
        search.append(&entry);
        let esc = button(&Label::new(Some("Esc")), "keycap");
        esc.set_valign(gtk4::Align::Center);
        access::label(&esc, "Close launcher");
        search.append(&esc);
        let sources = Box::new(Horizontal, 3);
        sources.set_homogeneous(false);
        sources.add_css_class("sources");
        root.append(&sources);
        let tabs = NAMES
            .iter()
            .zip(ICONS)
            .map(|(name, icon)| {
                // Eleven names do not fit. Only the selected source is spelled out.
                let inner = Box::new(Horizontal, 6);
                inner.set_halign(gtk4::Align::Center);
                inner.append(&Image::from_icon_name(icon));
                let title = Label::new(Some(name));
                title.set_visible(false);
                inner.append(&title);
                let tab = button(&inner, "source");
                tab.set_hexpand(true);
                access::label(&tab, name);
                tab.set_tooltip_text(Some(name));
                sources.append(&tab);
                (tab, title)
            })
            .collect();
        let body = Box::new(Horizontal, 8);
        body.set_vexpand(true);
        body.add_css_class("hits");
        root.append(&body);
        let list = Box::new(Vertical, 2);
        list.set_hexpand(true);
        body.append(&list);
        let rows = (0..((height - 154) / 50).clamp(1, 6))
            .map(|_| {
                let row = Row::new();
                list.append(&row.button);
                row
            })
            .collect();
        let empty = label("", "secondary");
        empty.set_vexpand(true);
        empty.set_wrap(true);
        empty.set_max_width_chars(24);
        list.append(&empty);
        let preview = Box::new(Vertical, 8);
        preview.add_css_class("preview");
        let size = (width * 42 / 100 - 28).max(64);
        preview.set_width_request(size);
        body.append(&preview);
        let pictures = gtk4::Stack::new();
        pictures.set_transition_type(gtk4::StackTransitionType::Crossfade);
        pictures.set_transition_duration(crate::motion::duration());
        let frames = [Image::new(), Image::new()];
        for frame in &frames {
            frame.set_pixel_size(size.min(height - 222).max(32));
            pictures.add_child(frame);
        }
        preview.append(&pictures);
        let project = Box::new(Vertical, 10);
        let folder = Image::from_icon_name("folder-symbolic");
        folder.set_pixel_size(26);
        folder.set_halign(gtk4::Align::Start);
        folder.add_css_class("ie-folder");
        project.append(&folder);
        let fields = [
            "ie-title",
            "secondary",
            "ie-branch",
            "ie-workspace",
            "ie-agents",
            "secondary",
        ]
        .into_iter()
        .map(|class| {
            let l = label("", class);
            l.set_ellipsize(pango::EllipsizeMode::Middle);
            l.set_max_width_chars(1);
            l.set_xalign(0.);
            l.set_single_line_mode(true);
            project.append(&l);
            l
        })
        .collect();
        let space = Button::with_label("Space & agents   ·   Ctrl+I");
        space.set_focusable(false);
        space.add_css_class("keycap");
        space.set_halign(gtk4::Align::Start);
        project.append(&space);
        preview.append(&project);
        let text = label("", "preview-text");
        text.set_wrap(true);
        text.set_wrap_mode(pango::WrapMode::WordChar);
        text.set_ellipsize(pango::EllipsizeMode::End);
        text.set_lines(8);
        text.set_max_width_chars(1);
        text.set_xalign(0.0);
        preview.append(&text);
        let footer = Box::new(Horizontal, 7);
        footer.add_css_class("footer");
        root.append(&footer);
        let status = label("", "secondary");
        flexible(&status);
        footer.append(&status);
        let key_hints = |keys: [(&str, &str); 2]| {
            let hints = Box::new(Horizontal, 7);
            footer.append(&hints);
            if width >= 540 {
                for (key, hint) in keys {
                    let key = label(key, "keycap");
                    key.set_valign(gtk4::Align::Center);
                    hints.append(&key);
                    let hint = label(hint, "secondary");
                    hint.set_margin_end(12);
                    hints.append(&hint);
                }
            }
            hints
        };
        let hints = key_hints([("↑ ↓", "Auswahl"), ("Tab", "Quelle")]);
        let file_hints = key_hints([("Ctrl C", "Pfad kopieren"), ("Ctrl ↵", "Ordner")]);
        let clip_button = |title: &str, hint: &str| {
            let b = Button::with_label(title);
            b.set_focusable(false);
            b.add_css_class("keycap");
            b.set_valign(gtk4::Align::Center);
            b.set_tooltip_text(Some(hint));
            footer.append(&b);
            b
        };
        let pin = clip_button("★ Pin", "Pin or unpin selection (Ctrl+F)");
        let pinned = clip_button("Pinned", "Show pinned entries only (Ctrl+S)");
        let folders = [
            ("★ Fav", "Toggle favorite (Ctrl+F)", Action::Favorite),
            (
                "Favorites",
                "Filter favorites collection (Ctrl+S)",
                Action::FavoritesOnly,
            ),
            ("Folder…", "Choose a folder (Ctrl+L)", Action::Browse),
            ("Reset", "Use the configured folder (Ctrl+R)", Action::Reset),
            ("Cancel", "Keep the current folder (Esc)", Action::Cancel),
            (
                "Use this folder",
                "Save this folder (Ctrl+Enter)",
                Action::Use,
            ),
        ]
        .into_iter()
        .map(|(name, hint, action)| {
            let b = button(&Label::new(Some(name)), "keycap");
            b.set_valign(gtk4::Align::Center);
            b.set_tooltip_text(Some(hint));
            select(&b, action == Action::Use);
            footer.append(&b);
            (b, action)
        })
        .collect();
        let action = label("", "verb");
        let inner = Box::new(Horizontal, 7);
        inner.append(&action);
        let enter = Label::new(Some("↵"));
        inner.append(&enter);
        let open = button(&inner, "ie-open");
        open.set_valign(gtk4::Align::Center);
        footer.append(&open);
        Self {
            window,
            entry,
            esc,
            tabs,
            rows,
            empty,
            preview,
            project,
            fields,
            space,
            pictures,
            frames,
            text,
            hints,
            file_hints,
            pin,
            pinned,
            folders,
            status,
            action,
            open,
        }
    }
    pub fn clip_controls(&self, selected: Option<&Target>, only: bool) {
        let active = matches!(selected, Some(Target::PinnedClip(_)));
        self.pin.set_sensitive(selected.is_some());
        self.pin.set_label(if active { "★ Unpin" } else { "★ Pin" });
        select(&self.pinned, only);
    }

    pub fn clear_preview(&self) {
        self.pictures.set_visible(false);
        for frame in &self.frames {
            frame.clear();
        }
    }

    pub fn show_preview(&self, texture: &gdk::Texture) {
        let first = self.frames[0].upcast_ref::<gtk4::Widget>();
        let next = usize::from(self.pictures.visible_child().as_ref() == Some(first));
        self.frames[next].set_paintable(Some(texture));
        self.pictures.set_visible_child(&self.frames[next]);
        self.pictures.set_visible(true);
    }

    pub fn app_scope(&self, only: bool) {
        self.tabs[0].1.set_label(if only { "Apps" } else { "Alle" });
        access::label(&self.tabs[0].0, if only { "Apps" } else { "All sources" });
        access::label(
            &self.entry,
            if only {
                "Search apps"
            } else {
                "Search all sources"
            },
        );
        self.entry.set_placeholder_text(Some(if only {
            "Apps suchen …"
        } else {
            "Apps, Fenster, Projekte und Dateien suchen …"
        }));
    }

    pub fn file_shortcuts(&self, active: bool) {
        self.hints.set_visible(!active);
        self.file_hints.set_visible(active);
    }

    pub fn source(&self, i: usize, browsing: bool, favorites_only: bool) {
        let title = if browsing {
            "Wallpaper folder".to_owned()
        } else {
            format!("Search {}", NAMES[i])
        };
        access::label(&self.entry, &title);
        let wallpaper = MODES[i] == LauncherMode::Wallpaper;
        let clipboard = MODES[i] == LauncherMode::Clipboard;
        self.pin.set_visible(clipboard);
        self.pinned.set_visible(clipboard);
        let files = MODES[i] == LauncherMode::Files;
        self.hints.set_visible(!wallpaper && !clipboard && !files);
        self.file_hints.set_visible(files);
        for (button, action) in &self.folders {
            button.set_visible(
                wallpaper && (browsing == matches!(action, Action::Use | Action::Cancel)),
            );
            if *action == Action::FavoritesOnly {
                select(button, favorites_only);
            }
        }
        self.status.set_ellipsize(if wallpaper {
            pango::EllipsizeMode::Middle
        } else {
            pango::EllipsizeMode::End
        });
        self.status.set_tooltip_text(None);
        for (j, (tab, title)) in self.tabs.iter().enumerate() {
            select(tab, i == j);
            access::pressed(tab, i == j);
            title.set_visible(i == j);
        }
        if browsing {
            self.entry
                .set_placeholder_text(Some("Enter an absolute folder path…"));
        } else if wallpaper && favorites_only {
            self.entry
                .set_placeholder_text(Some("Search favorite wallpapers…"));
        } else if MODES[i] == LauncherMode::Projects {
            self.entry.set_placeholder_text(Some("Projekte suchen …"));
        } else if MODES[i] == LauncherMode::Calc {
            self.entry
                .set_placeholder_text(Some("Calculate or convert (e.g. 12*4, 10 km to mi)…"));
        } else {
            self.entry
                .set_placeholder_text(Some(&format!("Search {}…", NAMES[i].to_lowercase())));
        }
        self.action
            .set_label(if browsing { "Open" } else { ACTIONS[i] });
    }
}
