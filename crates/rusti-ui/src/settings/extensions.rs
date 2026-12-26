use super::{Config, Draft, Row, section, text};
use crate::extensions::{Catalog, MAX_PLACED, Source};
use gtk4::{Align, Orientation, ToggleButton, glib, prelude::*};
use std::{cell::RefCell, rc::Rc};

// Count each destination separately, including changes in this unsaved draft.
#[derive(Default, Clone)]
struct Group(Rc<RefCell<Vec<glib::WeakRef<ToggleButton>>>>);

impl Group {
    fn update(&self) {
        let buttons = self.0.borrow();
        let count = buttons
            .iter()
            .filter_map(|b| b.upgrade())
            .filter(|b| b.is_active())
            .count();
        for button in buttons.iter().filter_map(|b| b.upgrade()) {
            button.set_sensitive(button.is_active() || count < MAX_PLACED);
        }
    }

    fn add(
        &self,
        parent: &Row,
        draft: &Draft,
        id: &str,
        title: &str,
        desktop: bool,
        initial: bool,
    ) {
        let (key, label) = if desktop {
            ("desktop_widgets", "Desktop")
        } else {
            ("bar_extensions", "Bar")
        };
        let button = ToggleButton::with_label(label);
        button.add_css_class("cc-auto-color");
        button.add_css_class(&format!(
            "cc-{}-{}",
            label.to_lowercase(),
            id.replace(':', "-")
        ));
        button.set_valign(Align::Center);
        button.set_active(initial);
        button.update_property(&[gtk4::accessible::Property::Label(&format!(
            "{title} on {label}"
        ))]);
        self.0.borrow_mut().push(button.downgrade());
        let (draft, group, id) = (draft.clone(), self.clone(), id.to_owned());
        button.connect_toggled(move |button| {
            let active = button.is_active();
            draft.set(key, &id, (active != initial).then(|| active.into()));
            group.update();
        });
        parent.append(&button);
    }
}

pub(super) fn populate(form: &Row, c: &Config, draft: &Draft, catalog: &Catalog) {
    let (entries, warning) = catalog.entries(c);
    let bar = Group::default();
    let desktop = Group::default();
    let list = section(form, "Widget placement");
    list.append(&text(
        "Choose up to three per area. Desktop cards sit behind apps and let clicks through.",
        "cc-toggle-sub",
    ));
    if warning {
        list.append(&text(
            "Some widgets were skipped. Check extensions.toml for invalid or duplicate IDs.",
            "cc-toggle-sub",
        ));
    }
    let mut mirrors = None;
    for entry in entries {
        let mirror = matches!(entry.source, Source::Mirror(_));
        let parent = if mirror {
            mirrors.get_or_insert_with(|| section(form, "Mirror active bar widgets"))
        } else {
            &list
        };
        let row = Row::new(Orientation::Horizontal, 5);
        row.set_margin_top(5);
        let info = Row::new(Orientation::Vertical, 1);
        info.append(&text(&entry.title, "cc-toggle-title"));
        if !mirror {
            let subtitle = match entry.source {
                Source::Clock => "Day on bar · time on desktop".into(),
                Source::Tasks => "Open count only".into(),
                Source::Push => format!("Live data · {}", entry.id),
                _ => format!("Note · {}", entry.id),
            };
            info.append(&text(&subtitle, "cc-toggle-sub"));
        }
        row.append(&info);
        if !mirror {
            bar.add(&row, draft, &entry.id, &entry.title, false, entry.on_bar(c));
        }
        desktop.add(
            &row,
            draft,
            &entry.id,
            &entry.title,
            true,
            entry.on_desktop(c),
        );
        parent.append(&row);
    }
    bar.update();
    desktop.update();
    form.append(&text("Hidden during Focus, screen sharing and lock, or when privacy status is unknown. Add local widgets in extensions.toml.","cc-toggle-sub"));
}
