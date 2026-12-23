//! Keep page headers reachable when mixers, device lists or histories overflow.
use super::{Align, Button, GtkBox, Image, Label, Orientation};
use gtk4::prelude::*;
use gtk4::{PolicyType, ScrolledWindow, Stack};

pub(crate) fn back_button() -> Button {
    let back = Button::from_icon_name("go-previous-symbolic");
    back.set_tooltip_text(Some("Back to controls"));
    back.add_css_class("cc-icon-btn");
    back.add_css_class("cc-back");
    back
}

/// Only the overview determines the popup's natural height.
pub(crate) fn scrolling_body(body: &GtkBox) -> ScrolledWindow {
    ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .vexpand(true)
        .child(body)
        .build()
}

pub(super) fn detail(stack: &Stack, name: &'static str, title: &str, link: &Button) -> GtkBox {
    detail_with_footer(stack, name, title, link, None)
}

pub(super) fn detail_with_footer(
    stack: &Stack,
    name: &'static str,
    title: &str,
    link: &Button,
    footer: Option<&GtkBox>,
) -> GtkBox {
    let (body, open) = make_detail(stack, name, title, link, footer);
    link.connect_clicked(move |_| open());
    body
}

fn make_detail(
    stack: &Stack,
    name: &'static str,
    title: &str,
    link: &Button,
    footer: Option<&GtkBox>,
) -> (GtkBox, impl Fn() + Clone + use<>) {
    let page = GtkBox::new(Orientation::Vertical, 8);
    page.add_css_class("cc-root");
    page.add_css_class(&format!("cc-{name}-page"));
    let header = GtkBox::new(Orientation::Horizontal, 6);
    let back = back_button();
    header.append(&back);
    let heading = Label::new(Some(title));
    heading.add_css_class("cc-heading");
    header.append(&heading);
    page.append(&header);
    let body = GtkBox::new(Orientation::Vertical, 8);
    let scroll = scrolling_body(&body);
    page.append(&scroll);
    if let Some(footer) = footer {
        page.append(footer);
    }
    stack.add_named(&page, Some(name));
    let weak = stack.downgrade();
    let trigger = link.downgrade();
    back.connect_clicked(move |_| {
        if let Some(stack) = weak.upgrade() {
            stack.set_visible_child_name("controls");
            if let Some(button) = trigger.upgrade() {
                button.grab_focus();
            }
        }
    });
    let weak = stack.downgrade();
    let open = move || {
        if let Some(stack) = weak.upgrade() {
            scroll.vadjustment().set_value(0.0);
            stack.set_visible_child_name(name);
            back.grab_focus();
        }
    };
    (body, open)
}

/// The ordinary click remains a toggle. A separate gesture opens the duration picker.
pub(super) fn duration_picker(
    stack: &Stack,
    name: &'static str,
    title: &str,
    link: &Button,
    activate: impl Fn(Option<std::time::Duration>) + Clone + 'static,
) {
    let (body, open) = make_detail(stack, name, title, link, None);
    let click = gtk4::GestureClick::new();
    click.set_button(3);
    let show = open.clone();
    click.connect_pressed(move |gesture, _, _, _| {
        gesture.set_state(gtk4::EventSequenceState::Claimed);
        show();
    });
    link.add_controller(click);
    let keys = gtk4::EventControllerKey::new();
    keys.connect_key_pressed(move |_, key, _, mods| {
        use gtk4::{gdk, glib::Propagation};
        let mods = mods & gtk4::accelerator_get_default_mod_mask();
        if (key == gdk::Key::Menu && mods.is_empty())
            || (key == gdk::Key::F10 && mods == gdk::ModifierType::SHIFT_MASK)
        {
            open();
            Propagation::Stop
        } else {
            Propagation::Proceed
        }
    });
    link.add_controller(keys);
    for (minutes, label) in [
        (15, "15 minutes"),
        (30, "30 minutes"),
        (60, "1 hour"),
        (120, "2 hours"),
        (0, "Until turned off"),
    ] {
        let button = Button::with_label(label);
        button.add_css_class("cc-sink-toggle");
        button.add_css_class(&format!("cc-duration-{minutes}"));
        let apply = activate.clone();
        let stack = stack.downgrade();
        let link = link.downgrade();
        button.connect_clicked(move |_| {
            let (Some(stack), Some(link)) = (stack.upgrade(), link.upgrade()) else {
                return;
            };
            if link.is_sensitive() {
                apply((minutes > 0).then(|| std::time::Duration::from_secs(minutes * 60)));
            }
            stack.set_visible_child_name("controls");
            link.grab_focus();
        });
        body.append(&button);
    }
}

pub(super) fn link(icon: &str, title: &str, class: &str) -> (Button, Label) {
    let row = GtkBox::new(Orientation::Horizontal, 8);
    row.append(&Image::from_icon_name(icon));
    let label = Label::new(Some(title));
    label.set_hexpand(true);
    label.set_halign(Align::Start);
    label.add_css_class("cc-toggle-title");
    row.append(&label);
    let value = Label::new(None);
    value.add_css_class("cc-toggle-sub");
    row.append(&value);
    row.append(&Image::from_icon_name("go-next-symbolic"));
    let button = Button::new();
    button.set_child(Some(&row));
    button.add_css_class("cc-sink-toggle");
    button.add_css_class(class);
    button.set_has_frame(false);
    (button, value)
}
