//! Clip a native menu at its final text size. GTK and the compositor keep the
//! original focus, scrolling, popup grab and input surface for the entire visit.
use super::*;
use gtk4::{graphene, gsk, subclass::prelude::*};

// A short paint-only pass. No timeout or hidden widget keeps a clock alive.
// The drawing function reads progress; labels and hit areas never interpolate.
#[derive(Clone, Default)]
pub(super) struct Trace {
    progress: Rc<Cell<Option<f64>>>,
    tick: Rc<Cell<Option<gtk4::TickCallbackId>>>,
}

impl Trace {
    pub(super) fn cancel_on_hide(&self, area: &gtk4::DrawingArea) {
        let hidden = self.clone();
        area.connect_unmap(move |_| hidden.finish());
    }

    pub(super) fn finish(&self) {
        if let Some(tick) = self.tick.take() {
            tick.remove();
        }
        self.progress.set(None);
    }

    pub(super) fn value(&self) -> f64 {
        self.progress.get().unwrap_or(1.)
    }

    pub(super) fn start(&self, area: &gtk4::DrawingArea) {
        self.finish();
        let ms = crate::motion::duration();
        let Some(clock) = area
            .frame_clock()
            .filter(|_| ms != 0 && !crate::motion::calm() && area.is_mapped())
        else {
            return;
        };
        let start = clock.frame_time();
        let length = 2000. * f64::from(ms);
        let amount = crate::motion::strength();
        let trace = self.clone();
        self.progress.set(Some(1. - amount));
        area.queue_draw();
        self.tick
            .set(Some(area.add_tick_callback(move |view, clock| {
                let t = (clock.frame_time() - start) as f64 / length;
                view.queue_draw();
                if t >= 1. || crate::motion::duration() == 0 {
                    trace.tick.take();
                    trace.progress.set(None);
                    return glib::ControlFlow::Break;
                }
                // Smoothstep, so the trace still has travel left once the card
                // has opened far enough for the line to become visible.
                let t = t.clamp(0., 1.);
                trace
                    .progress
                    .set(Some(1. - amount * (1. - t * t * (3. - 2. * t))));
                glib::ControlFlow::Continue
            })));
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Reveal {
        pub clip: Cell<Option<graphene::Rect>>,
        pub offset: Cell<f32>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Reveal {
        const NAME: &'static str = "RustiMenuReveal";
        type Type = super::Reveal;
        type ParentType = GtkBox;
    }

    impl ObjectImpl for Reveal {}
    impl BoxImpl for Reveal {}
    impl WidgetImpl for Reveal {
        fn snapshot(&self, snapshot: &gtk4::Snapshot) {
            if let Some(bounds) = self.clip.get() {
                let radius = 20f32.min(bounds.height() * 0.5).min(bounds.width() * 0.5);
                snapshot.push_rounded_clip(&gsk::RoundedRect::from_rect(bounds, radius));
                snapshot.save();
                snapshot.translate(&graphene::Point::new(0., self.offset.get()));
                self.parent_snapshot(snapshot);
                snapshot.restore();
                snapshot.pop();
            } else {
                self.parent_snapshot(snapshot);
            }
        }
    }
}

glib::wrapper! {
    pub struct Reveal(ObjectSubclass<imp::Reveal>)
        @extends GtkBox, gtk4::Widget,
        @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget, gtk4::Orientable;
}

impl Reveal {
    fn new(child: &impl IsA<gtk4::Widget>) -> Self {
        let view: Self = glib::Object::builder()
            .property("orientation", Vertical)
            .build();
        child.set_vexpand(true);
        view.append(child);
        view
    }

    pub(super) fn slide(&self, offset: f32) {
        if self.imp().offset.replace(offset) != offset {
            self.queue_draw();
        }
    }

    pub(super) fn clip(&self, bounds: Option<graphene::Rect>) {
        if self.imp().clip.replace(bounds) != bounds {
            self.queue_draw();
        }
    }
}

// Install before map, never reparent a focused entry or a live scroller.
pub(crate) fn prepare_panel(window: &ApplicationWindow) {
    if let Some(child) = window.child().filter(|w| !w.is::<Reveal>()) {
        window.set_child(gtk4::Widget::NONE);
        window.set_child(Some(&Reveal::new(&child)));
    }
}

// These are compositor-managed popovers, not layer windows. Reveal their
// contents from the icon while leaving the native dismissal grab untouched.
pub(crate) fn prepare_menu(menu: &gtk4::Popover) {
    if !menu
        .parent()
        .is_some_and(|p| p.has_css_class("ember-stage"))
    {
        return;
    }
    let Some(child) = menu.child() else { return };
    menu.add_css_class("ember-menu");
    menu.set_child(gtk4::Widget::NONE);
    child.add_css_class("ember-menu-body");
    let view = Reveal::new(&child);
    menu.set_child(Some(&view));
    let ms = crate::motion::duration();
    if ms == 0 {
        return;
    }
    view.set_opacity(0.);
    view.set_can_target(false);
    let calm = crate::motion::calm();
    let length = if calm { 1000. } else { 2000. };
    let start = Cell::new(None);
    view.add_tick_callback(move |view, clock| {
        let now = clock.frame_time();
        let first = start.get().unwrap_or(now);
        start.set(Some(first));
        let t = (now - first) as f64 / (length * f64::from(ms));
        if t >= 1. || crate::motion::duration() == 0 {
            view.clip(None);
            view.set_opacity(1.);
            view.set_can_target(true);
            return glib::ControlFlow::Break;
        }
        let p = stage::ease(t, true) as f32;
        let (w, h) = (view.width() as f32, view.height() as f32);
        if !calm {
            // Finish widening within the bottom padding, before revealing
            // any icon/text pair. Grow vertically as one full-width row.
            let width = w.min(34.) + (w - 34.).max(0.) * (p / 0.30).min(1.);
            let height = if p < 0.30 {
                p * 20.
            } else {
                6. + (h - 6.) * (p - 0.30) / 0.70
            };
            view.clip(Some(graphene::Rect::new(
                (w - width) * 0.5,
                h - height,
                width,
                height,
            )));
        }
        view.set_can_target(p > 0.72);
        view.set_opacity(f64::from((p * 1.6).min(1.)));
        glib::ControlFlow::Continue
    });
}
