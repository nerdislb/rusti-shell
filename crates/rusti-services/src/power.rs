//! UPower `DisplayDevice` battery watcher over the system D-Bus and Linux sysfs battery
//! charge-threshold discovery and explicit updates.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use tokio::sync::watch;
use zbus::fdo::{DBusProxy, PropertiesProxy};
use zbus::names::{BusName, InterfaceName};
use zbus::proxy::CacheProperties;

use crate::{
    BatteryReading, BatteryState, BatteryStatus, ChargeLimitState, DBUS_CALL_TIMEOUT, ServiceEvent,
    decode_name_owner_changed, drop_stream_bounded, next_stream_item, run_cancellable,
    run_cancellable_timeout, send_cancellable, subscribe_name_owner_changed, variant_bool,
    variant_f64, variant_i64, variant_u32,
};

const UPOWER_ROOT: &str = "/org/freedesktop/UPower";
const UPOWER_SERVICE: &str = "org.freedesktop.UPower";
const UPOWER_DISPLAY_DEVICE_PATH: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
const UPOWER_DEVICE_INTERFACE: &str = "org.freedesktop.UPower.Device";

/// Default Linux sysfs power-supply class directory.
pub const DEFAULT_POWER_SUPPLY_ROOT: &str = "/sys/class/power_supply";
/// Minimum charge stop threshold percentage accepted for explicit user changes.
pub const MIN_CHARGE_LIMIT_PERCENT: u8 = 50;
/// Maximum charge stop threshold percentage accepted for explicit user changes.
pub const MAX_CHARGE_LIMIT_PERCENT: u8 = 100;
/// Lower bound for plausible laptop battery power draw / charge rate readings (in watts).
/// Values below 0.05 W (50 mW) would round to `0.0 W` in single-decimal display and are treated
/// as unavailable rather than shown as zero draw.
const MIN_PLAUSIBLE_POWER_DRAW_WATTS: f64 = 0.05;
/// Upper bound for plausible laptop battery power draw / charge rate readings (in watts).
const MAX_PLAUSIBLE_POWER_DRAW_WATTS: f64 = 500.0;

/// Discovered sysfs battery device supporting a hardware charge end/stop threshold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChargeLimitDevice {
    pub name: String,
    pub end_threshold_path: PathBuf,
    pub start_threshold_path: Option<PathBuf>,
    // Class symlinks and attribute names can be reused after hotplug.
    battery_id: (u64, u64),
    end_id: (u64, u64),
}

/// Maps a UPower `Device.State` integer code into [`BatteryStatus`].
#[must_use]
pub fn classify_upower_state(state: u32) -> BatteryStatus {
    match state {
        1 => BatteryStatus::Charging,
        2 => BatteryStatus::Discharging,
        3 => BatteryStatus::Empty,
        4 => BatteryStatus::Full,
        5 => BatteryStatus::PendingCharge,
        6 => BatteryStatus::PendingDischarge,
        _ => BatteryStatus::Unknown,
    }
}

/// Projects UPower `DisplayDevice` properties into an optional [`BatteryState`].
///
/// Returns `None` when `is_present` is `false` (for example on desktop systems without
/// a battery or UPS).
#[must_use]
pub fn project_upower_battery(
    is_present: bool,
    percentage: f64,
    state: u32,
    time_to_empty: i64,
    time_to_full: i64,
) -> Option<BatteryState> {
    project_upower_battery_with_rate(
        is_present,
        percentage,
        state,
        time_to_empty,
        time_to_full,
        None,
    )
}

