//! Read a private snapshot when opening the calendar. No network, alarms or keyring here.
use super::{folders, store};
use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveTime, TimeZone};
use gtk4::{
    Box as Row, Calendar, Label, Orientation, PolicyType, ScrolledWindow, pango, prelude::*,
};
use rustix::fs::{Mode, OFlags, open};
use serde_json::Value;
use std::{fs::File, os::unix::fs::MetadataExt};

pub(super) struct Agenda {
    pub(super) synced: DateTime<Local>,
    events: Vec<Event>,
    names: Vec<String>,
    hidden: std::cell::Cell<u32>,
}
struct Event {
    source: usize,
    first: NaiveDate,
    last: NaiveDate,
    at: Option<NaiveTime>,
    start: Option<i64>,
    title: String,
}
impl Event {
    fn on(&self, day: NaiveDate) -> bool {
        self.first <= day && day <= self.last
    }
}

fn local(seconds: i64) -> Option<DateTime<Local>> {
    (-62135596800..=253402300799)
        .contains(&seconds)
        .then_some(())?;
    Local.timestamp_opt(seconds, 0).single()
}

type Rows = Vec<(Value, Value, String)>;
fn valid_text(text: &str) -> bool {
    !text.trim().is_empty() && text.chars().count() <= 160 && !text.chars().any(char::is_control)
}

fn parse(bytes: &[u8]) -> Option<Agenda> {
    let (stamp, mut groups) = serde_json::from_slice::<(i64, Vec<(String, Rows)>)>(bytes)
        .or_else(|_| {
            serde_json::from_slice::<(i64, Rows)>(bytes)
                .map(|(stamp, rows)| (stamp, vec![("iCloud".into(), rows)]))
        })
        .ok()?;
    // A v1 calendar with no events also decodes as zero groups.
    if groups.is_empty() {
        groups.push(("iCloud".into(), Vec::new()));
    }
    if groups.len() > 32 || groups.iter().map(|g| g.1.len()).sum::<usize>() > 3000 {
        return None;
    }
    let synced = local(stamp)?;
    let mut events = Vec::new();
    let mut names = Vec::new();
    for (source, (name, rows)) in groups.into_iter().enumerate() {
        if !valid_text(&name) {
            return None;
        }
        names.push(name);
        for (a, b, title) in rows {
            if !valid_text(&title) {
                return None;
            }
            // Exclusive end. Keep floating all-day dates independent of the local UTC offset.
            let (first, last, at) = if let Some(start) = a.as_i64() {
                let end = b.as_i64()?;
                if end < start {
                    return None;
                }
                let time = local(start)?;
                (
                    time.date_naive(),
                    local(start.max(end.saturating_sub(1)))?.date_naive(),
                    Some(time.time()),
                )
            } else {
                let first = NaiveDate::parse_from_str(a.as_str()?, "%Y-%m-%d").ok()?;
                let last = NaiveDate::parse_from_str(b.as_str()?, "%Y-%m-%d")
                    .ok()?
                    .pred_opt()?;
                if last < first {
                    return None;
                }
                (first, last, None)
            };
            events.push(Event {
                source,
                first,
                last,
                at,
                start: a.as_i64(),
                title,
            });
        }
    }
    events.sort_by_key(|e| (e.at.is_some(), e.first, e.at));
    Some(Agenda {
        synced,
        events,
        names,
        hidden: Default::default(),
    })
}

