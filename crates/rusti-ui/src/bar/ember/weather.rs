//! Optional forecast. No location inference, network request, or timer until
//! a user supplies a forecast point. Only rounded coordinates leave the device.
use super::*;
use rusti_core::config::ForecastLocation;
use serde::Deserialize;

#[derive(Deserialize)]
struct Report {
    current: Current,
    daily: Days,
    #[serde(default)]
    utc_offset_seconds: i32,
    hourly: Option<Hourly>,
}
#[derive(Deserialize)]
struct Hourly {
    time: Vec<String>,
    temperature_2m: Vec<Option<f64>>,
    precipitation_probability: Vec<Option<u8>>,
    weather_code: Vec<Option<u8>>,
    rain: Vec<Option<f64>>,
    showers: Vec<Option<f64>>,
}

#[derive(Clone, Copy, Debug)]
struct Hour {
    end: i64,
    local_hour: u32,
    temp: Option<f64>,
    chance: Option<u8>,
    rain: bool,
}

impl Hourly {
    fn upcoming(&self, offset: i32, now: i64) -> Vec<Hour> {
        use chrono::Timelike;
        self.time
            .iter()
            .enumerate()
            .filter_map(|(i, date)| {
                // The provider returns local ISO times with a single offset for this forecast.
                let stamp = chrono::NaiveDateTime::parse_from_str(date, "%Y-%m-%dT%H:%M").ok()?;
                let end = stamp.and_utc().timestamp() - i64::from(offset);
                if !(1..=21600).contains(&(end - now)) {
                    return None;
                }
                let amount = |items: &[Option<f64>]| {
                    items.get(i).copied().flatten().is_some_and(|mm| mm > 0.)
                };
                let code = self.weather_code.get(i).copied().flatten();
                let rain = matches!(code, Some(51..=57 | 61..=67 | 80..=82))
                    || (amount(&self.rain) || amount(&self.showers))
                        && !matches!(code, Some(71..=77 | 85..=86));
                Some(Hour {
                    end,
                    local_hour: stamp.hour(),
                    temp: self
                        .temperature_2m
                        .get(i)
                        .copied()
                        .flatten()
                        .filter(|v| (-110.0..=70.).contains(v)),
                    chance: self
                        .precipitation_probability
                        .get(i)
                        .copied()
                        .flatten()
                        .filter(|p| *p <= 100),
                    rain,
                })
            })
            .take(6)
            .collect()
    }
}

// Precipitation probabilities refer to the hour ending at each timestamp.
// Require liquid precipitation as well, so a snow forecast never says rain.
fn rain_soon(hours: &[Hour], now: i64, status: Freshness) -> Option<u8> {
    if status != Freshness::Fresh {
        return None;
    }
    hours
        .iter()
        .filter(|h| h.rain && (1..=7200).contains(&(h.end - now)))
        .filter_map(|h| h.chance.filter(|p| *p >= 60))
        .max()
}

#[derive(Deserialize)]
struct Current {
    temperature_2m: f64,
    weather_code: u8,
    is_day: u8,
}
#[derive(Deserialize)]
struct Days {
    time: Vec<String>,
    temperature_2m_min: Vec<f64>,
    temperature_2m_max: Vec<f64>,
    weather_code: Vec<u8>,
}

fn forecast_url(point: &ForecastLocation) -> Option<String> {
    if point.city.trim().is_empty()
        || !(-90.0..=90.0).contains(&point.latitude)
        || !(-180.0..=180.0).contains(&point.longitude)
    {
        return None;
    }
    Some(format!(
        "https://api.open-meteo.com/v1/forecast?latitude={:.2}&longitude={:.2}&current=temperature_2m,weather_code,is_day&hourly=temperature_2m,precipitation_probability,weather_code,rain,showers&daily=weather_code,temperature_2m_max,temperature_2m_min&timezone=auto&forecast_days=4",
        point.latitude, point.longitude
    ))
}