/// Projects UPower `DisplayDevice` properties including live `EnergyRate` (watts) into an
/// optional [`BatteryState`].
///
/// Non-finite, non-positive, sub-50 mW trickle, or implausibly large `energy_rate_watts` values
/// map honestly to `energy_rate_milliwatts: None`.
#[must_use]
pub fn project_upower_battery_with_rate(
    is_present: bool,
    percentage: f64,
    state: u32,
    time_to_empty: i64,
    time_to_full: i64,
    energy_rate_watts: Option<f64>,
) -> Option<BatteryState> {
    if !is_present {
        return None;
    }

    let percent = if percentage.is_finite() {
        percentage.clamp(0.0, 100.0).round() as u8
    } else {
        0
    };

    let energy_rate_milliwatts = energy_rate_watts.and_then(|watts| {
        if watts.is_finite()
            && (MIN_PLAUSIBLE_POWER_DRAW_WATTS..=MAX_PLAUSIBLE_POWER_DRAW_WATTS).contains(&watts)
        {
            let mw = (watts * 1000.0).round();
            if mw >= 50.0 && mw <= f64::from(u32::MAX) {
                Some(mw as u32)
            } else {
                None
            }
        } else {
            None
        }
    });

    Some(BatteryState {
        percent,
        status: classify_upower_state(state),
        time_to_empty_secs: u64::try_from(time_to_empty).ok().filter(|&secs| secs > 0),
        time_to_full_secs: u64::try_from(time_to_full).ok().filter(|&secs| secs > 0),
        energy_rate_milliwatts,
    })
}

/// Discovers a sysfs battery exposing a hardware charge stop/end threshold under
/// [`DEFAULT_POWER_SUPPLY_ROOT`]. Read-only: never modifies hardware attributes.
#[must_use]
pub fn discover_charge_limit() -> Option<ChargeLimitDevice> {
    discover_charge_limit_in(Path::new(DEFAULT_POWER_SUPPLY_ROOT))
}

/// Discovers a sysfs battery exposing a hardware charge stop/end threshold under `root`.
///
/// Checks present system batteries and prefers the standard kernel
/// `charge_control_end_threshold` attribute over the legacy `charge_stop_threshold` attribute.
/// Read-only: never writes or truncates any file.
#[must_use]
pub fn discover_charge_limit_in(root: &Path) -> Option<ChargeLimitDevice> {
    fs::read_dir(root)
        .ok()?
        .flatten()
        .filter_map(|entry| inspect_charge_limit(&entry.path()).map(|(dev, _, _)| dev))
        .min_by(|a, b| a.name.cmp(&b.name))
}

