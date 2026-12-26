//! Session-only display controls for the Control Center.
mod backend;
pub(crate) use backend::finish_pending;

use gtk4::{Box as GtkBox, Button, DropDown, Label, Orientation, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use tokio::{runtime::Handle, sync::oneshot};

pub(crate) struct Displays {
    runtime: Handle,
    hint: Label,
    fields: GtkBox,
    decisions: GtkBox,
    epoch: Cell<u64>,
    pending: RefCell<Option<oneshot::Sender<()>>>,
}

fn action(caption: &str) -> Button {
    let b = Button::with_label(caption);
    b.add_css_class("cc-sink-toggle");
    b.set_hexpand(true);
    b
}

impl Displays {
    pub(crate) fn new(runtime: Handle, body: &GtkBox) -> Rc<Self> {
        let hint = Label::builder()
            .wrap(true)
            .xalign(0.)
            .max_width_chars(32)
            .build();
        hint.add_css_class("cc-toggle-sub");
        let fields = GtkBox::new(Orientation::Vertical, 6);
        let decisions = GtkBox::new(Orientation::Horizontal, 6);
        body.append(&hint);
        body.append(&fields);
        body.append(&decisions);
        let page = Rc::new(Self {
            runtime,
            hint,
            fields,
            decisions,
            epoch: Cell::default(),
            pending: RefCell::default(),
        });
        for (caption, accept) in [("Revert", false), ("Keep", true)] {
            let b = action(caption);
            let weak = Rc::downgrade(&page);
            b.connect_clicked(move |_| {
                if let Some(page) = weak.upgrade()
                    && let Some(decision) = page.pending.take()
                {
                    if accept {
                        let _ = decision.send(());
                    }
                    page.decisions.set_sensitive(false);
                    page.hint.set_text("Checking displays…");
                }
            });
            page.decisions.append(&b);
        }
        page.decisions.set_visible(false);
        page
    }

    pub(crate) fn close(&self) {
        self.epoch.set(self.epoch.get().wrapping_add(1));
        // Dropping this sender (including on page destruction) requests rollback.
        self.pending.take();
    }

    pub(crate) fn open(self: &Rc<Self>) {
        self.reload("Changes last for this session only.");
    }

    fn reload(self: &Rc<Self>, message: &'static str) {
        self.close();
        self.fields.set_visible(false);
        self.decisions.set_visible(false);
        self.hint.set_text("Reading displays…");
        let task = self.runtime.spawn(async {
            let layout = backend::load().await?;
            tokio::task::spawn_blocking(move || {
                let saved = layout.recalled();
                (layout, saved)
            })
            .await
            .ok()
        });
        let (weak, epoch) = (Rc::downgrade(self), self.epoch.get());
        glib::spawn_future_local(async move {
            let result = task.await.ok().flatten();
            let Some(page) = weak.upgrade().filter(|p| p.epoch.get() == epoch) else {
                return;
            };
            page.hint.set_text(message);
            page.fields.set_sensitive(true);
            while let Some(child) = page.fields.first_child() {
                page.fields.remove(&child);
            }
            match result {
                Some((layout, saved)) => page.populate(layout, saved),
                None => page.caption(
                    "Controls require Umbriel and one active display, or a laptop and one external display.",
                ),
            }
            page.fields.set_visible(true);
        });
    }

    fn caption(&self, text: &str) {
        let title = Label::builder()
            .label(text)
            .xalign(0.)
            .wrap(true)
            .max_width_chars(32)
            .build();
        title.add_css_class("cc-section-title");
        self.fields.append(&title);
    }

    fn populate(self: &Rc<Self>, layout: backend::Layout, saved: Option<Vec<u32>>) {
        let mut selectors = Vec::new();
        for screen in &layout.screens {
            self.caption(if screen.name.starts_with("eDP-") {
                "Laptop"
            } else {
                &screen.name
            });
            let modes: Vec<_> = screen
                .modes
                .iter()
                .map(|m| {
                    let size = m.replace('x', " × ");
                    if let Some((size, hz)) = size.split_once('@') {
                        format!("{size}  ·  {hz} Hz")
                    } else {
                        size
                    }
                })
                .collect();
            let picker =
                DropDown::from_strings(&modes.iter().map(String::as_str).collect::<Vec<_>>());
            crate::access::label(&picker, &format!("Display mode · {}", screen.name));
            if modes.len() == 1 {
                self.caption(&modes[0]);
            } else {
                self.fields.append(&picker);
            }
            selectors.push(picker);
        }
        let count = selectors.len();
        if count == 2 {
            self.caption("External display relative to laptop");
            let pos = backend::placements(&layout.screens)
                .iter()
                .position(|p| *p == layout.screens[0].pos);
            let mut labels = vec!["Above", "Below", "Left", "Right"];
            if pos.is_none() {
                labels.push("Choose a position");
            }
            let side = DropDown::from_strings(&labels);
            crate::access::label(&side, "External display relative to laptop");
            side.set_selected(pos.unwrap_or(4) as u32);
            self.fields.append(&side);
            selectors.push(side);
        } else if layout.screens[0].modes.len() == 1 {
            return;
        }
        let test = action("Test");
        test.set_sensitive(false);
        let initial: Vec<_> = selectors.iter().map(|p| p.selected()).collect();
        for picker in &selectors {
            let weak = test.downgrade();
            let watched: Vec<_> = selectors.iter().map(|p| p.downgrade()).collect();
            let initial = initial.clone();
            picker.connect_selected_notify(move |_| {
                let selected: Vec<_> = watched
                    .iter()
                    .filter_map(|w| w.upgrade().map(|p| p.selected()))
                    .collect();
                if let Some(test) = weak.upgrade() {
                    test.set_sensitive(
                        selected != initial && selected.get(count).is_none_or(|&n| n < 4),
                    );
                }
            });
        }
        if let Some(saved) = saved {
            for (p, n) in selectors.iter().zip(saved) {
                p.set_selected(n);
            }
            self.caption("Saved profile matched · Test to apply");
        }
        let save = action("Save selection for these displays");
        let choices = selectors.clone();
        let original = layout.clone();
        let weak = Rc::downgrade(self);
        save.connect_clicked(move |_| {
            let Some(page) = weak.upgrade() else { return };
            let picks: Vec<_> = choices.iter().map(|p| p.selected()).collect();
            let epoch = page.epoch.get();
            let original = original.clone();
            page.fields.set_sensitive(false);
            page.hint.set_text("Saving display profile…");
            let task = page
                .runtime
                .spawn_blocking(move || original.remember(&picks));
            let weak = weak.clone();
            glib::spawn_future_local(async move {
                let result = task.await.unwrap_or(Err("Display profile worker failed."));
                if let Some(page) = weak.upgrade().filter(|p| p.epoch.get() == epoch) {
                    page.fields.set_sensitive(true);
                    page.hint.set_text(match result {
                        Ok(()) => "Profile saved. Reconnect and open Displays to recall it.",
                        Err(reason) => reason,
                    });
                }
            });
        });
        self.fields.append(&save);
        let weak = Rc::downgrade(self);
        test.connect_clicked(move |b| {
            if let Some(page) = weak.upgrade() {
                b.set_sensitive(false);
                let picks = selectors[..count]
                    .iter()
                    .map(|p| p.selected() as usize)
                    .collect();
                let side = selectors.get(count).map(|p| p.selected() as usize);
                page.start(layout.clone(), picks, side);
            }
        });
        self.fields.append(&test);
    }

    fn start(self: &Rc<Self>, layout: backend::Layout, picks: Vec<usize>, side: Option<usize>) {
        self.close();
        self.fields.set_visible(false);
        self.hint.set_text("Testing display settings…");
        let (decision, keep) = oneshot::channel();
        let (ready, applied) = oneshot::channel();
        self.pending.replace(Some(decision));
        let task = self.runtime.spawn(layout.trial(picks, side, ready, keep));
        let (weak, epoch) = (Rc::downgrade(self), self.epoch.get());
        glib::spawn_future_local(async move {
            if applied.await.is_ok()
                && let Some(page) = weak.upgrade().filter(|p| p.epoch.get() == epoch)
            {
                page.hint.set_text("Keep for this session? Changes revert after 15 seconds or when you leave this page.");
                page.decisions.set_sensitive(true);
                page.decisions.set_visible(true);
            }
            let message = task
                .await
                .unwrap_or("Test interrupted. Check your displays.");
            if let Some(page) = weak.upgrade().filter(|p| p.epoch.get() == epoch) {
                page.reload(message);
            }
        });
    }
}