fn fetch(url: String) -> Option<Report> {
    let out = std::process::Command::new("/usr/bin/curl")
        .args([
            "--disable",
            "--silent",
            "--fail",
            "--max-filesize",
            "65536",
            "--max-time",
            "8",
            "--proto",
            "=https",
            &url,
        ])
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.len() > 65536 {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn condition(code: u8, day: bool) -> (&'static str, &'static str) {
    match code {
        0 if !day => ("weather-clear-night-symbolic", "Clear"),
        0 => ("weather-clear-symbolic", "Clear"),
        1 | 2 => ("weather-few-clouds-symbolic", "Partly cloudy"),
        3 => ("weather-overcast-symbolic", "Overcast"),
        45 | 48 => ("weather-fog-symbolic", "Fog"),
        51..=57 => ("weather-showers-scattered-symbolic", "Drizzle"),
        61..=67 | 80..=82 => ("weather-showers-symbolic", "Rain"),
        71..=77 | 85 | 86 => ("weather-snow-symbolic", "Snow"),
        95..=99 => ("weather-storm-symbolic", "Thunderstorms"),
        _ => ("weather-overcast-symbolic", "Weather"),
    }
}

fn set_weather_icon(image: &Image, symbolic: &str) {
    let full = symbolic.strip_suffix("-symbolic").unwrap_or(symbolic);
    let theme = IconTheme::for_display(&image.display());
    image.set_icon_name(Some(if theme.has_icon(full) { full } else { symbolic }));
}

fn chart(view: &GtkBox, hours: &[Hour]) {
    clear_box(view);
    if hours.len() != 6 {
        view.append(&Label::new(Some("Hourly forecast unavailable")));
        return;
    }
    let times = GtkBox::new(Horizontal, 0);
    let degrees = GtkBox::new(Horizontal, 0);
    let probabilities = GtkBox::new(Horizontal, 0);
    for row in [&times, &degrees, &probabilities] {
        row.set_homogeneous(true);
    }
    for hour in hours {
        let when = format!("{:02}:00", hour.local_hour);
        let temp = hour.temp.map_or_else(|| "–".into(), |v| format!("{v:.0}°"));
        let chance = hour.chance.map_or_else(|| "–".into(), |v| format!("{v}%"));
        let rain = Label::new(Some(&chance));
        let hint = format!("{when} · {temp} · Precipitation {chance}");
        rain.set_tooltip_text(Some(&hint));
        access::label(&rain, &hint);
        rain.add_css_class("ember-chance");
        times.append(&Label::new(Some(&when)));
        degrees.append(&Label::new(Some(&temp)));
        probabilities.append(&rain);
    }
    times.add_css_class("ember-hour");
    let values: Vec<_> = hours.iter().map(|h| h.temp).collect();
    let graph = gtk4::DrawingArea::builder()
        .content_height(35)
        .css_classes(["ember-curve"])
        .build();
    let trace = reveal::Trace::default();
    trace.cancel_on_hide(&graph);
    let sweep = trace.clone();
    graph.set_draw_func(move |area, ctx, w, h| {
        // Reveal the original curve without changing readings or joining gaps.
        if sweep.value() < 1. {
            ctx.rectangle(0., 0., f64::from(w) * sweep.value(), f64::from(h));
            ctx.clip();
        }
        let mut min = 70_f64;
        let mut max = -110_f64;
        for &v in values.iter().flatten() {
            min = min.min(v);
            max = max.max(v);
        }
        let c = area.color();
        ctx.set_source_rgba(c.red().into(), c.green().into(), c.blue().into(), 0.94);
        ctx.set_line_width(2.);
        ctx.set_line_cap(gtk4::cairo::LineCap::Round);
        let mut last = None;
        for (i, t) in values.iter().enumerate() {
            let Some(v) = t else {
                last = None;
                continue;
            };
            let x = (i as f64 + 0.5) * f64::from(w) / values.len() as f64;
            let y = f64::from(h) * 0.5
                - (v - (min + max) * 0.5) / (max - min).max(3.) * f64::from(h - 10);
            if let Some((a, b)) = last {
                let mid = (x + a) * 0.5;
                ctx.move_to(a, b);
                ctx.curve_to(mid, b, mid, y, x, y);
                let _ = ctx.stroke();
            }
            ctx.arc(x, y, 2.7, 0., std::f64::consts::TAU);
            let _ = ctx.fill();
            last = Some((x, y));
        }
    });
    view.append(&times);
    view.append(&degrees);
    view.append(&graph);
    // Attach after append: a refresh inside an already open forecast should
    // update in place. The next opening gets one new sweep.
    graph.connect_map(move |area| trace.start(area));
    view.append(&probabilities);
}

// Open-Meteo uses the same fixed offset for hourly and daily ISO dates.
// Only the forecast location decides when its day changes.
fn forecast_date(now: i64, offset: i32) -> Option<chrono::NaiveDate> {
    chrono::DateTime::from_timestamp(now.checked_add(i64::from(offset))?, 0)
        .map(|stamp| stamp.date_naive())
}

fn day_label(date: &str, today: chrono::NaiveDate) -> Option<String> {
    let date = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    match date.cmp(&today) {
        std::cmp::Ordering::Less => None,
        std::cmp::Ordering::Equal => Some("Today".into()),
        std::cmp::Ordering::Greater => Some(crate::reminders::local_date(date, "%a")),
    }
}

fn populate(days: &GtkBox, d: &Days, today: chrono::NaiveDate) {
    let rows = d
        .time
        .iter()
        .zip(&d.weather_code)
        .zip(d.temperature_2m_min.iter().zip(&d.temperature_2m_max));
    for ((date, code), (min, max)) in rows.take(4) {
        let Some(day) = day_label(date, today) else {
            continue;
        };
        let row = GtkBox::new(Horizontal, 12);
        row.append(&Label::builder().label(day).xalign(0.).hexpand(true).build());
        let (icon, hint) = condition(*code, true);
        let image = Image::new();
        image.set_pixel_size(19);
        set_weather_icon(&image, icon);
        access::label(&image, hint);
        row.append(&image);
        row.append(
            &Label::builder()
                .label(format!("{min:.0}°   {max:.0}°"))
                .width_chars(10)
                .xalign(1.)
                .build(),
        );
        days.append(&row);
    }
}

struct Outlook {
    chart: GtkBox,
    badge: Label,
    icon: Image,
    button: Button,
    report: RefCell<Option<(Report, i64)>>,
    next: Cell<i64>,
    days: GtkBox,
    city: String,
    temp: Label,
    big: Image,
    degree: Label,
    now: Label,
}

const REFRESH: i64 = 30 * 60;

#[derive(Debug, PartialEq, Eq)]
enum Freshness {
    Fresh,
    Cached(i64),
    Expired,
}

fn freshness(received: i64, now: i64) -> Freshness {
    let age = now.saturating_sub(received);
    if (0..REFRESH).contains(&age) {
        Freshness::Fresh
    } else if (REFRESH..2 * REFRESH).contains(&age) {
        Freshness::Cached(age / 60)
    } else {
        Freshness::Expired
    }
}

impl Outlook {
    fn update(&self, report: Report, sent: i64) {
        self.report.replace(Some((report, sent)));
        self.next.set(0);
        self.refresh(chrono::Utc::now().timestamp());
    }

    fn refresh(&self, now: i64) {
        let mut stored = self.report.borrow_mut();
        let Some((report, sent)) = stored.as_ref() else {
            return;
        };
        let status = freshness(*sent, now);
        if status == Freshness::Expired {
            stored.take();
            self.unavailable();
            return;
        }
        if status == Freshness::Fresh && (1..=3600).contains(&(self.next.get() - now)) {
            return;
        }
        let offset = report.utc_offset_seconds;
        let hours = report
            .hourly
            .as_ref()
            .map(|h| h.upcoming(offset, now))
            .unwrap_or_default();
        let c = &report.current;
        let (name, state) = condition(c.weather_code, c.is_day != 0);
        let value = format!("{:.0}°", c.temperature_2m);
        let cached = matches!(status, Freshness::Cached(_));
        let caption = match status {
            Freshness::Cached(minutes) => format!("Cached · {minutes}m ago"),
            _ => state.to_owned(),
        };
        let mut hint = format!("{} · {caption} · {value}C", self.city);
        self.now.set_text(&caption);
        self.temp
            .set_text(&format!("{}{value}", if cached { "~" } else { "" }));
        self.degree.set_text(&value);
        set_weather_icon(&self.big, name);
        clear_box(&self.days);
        if let Some(today) = forecast_date(now, offset) {
            populate(&self.days, &report.daily, today);
        }
        chart(&self.chart, &hours);
        // Roll the dates even if the hourly series is missing or incomplete.
        let midnight = now + 86400 - (now + i64::from(offset)).rem_euclid(86400);
        self.next
            .set(hours.first().map_or(midnight, |h| h.end.min(midnight)));
        let raining = matches!(c.weather_code, 51..=57 | 61..=67 | 80..=82 | 95..=99);
        let rain = if raining {
            None
        } else {
            rain_soon(&hours, now, status)
        };
        self.badge.set_visible(rain.is_some());
        if let Some(p) = rain {
            self.badge.set_text(&format!("{p}%"));
            set_weather_icon(&self.icon, "weather-showers-symbolic");
            hint.push_str(&format!(
                " · Rain likely soon · Up to {p}% chance of precipitation"
            ));
        } else {
            set_weather_icon(&self.icon, name);
        }
        self.button.set_tooltip_text(Some(&hint));
        access::label(&self.button, &hint);
    }

    fn unavailable(&self) {
        clear_box(&self.days);
        clear_box(&self.chart);
        self.badge.set_visible(false);
        self.temp.set_text("–");
        self.degree.set_text("");
        self.now.set_text("Forecast unavailable");
        for icon in [&self.big, &self.icon] {
            icon.set_icon_name(Some("network-offline-symbolic"));
        }
        let hint = format!("{} · Forecast unavailable", self.city);
        self.button.set_tooltip_text(Some(&hint));
        access::label(&self.button, &hint);
    }
}

pub(super) struct Forecast {
    view: Rc<Outlook>,
    url: String,
    last: Cell<Option<i64>>,
    task: RefCell<Option<glib::JoinHandle<()>>>,
}
impl Forecast {
    // Use the clock tick (also sent on resume), not an extra polling timer.
    pub(super) fn tick(&self) {
        let now = chrono::Utc::now().timestamp();
        self.view.refresh(now);
        if self
            .last
            .get()
            .is_some_and(|t| freshness(t, now) == Freshness::Fresh)
        {
            return;
        }
        self.last.set(Some(now));
        if let Some(old) = self.task.take() {
            old.abort();
        }
        let weak = Rc::downgrade(&self.view);
        let uri = self.url.clone();
        self.task.replace(Some(glib::spawn_future_local(async move {
            let report = gio::spawn_blocking(move || fetch(uri)).await.ok().flatten();
            if let Some(view) = weak.upgrade() {
                if let Some(report) = report {
                    view.update(report, now);
                } else if view.report.borrow().is_none() {
                    view.unavailable();
                } else {
                    view.refresh(chrono::Utc::now().timestamp());
                }
            }
        })));
    }
}
impl Drop for Forecast {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

pub(super) fn attach(stage: &Rc<Stage>, loc: &ForecastLocation) -> Option<Forecast> {
    let url = forecast_url(loc)?;
    let compact = GtkBox::new(Horizontal, 0);
    let expand = simple_button("", "Forecast", stage.toggle(Kind::Weather));
    expand.add_css_class("opens-menu");
    expand.set_hexpand(true);
    let row = GtkBox::new(Horizontal, 6);
    row.set_halign(Align::Center);
    let icon = Image::from_icon_name("weather-overcast-symbolic");
    icon.set_pixel_size(24);
    row.add_css_class("ember-forecast");
    let temp = Label::new(Some("…"));
    row.append(&icon);
    let readings = GtkBox::new(Vertical, 0);
    readings.set_valign(Align::Center);
    let badge = Label::builder()
        .visible(false)
        .css_classes(["ember-chance"])
        .build();
    readings.append(&temp);
    readings.append(&badge);
    row.append(&readings);
    compact
        .connect_css_classes_notify(move |f| readings.set_visible(!f.has_css_class("symbol-only")));
    expand.set_child(Some(&row));
    compact.append(&expand);
    let detail = GtkBox::new(Vertical, 10);
    detail.add_css_class("ember-desk");
    detail.append(&header(&loc.city, stage.toggle(Kind::Weather)));
    let now = Label::builder()
        .label("Updating…")
        .xalign(0.)
        .css_classes(["ember-muted"])
        .build();
    let hero = GtkBox::new(Horizontal, 7);
    hero.add_css_class("ember-conditions");
    let big = Image::new();
    big.set_pixel_size(30);
    hero.append(&big);
    now.set_hexpand(true);
    now.set_ellipsize(pango::EllipsizeMode::End);
    now.set_max_width_chars(1);
    hero.append(&now);
    let degree = Label::new(None);
    degree.add_css_class("ember-temperature");
    hero.append(&degree);
    detail.append(&hero);
    let chart = GtkBox::new(Vertical, 3);
    chart.add_css_class("ember-hourly");
    let subtitle = Label::builder()
        .label("Hourly · Temperature & precipitation")
        .xalign(0.)
        .css_classes(["ember-muted"])
        .build();
    detail.append(&subtitle);
    detail.append(&chart);
    let days = GtkBox::new(Vertical, 6);
    days.set_vexpand(true);
    detail.append(&days);
    let credit =
        gtk4::LinkButton::with_label("https://open-meteo.com/", "Weather data by Open-Meteo");
    credit.add_css_class("ember-attribution");
    detail.append(&credit);
    stage.add(Kind::Weather, &compact, 76, Some((&detail, 344, 420)));
    let view = Rc::new(Outlook {
        days,
        city: loc.city.clone(),
        temp,
        big,
        degree,
        now,
        chart,
        badge,
        icon,
        button: expand,
        report: RefCell::default(),
        next: Cell::default(),
    });
    let forecast = Forecast {
        view,
        url,
        last: Cell::new(None),
        task: RefCell::default(),
    };
    forecast.tick();
    Some(forecast)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn forecast_endpoint_does_not_transmit_the_label_or_precise_coordinates() {
        let mut point = ForecastLocation {
            city: "Private name".into(),
            latitude: 0.123456,
            longitude: 10.45879,
        };
        let url = forecast_url(&point).expect("valid coordinates");
        assert!(url.contains("latitude=0.12&longitude=10.46&"));
        assert!(!url.contains("Private"));
        point.latitude = f64::NAN;
        assert_eq!(forecast_url(&point), None);
        point.latitude = 0.;
        point.longitude = 181.;
        assert_eq!(forecast_url(&point), None);
    }
    #[test]
    fn rain_windows_exclude_previous_hour_snow_and_missing_data() {
        let h:Hourly=serde_json::from_str(r#"{"time":["2026-12-27T23:00","2026-12-28T00:00","2026-12-28T01:00","2026-12-28T02:00"],"temperature_2m":[2.3,1.9,null,0.5],"weather_code":[63,71,80,61],"precipitation_probability":[95,88,60,85],"rain":[1.1,0,0.1,0.3],"showers":[]}"#).expect("fixture");
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-27T23:12:00+01:00")
            .expect("date")
            .timestamp();
        let mut hours = h.upcoming(3600, now);
        assert_eq!(hours[0].local_hour, 0);
        assert!(!hours[0].rain);
        assert_eq!(hours[1].temp, None);
        assert_eq!(rain_soon(&hours, now, Freshness::Fresh), Some(60));
        assert_eq!(rain_soon(&hours, now, Freshness::Cached(30)), None);
        hours[1].chance = Some(59);
        assert_eq!(rain_soon(&hours, now, Freshness::Fresh), None);
        assert_eq!(rain_soon(&hours, now + 3600, Freshness::Fresh), Some(85));
        assert_eq!(rain_soon(&hours, now + 10800, Freshness::Fresh), None);
    }

    #[test]
    fn midnight_uses_the_forecast_location_even_when_the_pc_is_elsewhere() {
        let utc = chrono::DateTime::parse_from_rfc3339("2026-12-27T22:50:00Z")
            .expect("date")
            .timestamp();
        let before = forecast_date(utc, 3600).expect("Graz");
        let after = forecast_date(utc + 900, 3600).expect("Graz");
        assert_eq!(forecast_date(utc + 900, -18000), Some(before));
        assert_eq!(day_label("2026-12-27", before).as_deref(), Some("Today"));
        assert_eq!(day_label("2026-12-27", after), None);
        assert_eq!(day_label("2026-12-28", after).as_deref(), Some("Today"));
    }

    #[test]
    fn only_a_recent_success_counts_after_suspend_or_a_failed_refresh() {
        let sent = 10000;
        assert_eq!(freshness(sent, sent + 1799), Freshness::Fresh);
        assert_eq!(freshness(sent, sent + 1800), Freshness::Cached(30));
        assert_eq!(freshness(sent, sent + 3599), Freshness::Cached(59));
        assert_eq!(freshness(sent, sent + 3600), Freshness::Expired);
        assert_eq!(freshness(sent, sent - 1), Freshness::Expired);
    }

    #[test]
    fn date_and_nighttime_forecast() {
        let r: Report=serde_json::from_str(r#"{"current":{"temperature_2m":2.5,"weather_code":0,"is_day":0},"daily":{"time":["2026-12-27"],"weather_code":[86],"temperature_2m_min":[-2.0],"temperature_2m_max":[3.0]}}"#).expect("valid midnight forecast");
        assert_eq!(
            condition(r.current.weather_code, r.current.is_day != 0).0,
            "weather-clear-night-symbolic"
        );
        assert_eq!(condition(r.daily.weather_code[0], true).1, "Snow");
    }
}
