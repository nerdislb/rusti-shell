//! One-shot reminders. Share the bar clock; no file watcher or extra timer.
mod agenda;
mod cloud;
pub(crate) mod store;
use crate::launcher::folders;
use chrono::{Datelike, Local, NaiveDate, NaiveTime, TimeZone};
use gtk4::{
    Box as Row, Button, Calendar, Entry, Label, Orientation, PolicyType, ScrolledWindow, glib,
    pango, prelude::*,
};
use rusti_services::notifications::NotificationClient;
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};
use store::{Change, Items};
use tokio::runtime::Handle;

// Match GtkCalendar's language without changing the process locale.
pub(crate) fn local_date(date: NaiveDate, format: &str) -> String {
    glib::DateTime::from_local(
        date.year(),
        date.month() as i32,
        date.day() as i32,
        12,
        0,
        0.,
    )
    .and_then(|d| d.format(format))
    .map(|s| s.to_string())
    .unwrap_or_else(|_| date.format(format).to_string())
}

pub(crate) struct Controller {
    runtime: Handle,
    client: NotificationClient,
    cloud: cloud::State,
    items: RefCell<Items>,
    // Keep acknowledgements across a failed atomic replacement, so a retry
    // in the same process does not send the same notification twice.
    delivered: RefCell<Items>,
    available: Cell<bool>,
    busy: Cell<bool>,
    pending_tick: Cell<bool>,
    refresh_requested: Cell<bool>,
    loaded: Cell<bool>,
    error: Cell<Option<&'static str>>,
    view: RefCell<Weak<View>>,
}

impl Controller {
    pub(crate) fn new(runtime: Handle, client: NotificationClient) -> Rc<Self> {
        let this = Rc::new(Self {
            runtime,
            client,
            cloud: cloud::State::default(),
            items: RefCell::default(),
            delivered: RefCell::default(),
            available: Cell::default(),
            busy: Cell::default(),
            pending_tick: Cell::default(),
            refresh_requested: Cell::default(),
            loaded: Cell::default(),
            error: Cell::default(),
            view: RefCell::default(),
        });
        this.submit(Change::Load);
        this
    }

    pub(crate) fn set_available(self: &Rc<Self>, ready: bool) {
        if !self.available.replace(ready) && ready {
            self.tick();
        }
    }

    pub(crate) fn refresh_schedule(self: &Rc<Self>) {
        if self.busy.get() {
            self.refresh_requested.set(true);
        } else {
            self.submit(Change::Load);
        }
    }

    pub(crate) fn tick(self: &Rc<Self>) {
        if self.busy.get() {
            self.pending_tick.set(true);
            return;
        }
        if !self.loaded.get() {
            self.submit(Change::Load);
        } else if self.available.get()
            && self
                .items
                .borrow()
                .first()
                .is_some_and(|item| item.0 <= Local::now().timestamp())
        {
            self.submit(Change::Due);
        }
    }

    fn submit(self: &Rc<Self>, change: Change) {
        if self.busy.replace(true) {
            return;
        }
        let due = matches!(change, Change::Due);
        let adding = matches!(change, Change::Add(_));
        let original = self.view.borrow().clone();
        if let Some(view) = original.upgrade() {
            view.set_busy(true);
        }
        let client = self.client.clone();
        let runtime = self.runtime.clone();
        let mut delivered = self.delivered.borrow().clone();
        let job = self.runtime.spawn_blocking(move || {
            let result = store::transact(
                &folders::state_dir(),
                change,
                Local::now().timestamp(),
                |item| {
                    delivered.contains(item)
                        || (runtime.block_on(client.reminder(item.1.clone())).is_ok()
                            && delivered.insert(item.clone()))
                },
            );
            (result, delivered)
        });
        let this = self.clone();
        glib::spawn_future_local(async move {
            let result = match job.await {
                Ok((result, mut delivered)) => {
                    if let Ok(update) = &result {
                        delivered.retain(|i| update.items.contains(i));
                    }
                    this.delivered.replace(delivered);
                    result
                }
                Err(_) => Err("Reminder storage unavailable."),
            };
            this.busy.set(false);
            let success = result.is_ok();
            // Validation errors belong to the draft, not to the next date or popup.
            let draft_error = adding && original.upgrade().is_some() && this.loaded.get();
            match result {
                Ok(update) => {
                    this.items.replace(update.items);
                    this.loaded.set(true);
                    this.error.set(update.warning);
                    if adding && let Some(view) = original.upgrade() {
                        view.title.set_text("");
                    }
                }
                Err(msg) => this.error.set(Some(msg)),
            }
            if let Some(view) = this.view.borrow().upgrade() {
                view.render();
            }
            if draft_error && !success {
                this.error.set(None);
            }
            if this.refresh_requested.replace(false) {
                this.refresh_schedule();
            } else if this.pending_tick.replace(false) || (success && !due) {
                this.tick();
            }
        });
    }
}

