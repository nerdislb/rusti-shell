//! GTK accessibility helpers. Use plain text, and keep changing status separate
//! from the name of the control. Never add hidden data to spoken output.
use gtk4::{
    AccessibleTristate, Button, Widget,
    accessible::{Property, State},
    prelude::*,
};

pub(crate) fn label(widget: &impl IsA<Widget>, text: &str) {
    widget.as_ref().update_property(&[Property::Label(text)]);
}

pub(crate) fn pressed(button: &Button, active: bool) {
    button.update_state(&[State::Pressed(if active {
        AccessibleTristate::True
    } else {
        AccessibleTristate::False
    })]);
}

/// Direct children, including GTK containers but never a detached child.
pub(crate) fn children(widget: &Widget) -> impl Iterator<Item = Widget> {
    std::iter::successors(widget.first_child(), |child| child.next_sibling())
}
