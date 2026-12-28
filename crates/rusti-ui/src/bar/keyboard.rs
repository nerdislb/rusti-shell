//! F6 is an explicit, temporary visit to one output. Do not retain a list
//! of targets: tray, dock and workspace rows can disappear between presses.
use super::*;
use gtk4::{EventControllerKey, Popover, Scale, Widget};
use gtk4_layer_shell::KeyboardMode;

fn collect_targets(root: &Widget, targets: &mut Vec<Widget>, detail_only: bool) {
    if !root.is_mapped()
        || (detail_only && root.has_css_class("ember-face"))
        || !root.can_target()
            && (root.has_css_class("ember-face") || root.has_css_class("ember-detail"))
        || !root.is_sensitive()
        || root.is::<Popover>()
        || root
            .downcast_ref::<Revealer>()
            .is_some_and(|r| !r.reveals_child())
    {
        return;
    }
    if root.is::<Button>() || root.is::<Scale>() {
        targets.push(root.clone());
        return;
    }
    for child in crate::access::children(root) {
        collect_targets(&child, targets, detail_only);
    }
}

fn targets(win: &ApplicationWindow) -> Vec<Widget> {
    let mut list = Vec::new();
    if let Some(root) = win.child() {
        collect_targets(&root, &mut list, win.has_css_class("ember-open"));
    }
    list
}

fn initial_target(list: &[Widget], clock: bool) -> Option<&Widget> {
    list.iter()
        .find(|w| {
            w.has_css_class("ember-current-space")
                || (clock && w.has_css_class("ember-clock-button"))
        })
        .or_else(|| list.first())
}

pub(super) fn focus_card(win: &ApplicationWindow, container: &gtk4::Box, clock: bool) {
    if !win.has_css_class("navigating") {
        return;
    }
    let mut list = Vec::new();
    collect_targets(container.upcast_ref(), &mut list, false);
    if let Some(target) = initial_target(&list, clock) {
        focus(win, target);
    } else if let Some(target) = targets(win).first() {
        focus(win, target);
    } else {
        leave(win);
    }
}

