//! Only mapped thumbnails can request frames. Keep the texture out of the
//! measure pass so each new frame leaves button positions and hit areas stable.
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use gtk4::prelude::*;
use gtk4::{
    Align, Box as GtkBox, Button, Image, Label, Orientation, Overlay, Picture, ScrolledWindow, gdk,
    glib,
};
use rusti_umbriel::preview::{Format, Stream};

use crate::model::DockEntry;

#[derive(Default)]
pub(crate) struct Previews {
    allowed: Rc<Cell<bool>>,
    slots: RefCell<Vec<Weak<Slot>>>,
}

// Streams are never retargeted. A scroll-out/re-entry can still reuse the
// same panel and identifier, so a stopped request must also lose its ticket.
struct Request {
    window: String,
    serial: Cell<u64>,
    allowed: Rc<Cell<bool>>,
}

impl Request {
    fn invalidate(&self) {
        self.serial.set(self.serial.get().wrapping_add(1));
    }

    fn accepts(&self, id: &str, ticket: u64) -> bool {
        self.allowed.get() && self.window == id && ticket == self.serial.get()
    }
}

struct Slot {
    request: Rc<Request>,
    panel: glib::WeakRef<Overlay>,
    keep_size: bool,
    picture: glib::WeakRef<Picture>,
    task: RefCell<Option<glib::JoinHandle<()>>>,
}

impl Slot {
    fn stop(&self) {
        self.request.invalidate();
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if let Some(pic) = self.picture.upgrade() {
            pic.set_paintable(gdk::Paintable::NONE);
        }
    }

