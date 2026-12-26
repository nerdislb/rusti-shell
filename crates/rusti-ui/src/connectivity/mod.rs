//! On-demand Control Center pages. Only Tokio tasks talk to the system bus.
mod model;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{Box as GtkBox, Button, Label, Orientation, PasswordEntry, Stack, glib, pango};
use rusti_services::{bluetooth::picker as bt, network::picker as wifi};
use tokio::{runtime::Handle, task::AbortHandle};

use model::{Action, Requests, bluetooth_action, wifi_action};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Page {
    Wifi,
    Bluetooth,
}

enum Request {
    Wifi(wifi::Command),
    Bluetooth(bt::Command),
}
enum Rows {
    Wifi(Vec<wifi::Network>),
    Bluetooth(Vec<bt::Device>),
}

impl Request {
    async fn execute(self) -> Result<Rows, &'static str> {
        match self {
            Self::Wifi(command) => wifi::run(command).await.map(Rows::Wifi),
            Self::Bluetooth(command) => bt::run(command).await.map(Rows::Bluetooth),
        }
    }
}

/// The owner is the popup, not the widget callbacks or the asynchronous results.
pub(crate) struct Picker {
    runtime: Handle,
    stack: glib::WeakRef<Stack>,
    page: Cell<Option<Page>>,
    nearby: Cell<bool>,
    prompting: Cell<bool>,
    requests: RefCell<Requests>,
    task: RefCell<Option<AbortHandle>>,
    scroll: gtk4::ScrolledWindow,
    title: Label,
    scan: Button,
    status: Label,
    body: GtkBox,
}

impl Drop for Picker {
    fn drop(&mut self) {
        if let Some(task) = self.task.get_mut().take() {
            task.abort();
        }
    }
}

fn text(value: &str, class: &str) -> Label {
    let label = Label::new(Some(value));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label.set_ellipsize(pango::EllipsizeMode::End);
    label.set_max_width_chars(24);
    label.add_css_class(class);
    label
}

fn button(value: &str) -> Button {
    let button = Button::with_label(value);
    button.add_css_class("cc-sink-toggle");
    button
}

impl Picker {
    pub(crate) fn new(
        runtime: Handle,
        stack: &Stack,
        wifi: &Button,
        bluetooth: &Button,
    ) -> Rc<Self> {
        let root = GtkBox::new(Orientation::Vertical, 8);
        root.add_css_class("cc-root");
        let header = GtkBox::new(Orientation::Horizontal, 6);
        let back = crate::popup::pages::back_button();
        header.append(&back);
        let title = text("", "cc-heading");
        header.append(&title);
        let scan = button("Search");
        header.append(&scan);
        root.append(&header);
        let status = Label::new(None);
        status.set_wrap(true);
        status.set_max_width_chars(32);
        status.add_css_class("cc-toggle-sub");
        root.append(&status);
        let body = GtkBox::new(Orientation::Vertical, 6);
        let scroll = crate::popup::pages::scrolling_body(&body);
        root.append(&scroll);
        stack.add_named(&root, Some("connections"));
        let picker = Rc::new(Self {
            runtime,
            stack: stack.downgrade(),
            page: Cell::new(None),
            nearby: Cell::new(false),
            prompting: Cell::new(false),
            requests: RefCell::default(),
            task: RefCell::default(),
            scroll,
            title,
            scan,
            status,
            body,
        });
        for (btn, page) in [(wifi, Page::Wifi), (bluetooth, Page::Bluetooth)] {
            picker.bind(btn, move |p| p.open(page));
        }
        picker.bind(&back, |p| {
            p.reset();
            if let Some(stack) = p.stack.upgrade() {
                stack.set_visible_child_name("controls");
            }
        });
        picker.bind(&picker.scan, |p| {
            p.nearby.set(true);
            p.load(true);
        });
        picker
    }