fn focus(win: &ApplicationWindow, target: &Widget) {
    let prior = GtkWindowExt::focus(win);
    if !target.is_focusable() {
        target.add_css_class("bar-key-target");
        target.set_focusable(true);
    }
    win.set_focus_visible(true);
    target.grab_focus();
    if let Some(old) = prior.filter(|old| old != target) {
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
    ember::reveal::prepare_menu(pop);
    let Some(win) = pop
        .root()
        .and_downcast::<ApplicationWindow>()
        .filter(|w| w.has_css_class("navigating"))
    else {
        // A pointer press repaints the dock itself. Mapping the animated
        // popup on that same frame can discard presentation feedback for
        // the shared GTK frame clock. Give the press two frames at 60 Hz.
        // Keyboard grabs and reduced motion stay synchronous.
        if pop.has_css_class("ember-menu") && crate::motion::duration() > 0 {
            let weak = pop.downgrade();
            glib::timeout_add_local_once(std::time::Duration::from_millis(34), move || {
                // Both menu hosts unparent superseded popovers.
                if let Some(menu) = weak
                    .upgrade()
                    .filter(|p| p.parent().is_some_and(|w| w.is_mapped()))
                {
                    menu.popup();
                }
            });
        } else {
            pop.popup();
        }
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
                collect_targets(&child, &mut entries, false);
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
    // A pointer press ends the F6 visit. An expanded card still owns Escape
    // until it closes, just as when it was opened with the pointer.
    let card_active = win.has_css_class("ember-open") && win.is_mapped() && win.is_active();
    win.set_keyboard_mode(if card_active {
        KeyboardMode::Exclusive
    } else {
        KeyboardMode::None
    });
    for target in targets(win) {
        reset_target(&target);
    }
    if let Some(widget) = GtkWindowExt::focus(win) {
        GtkWindowExt::set_focus(win, gtk4::Widget::NONE);
        reset_target(&widget);
    }
}

pub(super) fn attach(win: &ApplicationWindow, tx: &async_channel::Sender<UiAction>) {
    win.connect_unmap(leave);
    // Each output owns at most one pending focus request. A previous
    // calendar visit must never time out a later F6 handoff on the same
    // window, even if the compositor has yet to confirm the new focus.
    let pending = Rc::new(RefCell::new(None::<glib::SourceId>));
    let guard = pending.clone();
    win.connect_css_classes_notify(move |w| {
        if !w.has_css_class("navigating") {
            if let Some(id) = guard.take() {
                id.remove();
            }
        } else if !w.is_active() && guard.borrow().is_none() {
            let weak = w.downgrade();
            let request = guard.clone();
            let id = glib::timeout_add_local_once(std::time::Duration::from_secs(1), move || {
                request.take();
                if let Some(w) = weak.upgrade()
                    && w.has_css_class("navigating")
                    && !w.is_active()
                {
                    leave(&w);
                }
            });
            guard.replace(Some(id));
        }
    });
    win.connect_is_active_notify(move |w| {
        if let Some(id) = pending.take() {
            id.remove();
        }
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
        if key == Key::Escape && win.has_css_class("ember-open") && active_menu(&win).is_none() {
            send_ui_action(&tx, UiAction::DismissCard(win));
            return Stop;
        }
        let mods = mods & gtk4::accelerator_get_default_mod_mask();
        if active_menu(&win).is_some() {
            return Proceed;
        }
        if !win.has_css_class("navigating") {
            // A card opened with the pointer already owns the keyboard.
            // Start at the same row as F6, without skipping it on the first Tab.
            let enter = (mods.is_empty()
                && matches!(
                    key,
                    Key::Tab | Key::ISO_Left_Tab | Key::Left | Key::Right | Key::Up | Key::Down
                ))
                || (mods == gdk::ModifierType::SHIFT_MASK
                    && matches!(key, Key::Tab | Key::ISO_Left_Tab));
            if !enter || !win.has_css_class("ember-open") {
                return Proceed;
            }
            win.add_css_class("navigating");
            if let Some(target) = initial_target(&targets(&win), false) {
                focus(&win, target);
            }
            return Stop;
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
            // The outgoing face is already disabled while the detail fades in.
            if !win.has_css_class("ember-open") {
                leave(&win);
            }
            return Stop;
        }
        let index = list.iter().position(|w| w.is_focus());
        // The range's own key bindings respect direction, step and bounds.
        // Tab and Shift+Tab still move between controls.
        if matches!(key, Key::Left | Key::Right | Key::Up | Key::Down)
            && index.is_some_and(|i| list[i].is::<Scale>())
        {
            return Proceed;
        }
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
                if let Some(button) = index.and_then(|i| list[i].downcast_ref::<Button>()) {
                    if ![
                        "group-toggle",
                        "opens-menu",
                        "multi-window",
                        "keeps-card",
                        "ember-next-page",
                    ]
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

pub(super) fn begin_visit(win: &ApplicationWindow) {
    win.add_css_class("navigating");
    // A mapped layer cannot request focus with OnDemand alone. Give
    // focus back to the compositor immediately after the handoff.
    win.set_keyboard_mode(KeyboardMode::Exclusive);
}

impl BarWindow {
    pub(crate) fn focus_bar(&self, last: bool) -> bool {
        self.restore_focus_row();
        let win = &self.window;
        if !win.is_layer_window() || !win.is_mapped() {
            return false;
        }
        let list = targets(win);
        let Some(target) = (if last { list.last() } else { list.first() }) else {
            return false;
        };
        begin_visit(win);
        focus(win, target);
        true
    }

    pub(crate) fn release_bar(&self) {
        self.remember_keyboard_origin();
        self.collapse_ember();
        leave(&self.window);
    }
}
