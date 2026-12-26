//! F6 is an explicit, temporary visit to one output. Do not retain a list
//! of buttons: tray, dock and workspace rows can disappear between presses.
use super::*;
use gtk4::{EventControllerKey, Popover};
use gtk4_layer_shell::KeyboardMode;

fn buttons(root: &gtk4::Widget, targets: &mut Vec<Button>) {
    if !root.is_mapped()
        || !root.is_sensitive()
        || root.is::<Popover>()
        || root
            .downcast_ref::<Revealer>()
            .is_some_and(|r| !r.reveals_child())
    {
        return;
    }
    if let Some(b) = root.downcast_ref::<Button>() {
        targets.push(b.clone());
        return;
    }
    for child in crate::access::children(root) {
        buttons(&child, targets);
    }
}

fn targets(win: &ApplicationWindow) -> Vec<Button> {
    let mut list = Vec::new();
    if let Some(root) = win.child() {
        buttons(&root, &mut list);
    }
    list
}

fn focus(win: &ApplicationWindow, target: &Button) {
    let prior = GtkWindowExt::focus(win);
    if !target.is_focusable() {
        target.add_css_class("bar-key-target");
        target.set_focusable(true);
    }
    win.set_focus_visible(true);
    target.grab_focus();
    if let Some(old) = prior.filter(|old| old != target.upcast_ref::<gtk4::Widget>()) {
        reset_target(&old);
    }
}

fn reset_target(w: &impl IsA<gtk4::Widget>) {
    if w.has_css_class("bar-key-target") {
        w.remove_css_class("bar-key-target");
        w.set_focusable(false);
    }
}

fn active_menu(win: &ApplicationWindow) -> Option<Popover> {
    GtkWindowExt::focus(win)?
        .ancestor(Popover::static_type())
        .and_downcast::<Popover>()
}

/// Umbriel can return focus to the previous client on a new popup grab.
/// In keyboard mode keep the existing seat and only move GTK focus.
pub(crate) fn show_menu(pop: &Popover) {
    let Some(win) = pop
        .root()
        .and_downcast::<ApplicationWindow>()
        .filter(|w| w.has_css_class("navigating"))
    else {
        pop.popup();
        return;
    };
    let anchor = GtkWindowExt::focus(&win).as_ref().map(|w| w.downgrade());
    let owner = win.downgrade();
    pop.set_autohide(false);
    // A native popover is its own event surface. The parent layer does not
    // receive its Tab key until GTK has already moved focus out.
    let keys = EventControllerKey::new();
    keys.set_propagation_phase(PropagationPhase::Capture);
    keys.connect_key_pressed(|ctrl, key, _, mods| {
        use gdk::Key;
        use glib::Propagation::{Proceed, Stop};
        let Some(menu) = ctrl.widget().and_downcast::<Popover>() else {
            return Proceed;
        };
        let mods = mods & gtk4::accelerator_get_default_mod_mask();
        if key == Key::Escape {
            menu.popdown();
            return Stop;
        }
        // Non-grabbing popovers must not tab out into the layer behind them.
        if matches!(key, Key::Tab | Key::ISO_Left_Tab)
            && (mods.is_empty() || mods == gdk::ModifierType::SHIFT_MASK)
        {
            let mut entries = Vec::new();
            if let Some(child) = menu.child() {
                buttons(&child, &mut entries);
            }
            let n = entries.len();
            if n == 0 {
                menu.popdown();
            } else {
                let i = entries
                    .iter()
                    .position(|b| b.has_focus())
                    .unwrap_or_default();
                let back = key == Key::ISO_Left_Tab || !mods.is_empty();
                entries[if back { (i + n - 1) % n } else { (i + 1) % n }].grab_focus();
            }
            return Stop;
        }
        Proceed
    });
    pop.add_controller(keys);
    pop.connect_closed(move |_| {
        if let Some(win) = owner.upgrade().filter(|w| w.has_css_class("navigating"))
            && let Some(anchor) = anchor
                .as_ref()
                .and_then(|a| a.upgrade())
                .filter(|a| a.is_mapped() && a.is_sensitive())
        {
            win.set_focus_visible(true);
            anchor.grab_focus();
        }
    });
    pop.popup();
    win.set_focus_visible(true);
    if !pop.child_focus(gtk4::DirectionType::TabForward) {
        pop.popdown();
    }
}

fn leave(win: &ApplicationWindow) {
    if !win.has_css_class("navigating") {
        return;
    }
    let menu = active_menu(win);
    win.remove_css_class("navigating");
    if let Some(pop) = menu {
        pop.popdown();
    }
    win.set_keyboard_mode(KeyboardMode::None);
    for button in targets(win) {
        reset_target(&button);
    }
    if let Some(widget) = GtkWindowExt::focus(win) {
        GtkWindowExt::set_focus(win, gtk4::Widget::NONE);
        reset_target(&widget);
    }
}

