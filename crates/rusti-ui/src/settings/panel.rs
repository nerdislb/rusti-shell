//! All edits stay in this page until the same guarded Apply used by Settings.
use super::{Config, Draft, Row, section, text};
use crate::{launcher::colors, popup::tiles};
use gtk4::{
    Button, DropDown, Entry, Label,
    Orientation::{Horizontal, Vertical},
    SpinButton, ToggleButton, glib,
    prelude::*,
};
use rusti_core::panel::{MAX_TILES, Panel, ProjectColor, Tile, Timer};
use serde::Serialize;
use std::{cell::RefCell, rc::Rc};
use toml_edit::{Value, ser::ValueSerializer};

struct Editor {
    initial: Panel,
    model: RefCell<Panel>,
    draft: Draft,
    list: glib::WeakRef<Row>,
    message: Label,
}

fn encode(value: &impl Serialize) -> Value {
    value
        .serialize(ValueSerializer::new())
        .expect("flat typed panel values")
}

impl Editor {
    fn edit(
        self: &Rc<Self>,
        focus: Option<(usize, &str)>,
        change: impl FnOnce(&mut Vec<Tile>),
    ) -> bool {
        let mut next = self.model.borrow().clone();
        change(&mut next.tiles);
        if let Err(message) = next.validate() {
            self.message.set_text(message);
            return false;
        }
        self.message.set_text("");
        self.draft.set(
            "control_center",
            "tiles",
            (next != self.initial).then(|| encode(&next.tiles)),
        );
        self.model.replace(next);
        self.draw(focus);
        true
    }

    fn draw(self: &Rc<Self>, focus: Option<(usize, &str)>) {
        let Some(list) = self.list.upgrade() else {
            return;
        };
        while let Some(w) = list.first_child() {
            list.remove(&w);
        }
        let model = self.model.borrow();
        let count = model.tiles.len();
        let header = Row::new(Horizontal, 4);
        header.append(&text(
            &format!("Quick controls   {count} / {MAX_TILES}"),
            "cc-section-title",
        ));
        let reset = Button::with_label("Restore defaults");
        reset.add_css_class("cc-reset-panel");
        reset.set_sensitive(*model != Panel::default());
        let this = self.clone();
        reset.connect_clicked(move |_| {
            this.edit(None, |v| *v = Panel::default().tiles);
        });
        header.append(&reset);
        list.append(&header);

        for (i, tile) in model.tiles.iter().enumerate() {
            let row = Row::new(Horizontal, 4);
            let name = match tile {
                Tile::Builtin(key) => tiles::label(*key).to_owned(),
                Tile::Timer(t) => format!("{} · {}", t.label, tiles::duration(t)),
            };
            let title = text(&name, "cc-toggle-title");
            title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            title.set_lines(2);
            title.set_tooltip_text(Some(&name));
            row.append(&title);
            list.append(&row);
            for (op, icon, enabled) in [
                ("Up", "go-up-symbolic", i > 0),
                ("Down", "go-down-symbolic", i + 1 < count),
                ("Remove", "list-remove-symbolic", true),
            ] {
                let b = Button::from_icon_name(icon);
                b.add_css_class("cc-icon-btn");
                b.add_css_class(&format!("cc-tile-{}-{i}", op.to_ascii_lowercase()));
                b.set_tooltip_text(Some(&format!("{op} · {name}")));
                crate::access::label(&b, &format!("{op} · {name}"));
                b.set_sensitive(enabled);
                let this = self.clone();
                b.connect_clicked(move |b| {
                    if !b.is_sensitive() || b.root().is_none() {
                        return;
                    }
                    // Redrawing removes the focused GTK button. Follow the
                    // same tile, reversing direction only at the two ends.
                    let focus = match op {
                        "Up" => Some((i - 1, if i == 1 { "Down" } else { "Up" })),
                        "Down" => Some((i + 1, if i + 2 == count { "Up" } else { "Down" })),
                        _ if count > 1 => Some((i.min(count - 2), "Remove")),
                        _ => None,
                    };
                    this.edit(focus, |v| match op {
                        "Up" => v.swap(i, i - 1),
                        "Down" => v.swap(i, i + 1),
                        _ => {
                            v.remove(i);
                        }
                    });
                });
                row.append(&b);
                if focus == Some((i, op)) {
                    b.grab_focus();
                }
            }
        }
        let available: Vec<_> = tiles::CONTROLS
            .iter()
            .copied()
            .filter(|(k, _)| !model.tiles.contains(&Tile::Builtin(*k)))
            .collect();
        if !available.is_empty() {
            list.append(&text("Add a control", "cc-section-title"));
        }
        for pair in available.chunks(3) {
            let row = Row::new(Horizontal, 4);
            row.set_homogeneous(true);
            for &(key, name) in pair {
                let b = Button::with_label(name);
                b.add_css_class("cc-add-control");
                b.set_sensitive(count < MAX_TILES);
                let this = self.clone();
                b.connect_clicked(move |_| {
                    this.edit(None, |v| v.push(Tile::Builtin(key)));
                });
                row.append(&b);
            }
            list.append(&row);
        }
    }
}

