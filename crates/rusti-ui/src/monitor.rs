//! Live Linux counters. No service, timer or GPU client while the page is hidden.
use gtk4::{Box as GtkBox, Label, Orientation, gio, glib, prelude::*};
use rusti_services::metrics::{CpuSample, compute_cpu_percent, parse_proc_stat_cpu};
use std::{
    cell::RefCell,
    fs,
    path::Path,
    rc::Rc,
    time::{Duration, Instant},
};

type Traffic = std::collections::BTreeMap<String, (u64, u64)>;

fn traffic() -> Option<Traffic> {
    let mut result = Traffic::new();
    for line in fs::read_to_string("/proc/net/dev").ok()?.lines().skip(2) {
        let (name, data) = line.split_once(':')?;
        let name = name.trim();
        // Count physical interfaces only, not loopback, tunnels or bridges too.
        if !Path::new("/sys/class/net")
            .join(name)
            .join("device")
            .exists()
        {
            continue;
        }
        let mut fields = data.split_whitespace();
        result.insert(
            name.to_owned(),
            (fields.next()?.parse().ok()?, fields.nth(7)?.parse().ok()?),
        );
    }
    Some(result)
}

fn rates(prev: &Traffic, curr: &Traffic, elapsed: f64) -> Option<(f64, f64)> {
    if elapsed <= 0.0 || prev.len() != curr.len() || curr.is_empty() {
        return None;
    }
    let (mut down, mut up) = (0.0, 0.0);
    for (name, (rx, tx)) in curr {
        let (old_rx, old_tx) = prev.get(name)?;
        down += rx.checked_sub(*old_rx)? as f64;
        up += tx.checked_sub(*old_tx)? as f64;
    }
    Some((down / elapsed, up / elapsed))
}

fn memory(info: &str) -> Option<(u64, u64)> {
    let kib = |key: &str| {
        info.lines()
            .find_map(|line| line.strip_prefix(key))?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()
    };
    let total = kib("MemTotal:")?;
    (total > 0).then_some((total.checked_sub(kib("MemAvailable:")?)?, total))
}

fn read(path: impl AsRef<Path>) -> Option<String> {
    Some(fs::read_to_string(path).ok()?.trim().to_owned())
}

fn temperature() -> Option<String> {
    fs::read_dir("/sys/class/hwmon")
        .ok()?
        .flatten()
        .find_map(|entry| {
            let base = entry.path();
            match read(base.join("name"))?.as_str() {
                "coretemp" | "k10temp" | "zenpower" => {
                    let mc = read(base.join("temp1_input"))?.parse::<i32>().ok()?;
                    Some(format!("{:.0} °C", f64::from(mc) / 1000.0))
                }
                _ => None,
            }
        })
}

fn graphics(root: &Path) -> [Option<String>; 2] {
    let mut cards = [None, None];
    let Ok(entries) = fs::read_dir(root) else {
        return cards;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .strip_prefix("card")
            .and_then(|n| n.parse::<u32>().ok())
            .is_none()
        {
            continue;
        }
        let card = entry.path();
        let device = card.join("device");
        let index = match read(device.join("vendor")).as_deref() {
            Some("0x8086") => 0,
            Some("0x10de") => 1,
            _ => continue,
        };
        // Never open a render node or read NVIDIA engine/clock attributes.
        cards[index] = match read(device.join("power/runtime_status")).as_deref() {
            Some("suspended") => Some("Sleeping".into()),
            Some("active") if index == 0 => read(device.join("gpu_busy_percent"))
                .and_then(|v| v.parse::<u8>().ok())
                .filter(|v| *v <= 100)
                .map(|v| format!("{v}%"))
                .or_else(|| {
                    read(card.join("gt_act_freq_mhz"))?
                        .parse::<u32>()
                        .ok()
                        .map(|mhz| format!("{mhz} MHz"))
                })
                .or_else(|| Some("Active".into())),
            Some("active") => Some("Active".into()),
            _ => None,
        };
    }
    cards
}

fn storage() -> Option<String> {
    let info = gio::File::for_path("/")
        .query_filesystem_info("filesystem::size,filesystem::free", gio::Cancellable::NONE)
        .ok()?;
    let total = info.attribute_uint64("filesystem::size");
    if total == 0 || !info.has_attribute("filesystem::free") {
        return None;
    }
    let used = total.checked_sub(info.attribute_uint64("filesystem::free"))?;
    Some(format!(
        "{:.0}% · {:.0} GiB used",
        100.0 * used as f64 / total as f64,
        used as f64 / 1073741824.0
    ))
}