pub(super) fn attach(win: &ApplicationWindow, tx: &async_channel::Sender<UiAction>) {
    win.connect_unmap(leave);
    win.connect_is_active_notify(|w| {
        if !w.is_active() {
            leave(w);
        } else if w.has_css_class("navigating") {
            w.set_keyboard_mode(KeyboardMode::OnDemand);
        }
    });
    let click = GestureClick::new();
    click.set_button(0);
    click.set_propagation_phase(PropagationPhase::Capture);
    click.connect_pressed(|gesture, _, _, _| {
        if let Some(win) = gesture.widget().and_downcast::<ApplicationWindow>() {
            leave(&win);
        }
    });
    win.add_controller(click);
    let keys = EventControllerKey::new();
    keys.set_propagation_phase(PropagationPhase::Capture);
    let tx = tx.clone();
    keys.connect_key_pressed(move |control, key, _, mods| {
        use gdk::Key;
        use glib::Propagation::{Proceed, Stop};
        let Some(win) = control.widget().and_downcast::<ApplicationWindow>() else {
            return Proceed;
        };
        if !win.has_css_class("navigating") {
            return Proceed;
        }
        let mods = mods & gtk4::accelerator_get_default_mod_mask();
        if active_menu(&win).is_some() {
            return Proceed;
        }
        if key == Key::Escape
            || (key == Key::F6 && (mods.is_empty() || mods == gdk::ModifierType::SHIFT_MASK))
        {
            leave(&win);
            if key == Key::F6 {
                send_ui_action(&tx, UiAction::ToggleControlCenter);
            }
            return Stop;
        }
        let list = targets(&win);
        if list.is_empty() {
            leave(&win);
            return Stop;
        }
        let index = list.iter().position(|b| b.is_focus());
        let next = match (key, mods) {
            (Key::Tab | Key::ISO_Left_Tab, gdk::ModifierType::SHIFT_MASK) => {
                index.unwrap_or(0).checked_sub(1).unwrap_or(list.len() - 1)
            }
            (_, m) if !m.is_empty() => return Proceed,
            (Key::Down | Key::Right | Key::Tab, _) => index.map_or(0, |i| (i + 1) % list.len()),
            (Key::Up | Key::Left | Key::ISO_Left_Tab, _) => {
                index.unwrap_or(0).checked_sub(1).unwrap_or(list.len() - 1)
            }
            (Key::Home, _) => 0,
            (Key::End, _) => list.len() - 1,
            (Key::Return | Key::KP_Enter | Key::space, _) => {
                // A stale selection must never activate a replacement row.
                if let Some(i) = index {
                    let button = &list[i];
                    if !["group-toggle", "opens-menu", "multi-window"]
                        .iter()
                        .any(|name| button.has_css_class(name))
                    {
                        leave(&win);
                    }
                    button.emit_clicked();
                }
                return Stop;
            }
            _ => return Proceed,
        };
        focus(&win, &list[next]);
        Stop
    });
    win.add_controller(keys);
}

pub(super) fn context_menu(button: &Button, open: impl Fn(gtk4::Widget) + 'static) {
    button.update_property(&[gtk4::accessible::Property::KeyShortcuts("Shift+F10 Menu")]);
    let key = EventControllerKey::new();
    key.connect_key_pressed(move |control, k, _, mods| {
        let mods = mods & gtk4::accelerator_get_default_mod_mask();
        if ((k == gdk::Key::Menu && mods.is_empty())
            || (k == gdk::Key::F10 && mods == gdk::ModifierType::SHIFT_MASK))
            && let Some(anchor) = control.widget().filter(|w| w.has_focus() && w.is_mapped())
        {
            open(anchor);
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    button.add_controller(key);
}

impl BarWindow {
    pub(crate) fn focus_bar(&self, last: bool) -> bool {
        let win = &self.window;
        if !win.is_layer_window() || !win.is_mapped() {
            return false;
        }
        let list = targets(win);
        let Some(button) = (if last { list.last() } else { list.first() }) else {
            return false;
        };
        win.add_css_class("navigating");
        // A mapped layer cannot request focus with OnDemand alone. Give
        // focus back to the compositor immediately after the handoff.
        win.set_keyboard_mode(KeyboardMode::Exclusive);
        let pending = win.downgrade();
        glib::timeout_add_local_once(std::time::Duration::from_secs(1), move || {
            if let Some(w) = pending.upgrade()
                && w.has_css_class("navigating")
                && !w.is_active()
            {
                leave(&w);
            }
        });
        focus(win, button);
        true
    }

    pub(crate) fn release_bar(&self) {
        leave(&self.window);
    }
}