fn file_id(meta: &fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

fn inspect_charge_limit(dir: &Path) -> Option<(ChargeLimitDevice, u8, Option<u8>)> {
    // Follow the class symlink to identify the underlying battery directory.
    let battery_id = file_id(&dir.metadata().ok()?);
    if !is_system_battery(dir) {
        return None;
    }
    let (end_threshold_path, end_id, end) =
        ["charge_control_end_threshold", "charge_stop_threshold"]
            .into_iter()
            .find_map(|name| {
                let path = dir.join(name);
                if !path.symlink_metadata().ok()?.is_file() {
                    return None;
                }
                let file = fs::File::open(&path).ok()?;
                let id = file_id(&file.metadata().ok()?);
                let percent = parse_sysfs_percent(&std::io::read_to_string(file).ok()?)?;
                (percent > 0).then_some((path, id, percent))
            })?;
    let (start_threshold_path, start) = read_start_threshold(dir).ok()?.unzip();
    let dev = ChargeLimitDevice {
        name: dir.file_name()?.to_str()?.to_owned(),
        end_threshold_path,
        start_threshold_path,
        battery_id,
        end_id,
    };
    Some((dev, end, start))
}

/// Reads the current hardware charge threshold state for `dev` without modifying any file.
#[must_use]
pub fn read_charge_limit_state(dev: &ChargeLimitDevice) -> Option<ChargeLimitState> {
    charge_limit_with_writer(dev).map(|(state, _)| state)
}

fn charge_limit_with_writer(
    dev: &ChargeLimitDevice,
) -> Option<(ChargeLimitState, Option<fs::File>)> {
    let (current, end_threshold_percent, start_threshold_percent) =
        inspect_charge_limit(dev.end_threshold_path.parent()?)?;
    if &current != dev {
        return None;
    }
    // Use this same non-truncating descriptor for the write, never reopen by path.
    let writer = OpenOptions::new()
        .write(true)
        .open(&dev.end_threshold_path)
        .ok();
    let writer = match writer {
        Some(file) => {
            let meta = file.metadata().ok()?;
            if file_id(&meta) != dev.end_id {
                return None;
            }
            (meta.permissions().mode() & 0o222 != 0).then_some(file)
        }
        None => None,
    };
    let state = ChargeLimitState {
        device: dev.name.clone(),
        end_threshold_percent,
        start_threshold_percent,
        writable: writer.is_some(),
    };
    Some((state, writer))
}

/// Writes an explicit user-chosen charge stop threshold (`50..=100`) to `dev` and returns the
/// refreshed hardware [`ChargeLimitState`].
///
/// Refuses read-only attributes, out-of-range values, and limits at or below the current hardware
/// start threshold without silently mutating any other attribute.
pub fn set_charge_limit(dev: &ChargeLimitDevice, percent: u8) -> Result<ChargeLimitState, String> {
    if !(MIN_CHARGE_LIMIT_PERCENT..=MAX_CHARGE_LIMIT_PERCENT).contains(&percent) {
        return Err(format!(
            "charge limit must be between {MIN_CHARGE_LIMIT_PERCENT}% and {MAX_CHARGE_LIMIT_PERCENT}%"
        ));
    }
    let (state, writer) = charge_limit_with_writer(dev)
        .ok_or_else(|| "charge limit device changed or is unavailable".to_owned())?;
    let mut file = writer.ok_or_else(|| "charge limit attribute is read-only".to_owned())?;
    if let Some(start) = state.start_threshold_percent
        && start >= percent
    {
        return Err(format!(
            "charge limit ({percent}%) must exceed current start threshold ({start}%)"
        ));
    }

    let payload = format!("{percent}\n");
    let written = file
        .write(payload.as_bytes())
        .map_err(|err| format!("failed to write charge limit: {err}"))?;
    if written != payload.len() {
        return Err(format!(
            "short write to charge limit attribute ({written}/{} bytes)",
            payload.len()
        ));
    }
    drop(file);

    let updated = read_charge_limit_state(dev)
        .ok_or_else(|| "failed to re-read charge limit after update".to_owned())?;
    if updated.end_threshold_percent != percent {
        return Err(format!(
            "requested charge limit {percent}%, but hardware reported {}%",
            updated.end_threshold_percent
        ));
    }
    Ok(updated)
}

fn is_system_battery(dir: &Path) -> bool {
    fs::read_to_string(dir.join("type"))
        .is_ok_and(|kind| kind.trim().eq_ignore_ascii_case("battery"))
        && optional_attribute(&dir.join("scope"))
            .is_ok_and(|scope| scope.is_none_or(|s| s.trim().eq_ignore_ascii_case("system")))
        && optional_attribute(&dir.join("present"))
            .is_ok_and(|present| present.is_none_or(|s| s.trim() == "1"))
}

// Only a missing directory entry is optional, not a broken link or a failed read.
fn optional_attribute(path: &Path) -> std::io::Result<Option<String>> {
    match path.symlink_metadata() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
        Ok(meta) if meta.is_file() => fs::read_to_string(path).map(Some),
        Ok(_) => Err(std::io::ErrorKind::InvalidData.into()),
    }
}

fn read_start_threshold(dir: &Path) -> std::io::Result<Option<(PathBuf, u8)>> {
    for name in ["charge_control_start_threshold", "charge_start_threshold"] {
        let path = dir.join(name);
        if let Some(raw) = optional_attribute(&path)? {
            let percent = parse_sysfs_percent(&raw).ok_or(std::io::ErrorKind::InvalidData)?;
            return Ok(Some((path, percent)));
        }
    }
    Ok(None)
}

fn parse_sysfs_percent(raw: &str) -> Option<u8> {
    let digits = raw.trim();
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let pct: u8 = digits.parse().ok()?;
    (pct <= 100).then_some(pct)
}