fn timers(parent: &Row, editor: Rc<Editor>) {
    let group = section(parent, "New timer");
    let entry = Entry::builder()
        .placeholder_text("Name, e.g. Reading")
        .max_length(24)
        .build();
    entry.add_css_class("cc-timer-name");
    group.append(&entry);
    let row = Row::new(Horizontal, 5);
    let kind = DropDown::from_strings(
        &tiles::TIMERS
            .iter()
            .map(|(_, label)| *label)
            .collect::<Vec<_>>(),
    );
    kind.set_hexpand(true);
    let minutes = SpinButton::with_range(1., 1440., 1.);
    minutes.set_numeric(true);
    minutes.set_value(25.);
    minutes.set_width_chars(4);
    let add = Button::with_label("Add");
    crate::access::label(&entry, "Timer name");
    crate::access::label(&kind, "Timer action");
    crate::access::label(&minutes, "Duration in minutes");
    crate::access::label(&add, "Add timer");
    add.add_css_class("cc-add-timer");
    row.append(&kind);
    row.append(&minutes);
    row.append(&Label::new(Some("min")));
    row.append(&add);
    group.append(&row);
    group.append(&editor.message);
    group.append(&text(
        "Each press starts or replaces the timer for that control.",
        "cc-toggle-sub",
    ));
    add.connect_clicked(move |_| {
        minutes.update();
        let Some(&(timer, _)) = tiles::TIMERS.get(kind.selected() as usize) else {
            return;
        };
        let t = Timer {
            timer,
            label: entry.text().trim().to_owned(),
            minutes: minutes.value_as_int() as u16,
        };
        if editor.edit(None, |v| v.push(Tile::Timer(t))) {
            entry.set_text("");
            editor.message.set_text("Timer added. Apply to save.");
        }
    });
}

fn swatches(parent: &Row, c: &Config, draft: &Draft) {
    use ProjectColor::*;
    let (choices, duplicates) = colors::choices(&c.launcher);
    for workspace in duplicates {
        parent.append(&text(
            &format!("Duplicate workspace “{workspace}”. Rename one project to enable colors."),
            "cc-toggle-sub",
        ));
    }
    parent.append(&text(if choices.is_empty() {
        "Give a project a unique workspace name in Projects or Rusti Desk to choose its color."
    } else {
        "The stripe marks each project in the bar and launcher. Auto follows its workspace name."
    },"cc-toggle-sub"));
    for (key, name) in choices {
        let caption = if name == key {
            name
        } else {
            format!("{name} · {key}")
        };
        let group = section(parent, &caption);
        let row = Row::new(Horizontal, 5);
        let initial = c
            .launcher
            .project_colors
            .get(&key)
            .copied()
            .unwrap_or_default();
        let mut first = None;
        for (color, label) in [(Auto, "Auto")]
            .into_iter()
            .chain(colors::PALETTE.iter().map(|&(k, l, _, _)| (k, l)))
            .chain([(Off, "Off")])
        {
            let b = ToggleButton::new();
            if matches!(color, Auto | Off) {
                b.add_css_class("cc-auto-color");
                b.set_label(label);
            } else {
                colors::apply(&b, Some(color));
            }
            b.add_css_class("cc-swatch");
            b.set_tooltip_text(Some(label));
            b.update_property(&[gtk4::accessible::Property::Description(&caption)]);
            crate::access::label(&b, label);
            b.set_group(first.as_ref());
            first.get_or_insert_with(|| b.clone());
            b.set_active(initial == color);
            let key = key.clone();
            let draft = draft.clone();
            b.connect_toggled(move |b| {
                if b.is_active() {
                    draft.set(
                        "launcher.project_colors",
                        &key,
                        (color != initial).then(|| encode(&color)),
                    );
                }
            });
            row.append(&b);
        }
        group.append(&row);
    }
}