pub(super) fn load() -> Option<Agenda> {
    let path = folders::state_dir().join("icloud");
    if !folders::check_directory(&path, false) {
        return None;
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let dir = File::from(open(&path, flags, Mode::empty()).ok()?);
    let meta = dir.metadata().ok()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o777 != 0o700 {
        return None;
    }
    parse(&store::private_bytes(&dir, "agenda.json", 4 * 1024 * 1024).ok()??)
}

// Source order follows the saved selection, never the temporary visibility mask.
fn dot(source: usize) -> gtk4::DrawingArea {
    const COLORS: [[u8; 3]; 8] = [
        [138, 187, 255],
        [129, 210, 165],
        [255, 180, 118],
        [191, 157, 255],
        [250, 140, 166],
        [100, 210, 220],
        [243, 211, 112],
        [215, 166, 133],
    ];
    let [r, g, b] =
        COLORS[source % 8].map(|c| f64::from(c.saturating_sub((source / 8) as u8 * 24)) / 255.0);
    let dot = gtk4::DrawingArea::builder()
        .content_width(8)
        .content_height(8)
        .valign(gtk4::Align::Center)
        .build();
    dot.set_draw_func(move |_, ctx, _, _| {
        ctx.set_source_rgb(r, g, b);
        ctx.arc(4., 4., 4., 0., std::f64::consts::TAU);
        let _ = ctx.fill();
    });
    dot
}

impl Agenda {
    // No names, titles or floating all-day dates in the dock.
    pub(super) fn minutes_until(&self, now: i64) -> Option<i64> {
        if !(0..=3600).contains(&now.saturating_sub(self.synced.timestamp())) {
            return None;
        }
        self.events
            .iter()
            .filter(|e| self.hidden.get() & (1u32 << e.source) == 0)
            .filter_map(|e| e.start)
            .map(|t| t.saturating_sub(now))
            .filter(|delta| (1..=900).contains(delta))
            .min()
            .map(|s| (s + 59) / 60)
    }

    pub(super) fn next(&self, now: DateTime<Local>) -> Option<String> {
        let day = now.date_naive();
        let e = self
            .events
            .iter()
            .filter(|e| match e.start {
                Some(t) => t > now.timestamp(),
                None => e.first > day,
            })
            .min_by_key(|e| (e.first, e.start))?;
        let when =
            e.at.map_or_else(|| "All day".into(), |t| t.format("%H:%M").to_string());
        Some(format!(
            "Next · {} · {}\n{}",
            e.first.format("%a %d %b"),
            when,
            e.title
        ))
    }

    pub(super) fn reset_filters(&self) {
        self.hidden.set(0);
    }

    pub(super) fn keep_filters(&self, previous: &Self) -> bool {
        if self.names != previous.names {
            return false;
        }
        self.hidden.set(previous.hidden.get());
        true
    }

    pub(super) fn attach(&self, view: &std::rc::Rc<super::View>) {
        let root = &view.cloud;
        let heading = Row::new(Orientation::Horizontal, 8);
        heading.add_css_class("reminder-heading");
        let multiple = self.names.len() > 1;
        let buttons = Row::new(Orientation::Vertical, 3);
        if multiple {
            let toggle = gtk4::ToggleButton::builder()
                .label("iCloud ▾")
                .tooltip_text("Show or hide calendars in this view")
                .css_classes(["icloud-filter", "reminder-add"])
                .build();
            heading.append(&toggle);
            let scroll = ScrolledWindow::builder()
                .visible(false)
                .hscrollbar_policy(PolicyType::Never)
                .max_content_height(104)
                .propagate_natural_height(true)
                .child(&buttons)
                .build();
            root.append(&heading);
            root.append(&scroll);
            toggle.connect_toggled(move |b| scroll.set_visible(b.is_active()));
            for (index, name) in self.names.iter().enumerate() {
                let label = Label::builder()
                    .label(name)
                    .ellipsize(pango::EllipsizeMode::End)
                    .max_width_chars(23)
                    .xalign(0.)
                    .build();
                let choice = Row::new(Orientation::Horizontal, 6);
                choice.append(&dot(index));
                choice.append(&label);
                let check = gtk4::CheckButton::builder()
                    .active(true)
                    .child(&choice)
                    .css_classes(["icloud-choice"])
                    .build();
                check.set_tooltip_text(Some(name));
                let weak = std::rc::Rc::downgrade(view);
                check.connect_toggled(move |b| {
                    if let Some(view) = weak.upgrade() {
                        if let Some(data) = view.agenda.borrow().as_ref() {
                            let mask = 1u32 << index;
                            let old = data.hidden.get();
                            data.hidden.set(if b.is_active() {
                                old & !mask
                            } else {
                                old | mask
                            });
                        }
                        view.controller.refresh_countdown();
                        view.render();
                    }
                });
                buttons.append(&check);
            }
        } else {
            heading.append(&Label::new(Some("iCloud")));
            root.append(&heading);
        }
        heading.append(&view.cloud_stamp);
        heading.append(&view.refresh);
        root.append(&view.cloud_list);
        root.set_visible(true);
    }

    fn visible(&self, event: &Event, date: NaiveDate) -> bool {
        self.hidden.get() & (1u32 << event.source) == 0 && event.on(date)
    }

    pub(super) fn render(&self, root: &Row, calendar: &Calendar, date: NaiveDate) {
        while let Some(child) = root.first_child() {
            root.remove(&child);
        }
        for day in 1..=31 {
            if date
                .with_day(day)
                .is_some_and(|d| self.events.iter().any(|e| self.visible(e, d)))
            {
                calendar.mark_day(day);
            }
        }
        let list = Row::new(Orientation::Vertical, 3);
        let mut count = 0;
        for e in self.events.iter().filter(|e| self.visible(e, date)) {
            count += 1;
            if count > 32 {
                continue;
            }
            let row = Row::new(Orientation::Horizontal, 8);
            row.add_css_class("reminder-row");
            row.add_css_class("icloud-row");
            row.append(&dot(e.source));
            let when = match e.at {
                None => "All day".into(),
                Some(_) if date != e.first => "Ongoing".into(),
                Some(t) => t.format("%H:%M").to_string(),
            };
            let at = Label::new(Some(&when));
            at.add_css_class("reminder-time");
            row.append(&at);
            let title = Label::builder()
                .label(&e.title)
                .xalign(0.)
                .hexpand(true)
                .max_width_chars(28)
                .ellipsize(pango::EllipsizeMode::End)
                .build();
            title.set_tooltip_text(Some(&e.title));
            row.append(&title);
            if self.names.len() > 1 {
                let name = &self.names[e.source];
                let badge = Label::builder()
                    .label(name)
                    .max_width_chars(8)
                    .ellipsize(pango::EllipsizeMode::End)
                    .css_classes(["reminder-status"])
                    .build();
                badge.set_tooltip_text(Some(name));
                row.append(&badge);
            }
            list.append(&row);
        }
        if count == 0 {
            let delta = (date - self.synced.naive_utc().date()).num_days();
            let text = if self.hidden.get().count_ones() as usize == self.names.len() {
                "All calendars hidden"
            } else if (-31..93).contains(&delta) {
                "No events"
            } else {
                "Outside synced range"
            };
            root.append(
                &Label::builder()
                    .label(text)
                    .xalign(0.)
                    .css_classes(["reminder-status"])
                    .build(),
            );
        } else {
            if count > 32 {
                list.append(&Label::new(Some(&format!("+ {} more", count - 32))));
            }
            root.append(
                &ScrolledWindow::builder()
                    .hscrollbar_policy(PolicyType::Never)
                    .max_content_height(112)
                    .propagate_natural_height(true)
                    .child(&list)
                    .build(),
            );
        }
        root.set_visible(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countdown_ignores_all_day_hidden_running_and_old_events() {
        let t = 1_800_000_000;
        let bytes = serde_json::to_vec(&serde_json::json!([
            t,
            [
                [
                    "Team",
                    [
                        [t - 10, t + 120, "running"],
                        [t + 961, t + 1500, "later"],
                        ["2027-01-16", "2027-01-17", "all day"]
                    ]
                ],
                ["Home", [[t + 60, t + 90, "first"]]]
            ]
        ]))
        .expect("fixture");
        let a = parse(&bytes).expect("valid");
        assert_eq!(a.minutes_until(t - 1), None);
        assert_eq!(a.minutes_until(t), Some(1));
        a.hidden.set(2);
        assert_eq!(a.minutes_until(t), None);
        a.hidden.set(0);
        assert_eq!(a.minutes_until(t + 60), None);
        assert_eq!(a.minutes_until(t + 61), Some(15));
        assert_eq!(a.minutes_until(t + 961), None);
        let mut a = a;
        a.synced = local(t - 3601).expect("valid");
        assert_eq!(a.minutes_until(t), None);
    }

    #[test]
    fn countdown_crosses_midnight_past_floating_all_day_events() {
        let now = Local
            .with_ymd_and_hms(2026, 12, 27, 23, 50, 0)
            .single()
            .expect("local");
        let t = now.timestamp();
        let data = serde_json::to_vec(&serde_json::json!([
            t,
            [
                ["2026-12-28", "2026-12-29", "All day"],
                [t + 900, t + 1500, "Private meeting"]
            ]
        ]))
        .expect("fixture");
        let a = parse(&data).expect("agenda");
        assert_eq!(a.minutes_until(t), Some(15));
        assert_eq!(a.minutes_until(t + 600), Some(5));
        assert_eq!(a.minutes_until(t + 900), None);
    }

    #[test]
    fn next_start_skips_running_and_compares_all_sources() {
        let day = NaiveDate::from_ymd_opt(2026, 6, 2).expect("day");
        let now = day
            .and_hms_opt(12, 0, 0)
            .expect("noon")
            .and_local_timezone(Local)
            .single()
            .expect("local");
        let t = now.timestamp();
        let bytes = serde_json::to_vec(&serde_json::json!([
            t,
            [
                [
                    "A",
                    [
                        ["2026-06-02", "2026-06-03", "Today"],
                        [t - 1, t + 90, "Running"],
                        [t + 240, t + 240, "Late"]
                    ]
                ],
                [
                    "B",
                    [
                        [t + 60, t + 90, "<Soon>"],
                        ["2026-06-03", "2026-06-04", "Away"]
                    ]
                ]
            ]
        ]))
        .expect("json");
        let data = parse(&bytes).expect("agenda");
        assert!(data.next(now).expect("next").ends_with("12:01\n<Soon>"));
        assert!(
            data.next(now + chrono::Duration::minutes(5))
                .expect("all-day")
                .ends_with("All day\nAway")
        );
        assert!(data.next(now + chrono::Duration::days(1)).is_none());
    }

    #[test]
    fn inclusive_display_days_and_zero_length() {
        let day = NaiveDate::from_ymd_opt(2026, 6, 2).expect("valid date");
        let midnight = day
            .and_hms_opt(0, 0, 0)
            .expect("midnight")
            .and_local_timezone(Local)
            .single()
            .expect("local")
            .timestamp();
        let bytes = serde_json::to_vec(&serde_json::json!([
            midnight,
            [
                [midnight - 60, midnight, "Late"],
                [midnight, midnight, "Now"],
                ["2026-06-01", "2026-06-03", "Away"]
            ]
        ]))
        .expect("json");
        let agenda = parse(&bytes).expect("snapshot");
        let on = |date| {
            agenda
                .events
                .iter()
                .filter(|e| e.on(date))
                .map(|e| e.title.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(on(day.pred_opt().expect("previous")), ["Away", "Late"]);
        assert_eq!(on(day), ["Away", "Now"]);
        assert!(on(day.succ_opt().expect("next")).is_empty());
    }

    #[test]
    fn separate_calendars_keep_same_day_events_and_empty_sources() {
        let data = br#"[42,[["A",[[3,4,"X"]]],["B",[]],["C",[[3,4,"X"]]]]]"#;
        let a = parse(data).expect("multiple calendars");
        assert_eq!(a.events.len(), 2);
        assert!(parse(br#"[42,[["A",[]],["B",[[4,3,"Y"]]]]]"#).is_none());
    }

    #[test]
    fn empty_legacy_snapshot_is_valid() {
        let empty = parse(br#"[42,[]]"#).expect("empty legacy calendar");
        assert_eq!(empty.names, ["iCloud"]);
        assert!(empty.events.is_empty());
    }

    #[test]
    fn invalid_events_reject_the_snapshot() {
        for data in [
            r#"[42,[[3,2,"title"]]]"#,
            r#"[42,[[3,4,"a\nb"]]]"#,
            r#"[42,[["2026-06-02",3,"title"]]]"#,
            r#"[42,[["2026-06-02","2026-06-02","title"]]]"#,
        ] {
            assert!(parse(data.as_bytes()).is_none());
        }
    }
}