    fn start(&self) {
        if !self.request.allowed.get() || self.task.borrow().is_some() {
            return;
        }
        let request = self.request.clone();
        let id = request.window.clone();
        let ticket = request.serial.get();
        let picture = self.picture.clone();
        let panel = self.panel.clone();
        let keep_size = self.keep_size;
        let task = glib::MainContext::default().spawn_local(async move {
            // Moving rapidly through rows should not open a connection per key.
            glib::timeout_future(std::time::Duration::from_millis(80)).await;
            if !request.accepts(&id, ticket) {
                return;
            }
            if let Some(stream) = Stream::start(&id) {
                while let Ok(image) = stream.images.recv().await {
                    if !request.accepts(&id, ticket) {
                        return;
                    }
                    if stream.images.is_closed() {
                        break;
                    }
                    let Some(pic) = picture.upgrade().filter(|p| p.is_mapped()) else {
                        break;
                    };
                    let format = match image.format {
                        Format::Bgra => gdk::MemoryFormat::B8g8r8a8Premultiplied,
                        Format::Bgrx => gdk::MemoryFormat::B8g8r8x8,
                        Format::Rgba => gdk::MemoryFormat::R8g8b8a8Premultiplied,
                        Format::Rgbx => gdk::MemoryFormat::R8g8b8x8,
                    };
                    let bytes = glib::Bytes::from_owned(image.pixels);
                    let texture = gdk::MemoryTexture::new(
                        image.width,
                        image.height,
                        format,
                        &bytes,
                        image.width as usize * 4,
                    );
                    // A queued final image may outlive either the target or permission.
                    if !request.accepts(&id, ticket) {
                        return;
                    }
                    if stream.images.is_closed() {
                        break;
                    }
                    pic.set_paintable(Some(&texture));
                }
                // Keep the stop socket until the task ends, even on a static window.
                drop(stream);
            }
            if !request.accepts(&id, ticket) {
                return;
            }
            if let Some(pic) = picture.upgrade() {
                pic.set_paintable(gdk::Paintable::NONE);
            }
            // Leave picker hit areas fixed even if a window is protected.
            if !keep_size && let Some(widget) = panel.upgrade() {
                widget.set_visible(false);
            }
        });
        *self.task.borrow_mut() = Some(task);
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Previews {
    pub(crate) fn set_allowed(&self, allowed: bool) {
        if self.allowed.replace(allowed) && !allowed {
            // Unmap and discard pixels synchronously, including stationary tooltips.
            for slot in self.slots.take().into_iter().filter_map(|s| s.upgrade()) {
                slot.stop();
                if let Some(panel) = slot.panel.upgrade() {
                    panel.set_visible(false);
                }
            }
        }
    }

    pub(crate) fn allowed(&self) -> bool {
        self.allowed.get()
    }

    pub(crate) fn bind_hover(self: &Rc<Self>, button: &Button, entry: &DockEntry) {
        let ids: Vec<_> = entry.windows.iter().take(3).map(|w| w.id.clone()).collect();
        if ids.is_empty() {
            return;
        }
        // GTK may discard the initial motion when replacing a hovered button
        // during reload. Query again after the enter event has been processed.
        let motion = gtk4::EventControllerMotion::new();
        motion.connect_enter(|controller, _, _| {
            let weak = controller.downgrade();
            glib::timeout_add_local_once(std::time::Duration::from_millis(100), move || {
                if let Some(motion) = weak.upgrade().filter(|m| m.contains_pointer())
                    && let Some(widget) = motion.widget()
                {
                    widget.trigger_tooltip_query();
                }
            });
        });
        button.add_controller(motion);
        let policy = Rc::clone(self);
        let current = glib::WeakRef::<GtkBox>::new();
        button.connect_query_tooltip(move |button, _, _, _, tooltip| {
            if !policy.allowed() {
                return false;
            }
            // Motion inside one button must not restart active streams.
            if let Some(col) = current.upgrade().filter(|c| c.is_mapped()) {
                tooltip.set_custom(Some(&col));
                return true;
            }
            let col = GtkBox::new(Orientation::Vertical, 6);
            current.set(Some(&col));
            let name = Label::new(button.tooltip_text().as_deref());
            name.add_css_class("preview-name");
            name.set_max_width_chars(32);
            name.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            col.append(&name);
            let row = GtkBox::new(Orientation::Horizontal, 6);
            let size = if ids.len() == 1 {
                (240, 135)
            } else {
                (156, 90)
            };
            for id in &ids {
                row.append(&policy.panel(id, size));
            }
            col.append(&row);
            tooltip.set_custom(Some(&col));
            true
        });
    }

    pub(crate) fn panel(&self, window: &str, size: (i32, i32)) -> Overlay {
        self.create_panel(window, size, false, None)
    }

    pub(super) fn picker_panel(
        &self,
        window: &str,
        scroll: Option<(&ScrolledWindow, &GtkBox)>,
    ) -> Overlay {
        self.create_panel(window, (120, 68), true, scroll)
    }

    fn create_panel(
        &self,
        window: &str,
        (w, h): (i32, i32),
        keep_size: bool,
        scroll: Option<(&ScrolledWindow, &GtkBox)>,
    ) -> Overlay {
        let panel = Overlay::new();
        panel.add_css_class("rusti-preview");
        panel.set_size_request(w, h);
        panel.set_valign(Align::Center);
        panel.set_overflow(gtk4::Overflow::Hidden);
        panel.set_can_target(false);
        let empty = Image::from_icon_name("window-symbolic");
        empty.set_pixel_size(20);
        empty.add_css_class("dim-label");
        panel.set_child(Some(&empty));
        let pic = Picture::new();
        pic.set_content_fit(gtk4::ContentFit::Contain);
        pic.set_can_shrink(true);
        pic.connect_paintable_notify(move |p| {
            empty.set_opacity(if p.paintable().is_some() { 0.0 } else { 1.0 })
        });
        panel.add_overlay(&pic);
        let slot = Rc::new(Slot {
            request: Rc::new(Request {
                window: window.to_owned(),
                serial: Cell::new(0),
                allowed: self.allowed.clone(),
            }),
            keep_size,
            panel: panel.downgrade(),
            picture: pic.downgrade(),
            task: RefCell::new(None),
        });
        let mut slots = self.slots.borrow_mut();
        slots.retain(|s| s.strong_count() > 0);
        slots.push(Rc::downgrade(&slot));
        drop(slots);
        let on_map = slot.clone();
        if let Some((scroller, rows)) = scroll {
            // GTK maps every child of a viewport, including off-screen buttons.
            let rows = rows.downgrade();
            let adj = scroller.vadjustment();
            let visible = move |adj: &gtk4::Adjustment| {
                let Some(panel) = on_map.panel.upgrade().filter(|p| p.is_mapped()) else {
                    return;
                };
                let Some(bounds) = rows.upgrade().and_then(|r| panel.compute_bounds(&r)) else {
                    return;
                };
                let top = bounds.y() as f64;
                if top + f64::from(bounds.height()) > adj.value()
                    && top < adj.value() + adj.page_size()
                {
                    on_map.start();
                } else {
                    on_map.stop();
                }
            };
            adj.connect_changed(visible.clone());
            adj.connect_value_changed(visible.clone());
            panel.connect_map(move |p| {
                let adj = adj.clone();
                let visible = visible.clone();
                p.add_tick_callback(move |_, _| {
                    visible(&adj);
                    glib::ControlFlow::Break
                });
            });
        } else {
            panel.connect_map(move |_| on_map.start());
        }
        panel.connect_unmap(move |_| slot.stop());
        panel
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_frame_is_invalid_even_after_access_returns() {
        let request = Request {
            window: "42".into(),
            serial: Cell::new(0),
            allowed: Rc::new(Cell::new(true)),
        };
        let old = request.serial.get();
        let delayed = || request.accepts("42", old);
        assert!(delayed());
        request.allowed.set(false);
        assert!(!delayed());
        request.invalidate();
        request.allowed.set(true);
        assert!(!delayed());
        assert!(!request.accepts("43", request.serial.get()));
        assert!(request.accepts("42", request.serial.get()));
    }
}