fn timestamp(date: NaiveDate, time: &str) -> Result<i64, &'static str> {
    let invalid = "Use local time (HH:MM).";
    if time.len() != 5
        || time.as_bytes()[2] != b':'
        || !time
            .bytes()
            .enumerate()
            .all(|(i, b)| i == 2 || b.is_ascii_digit())
    {
        return Err(invalid);
    }
    let time = NaiveTime::parse_from_str(time, "%H:%M").map_err(|_| invalid)?;
    date.and_time(time)
        .and_local_timezone(Local)
        .single()
        .map(|t| t.timestamp())
        .ok_or("Clock change: choose another time.")
}

pub(crate) struct View {
    controller: Rc<Controller>,
    calendar: Calendar,
    agenda: RefCell<Option<Rc<agenda::Agenda>>>,
    cloud: Row,
    cloud_list: Row,
    cloud_stamp: Label,
    refresh: Button,
    heading: Label,
    list: Row,
    scroll: ScrolledWindow,
    add_button: Button,
    time: Entry,
    title: Entry,
    status: Label,
}

impl View {
    pub(crate) fn attach(controller: &Rc<Controller>, root: &Row, calendar: &Calendar) -> Rc<Self> {
        let heading = Label::builder()
            .xalign(0.)
            .css_classes(["reminder-heading"])
            .build();
        let list = Row::new(Orientation::Vertical, 3);
        let scroll = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .max_content_height(110)
            .propagate_natural_height(true)
            .child(&list)
            .build();
        let form = Row::new(Orientation::Horizontal, 6);
        form.add_css_class("reminder-form");
        let time = Entry::builder()
            .width_chars(5)
            .max_width_chars(5)
            .max_length(16)
            .placeholder_text("HH:MM")
            .tooltip_text("Local time (HH:MM)")
            .build();
        let now = Local::now();
        let next = now + chrono::Duration::minutes(15);
        let suggested = if next.date_naive() == now.date_naive() {
            next.format("%H:%M").to_string()
        } else {
            "09:00".into()
        };
        time.set_text(&suggested);
        let title = Entry::builder()
            .width_chars(6)
            .max_width_chars(10)
            .max_length(101)
            .hexpand(true)
            .placeholder_text("Reminder")
            .css_classes(["reminder-title"])
            .build();
        let add = Button::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text("Add reminder")
            .css_classes(["reminder-add"])
            .build();
        crate::access::label(&time, "Reminder time, hours and minutes");
        crate::access::label(&title, "Reminder title");
        crate::access::label(&add, "Add reminder");
        form.append(&time);
        form.append(&title);
        form.append(&add);
        let status = Label::builder()
            .xalign(0.)
            .wrap(true)
            .max_width_chars(30)
            .css_classes(["reminder-status"])
            .build();
        let cloud = Row::new(Orientation::Vertical, 6);
        cloud.set_visible(false);
        root.append(&cloud);
        root.append(&heading);
        root.append(&scroll);
        root.append(&form);
        root.append(&status);
        let view = Rc::new(Self {
            controller: controller.clone(),
            calendar: calendar.clone(),
            agenda: RefCell::default(),
            cloud,
            cloud_list: Row::new(Orientation::Vertical, 0),
            cloud_stamp: Label::builder()
                .hexpand(true)
                .xalign(1.)
                .ellipsize(pango::EllipsizeMode::End)
                .max_width_chars(21)
                .css_classes(["reminder-status"])
                .build(),
            refresh: Button::builder()
                .icon_name("view-refresh-symbolic")
                .tooltip_text("Refresh iCloud calendars")
                .css_classes(["reminder-add", "icloud-refresh"])
                .build(),
            heading,
            list,
            scroll,
            add_button: add.clone(),
            time,
            title,
            status,
        });
        controller.view.replace(Rc::downgrade(&view));
        let weak = Rc::downgrade(&view);
        add.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.add();
            }
        });
        let weak = Rc::downgrade(&view);
        view.title.connect_activate(move |_| {
            if let Some(view) = weak.upgrade() {
                view.add();
            }
        });
        view.time.connect_activate({
            let weak = Rc::downgrade(&view);
            move |_| {
                if let Some(view) = weak.upgrade() {
                    view.title.grab_focus();
                }
            }
        });
        for property in ["day", "month", "year"] {
            let weak = Rc::downgrade(&view);
            calendar.connect_notify_local(Some(property), move |_, _| {
                if let Some(view) = weak.upgrade() {
                    view.render();
                }
            });
        }
        view.render();
        let weak = Rc::downgrade(controller);
        crate::access::label(&view.refresh, "Refresh iCloud calendars");
        view.refresh.connect_clicked(move |_| {
            if let Some(controller) = weak.upgrade() {
                controller.refresh_agenda();
            }
        });
        controller.load_agenda();
        view
    }

    fn date(&self) -> Option<NaiveDate> {
        let date = self.calendar.date();
        NaiveDate::from_ymd_opt(date.year(), date.month() as u32, date.day_of_month() as u32)
    }

    fn add(&self) {
        let Some(date) = self.date() else {
            return;
        };
        match timestamp(date, self.time.text().trim()) {
            Ok(at) => self
                .controller
                .submit(Change::Add((at, self.title.text().trim().into()))),
            Err(msg) => self.message(Some(msg)),
        }
    }

    fn message(&self, text: Option<&str>) {
        self.status.set_text(text.unwrap_or_default());
        self.status.set_visible(text.is_some());
    }
    fn set_busy(&self, busy: bool) {
        // Disabling a focused GtkText's parent during activate skips focus-out.
        self.time.set_editable(!busy);
        self.title.set_editable(!busy);
        self.add_button.set_sensitive(!busy);
        self.list.set_sensitive(!busy);
    }

    fn render(&self) {
        let Some(date) = self.date() else {
            return;
        };
        self.heading
            .set_text(&format!("Reminders  ·  {}", local_date(date, "%a, %d %b")));
        self.calendar.clear_marks();
        if let Some(data) = self.agenda.borrow().as_ref() {
            data.render(&self.cloud_list, &self.calendar, date);
        }
        while let Some(row) = self.list.first_child() {
            self.list.remove(&row);
        }
        for item in self.controller.items.borrow().iter() {
            let Some(local) = Local.timestamp_opt(item.0, 0).single() else {
                continue;
            };
            if (local.year(), local.month()) != (date.year(), date.month()) {
                continue;
            }
            self.calendar.mark_day(local.day());
            if local.day() != date.day() {
                continue;
            }
            let row = Row::new(Orientation::Horizontal, 8);
            row.add_css_class("reminder-row");
            let at = Label::new(Some(&local.format("%H:%M").to_string()));
            at.add_css_class("reminder-time");
            let label = Label::builder()
                .label(&item.1)
                .xalign(0.)
                .hexpand(true)
                .max_width_chars(15)
                .ellipsize(pango::EllipsizeMode::End)
                .build();
            label.set_tooltip_text(Some(&item.1));
            let remove = Button::builder()
                .icon_name("window-close-symbolic")
                .tooltip_text("Delete reminder")
                .css_classes(["reminder-remove"])
                .build();
            crate::access::label(
                &remove,
                &format!("Delete reminder · {} · {}", at.text(), item.1),
            );
            let item = item.clone();
            let controller = self.controller.clone();
            remove.connect_clicked(move |_| controller.submit(Change::Remove(item.clone())));
            row.append(&at);
            row.append(&label);
            row.append(&remove);
            self.list.append(&row);
        }
        self.scroll.set_visible(self.list.first_child().is_some());
        self.set_busy(self.controller.busy.get());
        self.message(self.controller.error.get());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_local_24_hour_minutes() {
        let date = NaiveDate::from_ymd_opt(2028, 2, 29).expect("leap day");
        let stamp = timestamp(date, "12:45").expect("noon");
        let local = Local.timestamp_opt(stamp, 0).single().expect("local");
        assert_eq!(local.date_naive(), date);
        assert_eq!(local.format("%H:%M").to_string(), "12:45");
        for text in ["24:00", "12:60", "9:00", "00-10", "09:05:01", "11:xx", ""] {
            assert!(timestamp(date, text).is_err());
        }
    }
}