/// Watches UPower's `DisplayDevice` on `system_conn` and publishes [`ServiceEvent::Battery`]
/// updates whenever battery state changes.
///
/// When `org.freedesktop.UPower` is absent on the bus, emits `ServiceEvent::Battery(None)`
/// once and waits quietly on `NameOwnerChanged` or `shutdown`.
pub async fn run_power_watcher(
    system_conn: zbus::Connection,
    tx: async_channel::Sender<ServiceEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    if *shutdown.borrow_and_update() || tx.is_closed() {
        return;
    }

    let mut last_emitted = None;

    let Some(Ok(mut owner_stream)) =
        subscribe_name_owner_changed(&system_conn, UPOWER_SERVICE, &mut shutdown)
            .await
            .map(|res| {
                res.inspect_err(|err| {
                    tracing::warn!(error = %err, "failed to watch UPower bus ownership");
                })
            })
    else {
        let _ = emit_if_changed(&tx, &mut last_emitted, Snapshot::default(), &mut shutdown).await;
        return;
    };

    let props_rule = match zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(UPOWER_SERVICE)
        .path_namespace(UPOWER_ROOT)
        .interface("org.freedesktop.DBus.Properties")
        .member("PropertiesChanged")
        .build()
    {
        Ok(rule) => rule,
        Err(err) => {
            tracing::warn!(error = %err, "failed to construct UPower match rule");
            drop_stream_bounded(owner_stream).await;
            return;
        }
    };

    let Some(Ok(mut props_stream)) = run_cancellable(
        &mut shutdown,
        zbus::MessageStream::for_match_rule(props_rule, &system_conn, None),
    )
    .await
    .map(|res| {
        res.inspect_err(|err| {
            tracing::warn!(error = %err, "failed to subscribe to UPower PropertiesChanged");
        })
    }) else {
        drop_stream_bounded(owner_stream).await;
        return;
    };

    let initial = match is_service_owned(&system_conn, UPOWER_SERVICE, &mut shutdown).await {
        Some(true) => match fetch_battery_state(&system_conn, &mut shutdown).await {
            Some(state) => state,
            None => {
                drop_stream_bounded(props_stream).await;
                drop_stream_bounded(owner_stream).await;
                return;
            }
        },
        Some(false) => Snapshot::default(),
        None => {
            drop_stream_bounded(props_stream).await;
            drop_stream_bounded(owner_stream).await;
            return;
        }
    };

    if !emit_if_changed(&tx, &mut last_emitted, initial, &mut shutdown).await {
        drop_stream_bounded(props_stream).await;
        drop_stream_bounded(owner_stream).await;
        return;
    }

    loop {
        if *shutdown.borrow_and_update() || tx.is_closed() {
            break;
        }

        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            maybe_owner = next_stream_item(&mut owner_stream) => {
                let Some(Ok(msg)) = maybe_owner else {
                    break;
                };
                if let Some((_name, _old_owner, new_owner)) = decode_name_owner_changed(&msg) {
                    let next = if new_owner.is_empty() {
                        Snapshot::default()
                    } else {
                        match fetch_battery_state(&system_conn, &mut shutdown).await {
                            Some(state) => state,
                            None => break,
                        }
                    };
                    if !emit_if_changed(&tx, &mut last_emitted, next, &mut shutdown).await {
                        break;
                    }
                }
            }
            maybe_prop = next_stream_item(&mut props_stream) => {
                let Some(Ok(msg)) = maybe_prop else {
                    break;
                };
                if !matches!(msg.header().path().map(|p|p.as_str()),Some(UPOWER_ROOT | UPOWER_DISPLAY_DEVICE_PATH)) {continue;}
                let Some(next) = fetch_battery_state(&system_conn, &mut shutdown).await else {
                    break;
                };
                if !emit_if_changed(&tx, &mut last_emitted, next, &mut shutdown).await {
                    break;
                }
            }
        }
    }

    drop_stream_bounded(props_stream).await;
    drop_stream_bounded(owner_stream).await;
}

#[derive(Clone, Copy, Default)]
struct Snapshot {
    battery: Option<BatteryState>,
    power: Option<crate::LaptopPower>,
    reading: BatteryReading,
}

async fn emit_if_changed(
    tx: &async_channel::Sender<ServiceEvent>,
    last: &mut Option<Snapshot>,
    next: Snapshot,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    let old = last.replace(next);
    // Never let policy combine a fresh display percentage with a stale power source.
    let previous = old.unwrap_or_default();
    if previous.reading != next.reading
        && !send_cancellable(tx, ServiceEvent::BatteryReading(next.reading), shutdown).await
    {
        return false;
    }
    if old.is_none_or(|s| s.battery != next.battery)
        && !send_cancellable(tx, ServiceEvent::Battery(next.battery), shutdown).await
    {
        return false;
    }
    previous.power == next.power
        || send_cancellable(tx, ServiceEvent::LaptopPower(next.power), shutdown).await
}