pub(super) fn populate(
    form: &Row,
    c: &Config,
    draft: &Draft,
    catalog: &crate::extensions::Catalog,
) {
    let tabs = Row::new(Horizontal, 6);
    tabs.set_homogeneous(true);
    tabs.add_css_class("cc-tabs");
    let controls = ToggleButton::with_label("Quick controls");
    let projects = ToggleButton::with_label("Project colors");
    projects.add_css_class("cc-project-colors");
    projects.set_group(Some(&controls));
    controls.set_active(true);
    tabs.append(&controls);
    tabs.append(&projects);
    let widgets = ToggleButton::with_label("Widgets");
    widgets.set_group(Some(&controls));
    widgets.add_css_class("cc-widgets");
    tabs.append(&widgets);
    form.append(&tabs);
    let panel = Row::new(Vertical, 8);
    let list = Row::new(Vertical, 4);
    list.add_css_class("cc-section");
    let editor = Rc::new(Editor {
        initial: c.control_center.clone(),
        model: RefCell::new(c.control_center.clone()),
        draft: draft.clone(),
        list: list.downgrade(),
        message: text("", "cc-toggle-sub"),
    });
    panel.append(&list);
    editor.draw(None);
    timers(&panel, editor);
    form.append(&panel);
    let colors = Row::new(Vertical, 6);
    swatches(&colors, c, draft);
    form.append(&colors);
    let choices = Row::new(Vertical, 6);
    super::extensions::populate(&choices, c, draft, catalog);
    form.append(&choices);
    widgets
        .bind_property("active", &choices, "visible")
        .sync_create()
        .build();
    controls
        .bind_property("active", &panel, "visible")
        .sync_create()
        .build();
    projects
        .bind_property("active", &colors, "visible")
        .sync_create()
        .build();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::store::{Change, Snapshot};
    use rusti_core::panel::{Control, TimerKind};
    #[test]
    fn typed_edits_keep_unrelated_sections_and_quoted_workspace_names() {
        for initial in [
            "[bar]\nwidth=36\n",
            "[launcher]\nproject_colors={other='off'}\n",
            "[launcher.project_colors]\nother='off' # retained\n",
        ] {
            let dir = tempfile::tempdir().expect("private test folder");
            let path = dir.path().join("config.toml");
            std::fs::write(&path, initial).expect("write fixture");
            let tiles = vec![
                Tile::Builtin(Control::Tasks),
                Tile::Timer(Timer {
                    timer: TimerKind::Caffeine,
                    label: "Read \"notes\"".into(),
                    minutes: 1440,
                }),
            ];
            let key = "Docs.v2 [test]";
            let open = || Snapshot::open(dir.path().into()).expect("parse");
            let snap = open();
            let mut expected = snap.config.clone();
            expected
                .launcher
                .project_colors
                .insert(key.into(), ProjectColor::Sky);
            expected.control_center.tiles = tiles.clone();
            snap.save(vec![
                Change("control_center", "tiles".into(), encode(&tiles)),
                Change(
                    "launcher.project_colors",
                    key.into(),
                    encode(&ProjectColor::Sky),
                ),
            ])
            .expect("save");
            assert_eq!(open().config, expected);
            if initial.contains("# retained") {
                assert!(
                    std::fs::read_to_string(path)
                        .expect("reread")
                        .contains("# retained")
                );
            }
        }
    }
}