    fn bind(self: &Rc<Self>, button: &Button, action: impl Fn(&Rc<Self>) + 'static) {
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            if let Some(picker) = weak.upgrade() {
                action(&picker);
            }
        });
    }

    fn open(self: &Rc<Self>, page: Page) {
        self.reset();
        self.page.set(Some(page));
        self.title.set_text(match page {
            Page::Wifi => "Wi-Fi networks",
            Page::Bluetooth => "Bluetooth devices",
        });
        self.scan.set_label(if page == Page::Wifi {
            "Rescan"
        } else {
            "Search"
        });
        if let Some(stack) = self.stack.upgrade() {
            stack.set_visible_child_name("connections");
        }
        self.scroll.vadjustment().set_value(0.0);
        self.load(false);
    }

    fn clear(&self) {
        while let Some(child) = self.body.first_child() {
            self.body.remove(&child);
        }
    }

    pub(crate) fn reset(&self) {
        self.page.set(None);
        self.nearby.set(false);
        self.prompting.set(false);
        self.requests.borrow_mut().invalidate();
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.clear();
    }

    pub(crate) fn changed(self: &Rc<Self>, page: Page) {
        if self.page.get() == Some(page)
            && !self.prompting.get()
            && self.requests.borrow_mut().changed()
        {
            self.load(false);
        }
    }

    fn load(self: &Rc<Self>, scan: bool) {
        let request = match (self.page.get(), scan) {
            (Some(Page::Wifi), false) => Request::Wifi(wifi::Command::List),
            (Some(Page::Wifi), true) => Request::Wifi(wifi::Command::Scan),
            (Some(Page::Bluetooth), false) => Request::Bluetooth(bt::Command::List),
            (Some(Page::Bluetooth), true) => Request::Bluetooth(bt::Command::Scan),
            (None, _) => return,
        };
        self.start(request, if scan { "Searching…" } else { "Loading…" });
    }

    fn start(self: &Rc<Self>, request: Request, message: &str) {
        if self.page.get().is_none() || self.task.borrow().is_some() {
            return;
        }
        self.prompting.set(false);
        self.scan.set_sensitive(false);
        self.body.set_sensitive(false);
        self.status.set_text(message);
        let generation = self.requests.borrow_mut().begin();
        let worker = self.runtime.spawn(async move {
            tokio::time::timeout(Duration::from_secs(60), request.execute())
                .await
                .unwrap_or(Err("Timed out. Check the device and try again."))
        });
        self.task.replace(Some(worker.abort_handle()));
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = worker.await.unwrap_or(Err("Request interrupted."));
            let Some(picker) = weak.upgrade() else {
                return;
            };
            let Some(dirty) = picker.requests.borrow_mut().finish(generation) else {
                return;
            };
            picker.task.take();
            picker.clear();
            picker.scan.set_sensitive(true);
            picker.body.set_sensitive(true);
            match result {
                Ok(_) if dirty => picker.load(false),
                Ok(rows) => picker.show(rows),
                Err(message) => {
                    picker.status.set_text(message);
                    let retry = button("Reload list");
                    picker.bind(&retry, |p| p.load(false));
                    picker.body.append(&retry);
                }
            }
        });
    }

    fn show(self: &Rc<Self>, rows: Rows) {
        match rows {
            Rows::Wifi(networks) => {
                for n in networks {
                    let action = wifi_action(n.active, n.supported, n.saved, n.secured);
                    let protection = if n.secured { "Secured" } else { "Open" };
                    let state = if n.active {
                        " · Connected"
                    } else if n.saved {
                        " · Saved"
                    } else {
                        ""
                    };
                    let detail = format!("{}% · {protection}{state}", n.strength);
                    let (_, select) = self.row(&n.name, &detail, action);
                    self.bind(&select, move |p| {
                        let n = n.clone();
                        let name = n.name.clone();
                        let verb = if n.active { "Disconnect" } else { "Connect" };
                        p.confirm(&name, verb, action == Action::Password, move |password| {
                            Request::Wifi(if n.active {
                                wifi::Command::Disconnect(n)
                            } else {
                                wifi::Command::Connect {
                                    network: n,
                                    password,
                                }
                            })
                        });
                    });
                }
            }
            Rows::Bluetooth(devices) => {
                for d in devices {
                    let Some(action) = bluetooth_action(d.paired, d.connected, self.nearby.get())
                    else {
                        continue;
                    };
                    let mut detail = if d.connected {
                        "Connected"
                    } else if d.paired {
                        "Paired"
                    } else {
                        "Nearby"
                    }
                    .to_owned();
                    if let Some(b) = d.battery {
                        detail.push_str(&format!(" · {b}% battery"));
                    }
                    let (row, select) = self.row(&d.name, &detail, action);
                    if d.paired {
                        let forget = Button::from_icon_name("user-trash-symbolic");
                        forget.add_css_class("cc-icon-btn");
                        crate::access::label(&forget, &format!("Forget device · {}", d.name));
                        forget.set_tooltip_text(Some("Forget device"));
                        let device = d.clone();
                        self.bind(&forget, move |p| {
                            let path = device.path.clone();
                            p.confirm(&device.name, "Forget", false, move |_| {
                                Request::Bluetooth(bt::Command::Forget(path))
                            });
                        });
                        row.append(&forget);
                    }
                    self.bind(&select, move |p| {
                        let path = d.path.clone();
                        if action == Action::Pair {
                            p.confirm(&d.name, "Pair", false, move |_| {
                                Request::Bluetooth(bt::Command::Pair(path))
                            });
                        } else if d.connected {
                            p.start(
                                Request::Bluetooth(bt::Command::Disconnect(path)),
                                "Disconnecting…",
                            );
                        } else {
                            p.start(
                                Request::Bluetooth(bt::Command::Connect(path)),
                                "Connecting…",
                            );
                        }
                    });
                }
            }
        }
        self.status.set_text(if self.body.first_child().is_some() {
            ""
        } else if self.page.get() == Some(Page::Bluetooth) {
            "No devices. Use Search to find nearby devices."
        } else {
            "No networks. Try Rescan."
        });
    }

    fn row(&self, name: &str, detail: &str, action: Action) -> (GtkBox, Button) {
        let row = GtkBox::new(Orientation::Horizontal, 4);
        row.add_css_class("cc-section");
        let labels = GtkBox::new(Orientation::Vertical, 2);
        let name_label = text(name, "cc-toggle-title");
        name_label.set_tooltip_text(Some(name));
        labels.append(&name_label);
        labels.append(&text(detail, "cc-toggle-sub"));
        row.append(&labels);
        let select = button(match action {
            Action::Password | Action::Connect => "Connect",
            Action::Disconnect => "Disconnect",
            Action::Pair => "Pair",
            Action::Unsupported => "Unsupported",
        });
        crate::access::label(
            &select,
            &format!("{} · {name}", select.label().unwrap_or_default()),
        );
        select.set_sensitive(action != Action::Unsupported);
        row.append(&select);
        self.body.append(&row);
        (row, select)
    }

    fn confirm(
        self: &Rc<Self>,
        name: &str,
        verb: &str,
        ask: bool,
        request: impl FnOnce(Option<String>) -> Request + 'static,
    ) {
        self.prompting.set(true);
        self.scan.set_sensitive(false);
        self.clear();
        self.status.set_text("");
        let label = Label::new(Some(&format!("{verb}: {name}?")));
        label.set_wrap(true);
        label.set_wrap_mode(pango::WrapMode::WordChar);
        label.set_max_width_chars(30);
        self.body.append(&label);
        let password = PasswordEntry::builder()
            .placeholder_text("Wi-Fi password")
            .build();
        if ask {
            crate::access::label(&password, "Wi-Fi password");
            self.body.append(&password);
            password.grab_focus();
        }
        let buttons = GtkBox::new(Orientation::Horizontal, 6);
        buttons.set_homogeneous(true);
        let cancel = button("Cancel");
        self.bind(&cancel, |p| {
            p.clear();
            p.load(false);
        });
        buttons.append(&cancel);
        let submit = button(verb);
        submit.add_css_class("cc-toggle");
        if ask {
            submit.set_sensitive(false);
            let weak = submit.downgrade();
            password.connect_changed(move |entry| {
                if let Some(b) = weak.upgrade() {
                    b.set_sensitive(!entry.text().is_empty());
                }
            });
            let weak = submit.downgrade();
            password.connect_activate(move |_| {
                if let Some(b) = weak.upgrade()
                    && b.is_sensitive()
                {
                    b.emit_clicked();
                }
            });
        }
        let pending = RefCell::new(Some(request));
        self.bind(&submit, move |p| {
            if let Some(build) = pending.take() {
                let secret = ask.then(|| password.text().to_string());
                password.set_text("");
                p.clear();
                p.start(build(secret), "Working…");
            }
        });
        buttons.append(&submit);
        self.body.append(&buttons);
        self.scroll.vadjustment().set_value(0.0);
    }
}