async fn is_service_owned(
    conn: &zbus::Connection,
    name: &'static str,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<bool> {
    let dbus =
        match run_cancellable_timeout(shutdown, DBUS_CALL_TIMEOUT, DBusProxy::new(conn)).await? {
            Ok(Ok(proxy)) => proxy,
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "failed to create DBus proxy for UPower check");
                return Some(false);
            }
            Err(_) => {
                tracing::debug!("timed out creating DBus proxy for UPower check");
                return Some(false);
            }
        };
    let Ok(bus_name) = BusName::try_from(name) else {
        return Some(false);
    };
    match run_cancellable_timeout(shutdown, DBUS_CALL_TIMEOUT, dbus.name_has_owner(bus_name))
        .await?
    {
        Ok(Ok(owned)) => Some(owned),
        Ok(Err(err)) => {
            tracing::debug!(error = %err, "failed checking UPower bus ownership");
            Some(false)
        }
        Err(_) => {
            tracing::debug!("timed out checking UPower bus ownership");
            Some(false)
        }
    }
}

async fn fetch_battery_state(
    conn: &zbus::Connection,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<Snapshot> {
    let battery = fetch_display_device(conn, shutdown).await?;
    let source = run_cancellable_timeout(shutdown, DBUS_CALL_TIMEOUT, fetch_power_source(conn))
        .await?
        .ok()
        .flatten();
    let power = source.and_then(|(on_battery, lid)| {
        battery?;
        Some(crate::LaptopPower {
            on_battery,
            lid_closed: lid?,
        })
    });
    let reading = match (source, battery) {
        (Some((false, _)), _) => BatteryReading::Ac,
        (Some((true, _)), Some(b))
            if matches!(b.status, BatteryStatus::Discharging | BatteryStatus::Empty) =>
        {
            BatteryReading::Discharging(b.percent)
        }
        _ => BatteryReading::Unknown,
    };
    Some(Snapshot {
        battery,
        power,
        reading,
    })
}

// A laptop lid is not required for battery warnings.
async fn fetch_power_source(conn: &zbus::Connection) -> Option<(bool, Option<bool>)> {
    let proxy = PropertiesProxy::builder(conn)
        .destination(UPOWER_SERVICE)
        .path(UPOWER_ROOT)
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .ok()?;
    let props = proxy
        .get_all(InterfaceName::try_from(UPOWER_SERVICE).ok()?)
        .await
        .ok()?;
    Some((
        variant_bool(&props, "OnBattery")?,
        variant_bool(&props, "LidIsClosed"),
    ))
}

async fn fetch_display_device(
    conn: &zbus::Connection,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<Option<BatteryState>> {
    let proxy = match run_cancellable_timeout(
        shutdown,
        DBUS_CALL_TIMEOUT,
        PropertiesProxy::builder(conn)
            .destination(UPOWER_SERVICE)
            .path(UPOWER_DISPLAY_DEVICE_PATH)
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .await?
    {
        Ok(Ok(proxy)) => proxy,
        Ok(Err(err)) => {
            tracing::debug!(error = %err, "failed to build UPower PropertiesProxy");
            return Some(None);
        }
        Err(_) => {
            tracing::debug!("timed out building UPower PropertiesProxy");
            return Some(None);
        }
    };

    let Ok(iface) = InterfaceName::try_from(UPOWER_DEVICE_INTERFACE) else {
        return Some(None);
    };

    let props =
        match run_cancellable_timeout(shutdown, DBUS_CALL_TIMEOUT, proxy.get_all(iface)).await? {
            Ok(Ok(props)) => props,
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "UPower DisplayDevice properties unavailable");
                return Some(None);
            }
            Err(_) => {
                tracing::debug!("timed out reading UPower DisplayDevice properties");
                return Some(None);
            }
        };

    let is_present = variant_bool(&props, "IsPresent").unwrap_or(false);
    // Reject missing/sentinel values before the display projection rounds and clamps them.
    let Some(percentage) = variant_f64(&props, "Percentage").filter(|p| (0.0..=100.0).contains(p))
    else {
        return Some(None);
    };
    let state = variant_u32(&props, "State").unwrap_or(0);
    let time_to_empty = variant_i64(&props, "TimeToEmpty").unwrap_or(0);
    let time_to_full = variant_i64(&props, "TimeToFull").unwrap_or(0);
    let energy_rate = variant_f64(&props, "EnergyRate");

    Some(project_upower_battery_with_rate(
        is_present,
        percentage,
        state,
        time_to_empty,
        time_to_full,
        energy_rate,
    ))
}