struct Counters {
    at: Instant,
    cpu: Option<CpuSample>,
    net: Option<Traffic>,
}
const ROWS: [&str; 8] = [
    "CPU",
    "Temperature",
    "Memory",
    "Storage /",
    "Intel GPU",
    "NVIDIA",
    "Download",
    "Upload",
];
fn sample(previous: Option<Counters>) -> (Counters, [Option<String>; ROWS.len()]) {
    let now = Counters {
        at: Instant::now(),
        cpu: read("/proc/stat").and_then(|s| parse_proc_stat_cpu(&s)),
        net: traffic(),
    };
    let cpu = previous
        .as_ref()
        .and_then(|p| Some(format!("{}%", compute_cpu_percent(p.cpu?, now.cpu?))));
    let net = previous.as_ref().and_then(|p| {
        rates(
            p.net.as_ref()?,
            now.net.as_ref()?,
            now.at.duration_since(p.at).as_secs_f64(),
        )
    });
    let speed = |bytes: f64| {
        if bytes >= 1048576.0 {
            format!("{:.1} MiB/s", bytes / 1048576.0)
        } else {
            format!("{:.1} KiB/s", bytes / 1024.0)
        }
    };
    let ram = read("/proc/meminfo")
        .and_then(|s| memory(&s))
        .map(|(used, total)| {
            format!(
                "{:.1} / {:.1} GiB",
                used as f64 / 1048576.0,
                total as f64 / 1048576.0
            )
        });
    let [intel, nvidia] = graphics(Path::new("/sys/class/drm"));
    (
        now,
        [
            cpu,
            temperature(),
            ram,
            storage(),
            intel,
            nvidia,
            net.map(|v| speed(v.0)),
            net.map(|v| speed(v.1)),
        ],
    )
}

pub(crate) fn attach(body: &GtkBox, runtime: tokio::runtime::Handle) {
    let mut values = Vec::new();
    for (title, group) in [
        ("System", &ROWS[..4]),
        ("Graphics", &ROWS[4..6]),
        ("Network", &ROWS[6..]),
    ] {
        let section = GtkBox::new(Orientation::Vertical, 10);
        section.add_css_class("cc-section");
        let title = Label::new(Some(title));
        title.add_css_class("cc-section-title");
        title.set_xalign(0.0);
        section.append(&title);
        for name in group {
            let row = GtkBox::new(Orientation::Horizontal, 8);
            let label = Label::new(Some(name));
            label.add_css_class("cc-toggle-title");
            label.set_hexpand(true);
            label.set_xalign(0.0);
            let value = Label::new(Some("—"));
            value.add_css_class("cc-value");
            row.append(&label);
            row.append(&value);
            section.append(&row);
            values.push(value.downgrade());
        }
        body.append(&section);
    }
    let task = Rc::new(RefCell::new(None::<glib::JoinHandle<()>>));
    let running = task.clone();
    body.connect_map(move |_| {
        if let Some(previous) = running.borrow_mut().take() {
            previous.abort();
        }
        for value in &values {
            if let Some(label) = value.upgrade() {
                label.set_text("—");
            }
        }
        let values = values.clone();
        let runtime = runtime.clone();
        *running.borrow_mut() = Some(glib::MainContext::default().spawn_local(async move {
            let mut last = None;
            loop {
                let Ok((now, rows)) = runtime.spawn_blocking(move || sample(last)).await else {
                    break;
                };
                last = Some(now);
                for (value, row) in values.iter().zip(rows) {
                    let Some(label) = value.upgrade() else { return };
                    label.set_text(row.as_deref().unwrap_or("—"));
                }
                glib::timeout_future(Duration::from_secs(1)).await;
            }
        }));
    });
    body.connect_unmap(move |_| {
        if let Some(handle) = task.borrow_mut().take() {
            handle.abort();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn used_memory_excludes_reclaimable_and_rejects_bad_totals() {
        assert_eq!(
            memory("MemTotal: 8192 kB\nMemAvailable: 3072 kB"),
            Some((5120, 8192))
        );
        assert_eq!(memory("MemTotal: 1 kB\nMemAvailable: 2 kB"), None);
        assert_eq!(memory("MemTotal: 0 kB"), None);
    }

    #[test]
    fn rates_require_two_samples_on_same_physical_interfaces() {
        let first = Traffic::from([("eth0".into(), (10, 20))]);
        let next = Traffic::from([("eth0".into(), (2058, 4116))]);
        assert_eq!(rates(&first, &next, 2.0), Some((1024.0, 2048.0)));
        assert_eq!(rates(&next, &first, 1.0), None);
        assert_eq!(rates(&first, &Traffic::new(), 1.0), None);
        assert_eq!(rates(&first, &next, 0.0), None);
    }

    #[test]
    fn sleeping_gpu_ignores_busy_and_clock_files() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let card = root.path().join("card0");
        fs::create_dir_all(card.join("device/power"))?;
        fs::write(card.join("device/vendor"), "0x10de")?;
        fs::write(card.join("device/power/runtime_status"), "suspended")?;
        fs::write(card.join("device/gpu_busy_percent"), "49")?;
        assert_eq!(graphics(root.path()), [None, Some("Sleeping".into())]);
        fs::write(card.join("device/vendor"), "0x8086")?;
        fs::write(card.join("device/power/runtime_status"), "active")?;
        fs::remove_file(card.join("device/gpu_busy_percent"))?;
        fs::write(card.join("gt_act_freq_mhz"), "350")?;
        assert_eq!(graphics(root.path()), [Some("350 MHz".into()), None]);
        Ok(())
    }
}
