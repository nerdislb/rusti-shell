//! BlueZ Bluetooth adapter and connected-device backend over the system D-Bus.

pub mod picker;

use std::collections::HashMap;
use std::time::Duration;

use tokio::sync::watch;
use zbus::fdo::{DBusProxy, ManagedObjects, ObjectManagerProxy, PropertiesProxy};
use zbus::names::{BusName, InterfaceName};
use zbus::proxy::CacheProperties;
use zbus::{OwnedObjectPath, OwnedVariant, Variant};

use crate::{
    BluetoothDevice, BluetoothDeviceKind, BluetoothState, DBUS_CALL_TIMEOUT, DBUS_METHOD_TIMEOUT,
    ServiceEvent, decode_name_owner_changed, drop_stream_bounded, next_stream_item,
    run_cancellable, run_cancellable_timeout, send_cancellable, subscribe_name_owner_changed,
    variant_bool, variant_non_empty_string, variant_object_path, variant_str, variant_u8,
};

const BLUEZ_SERVICE: &str = "org.bluez";
const BLUEZ_ROOT_PATH: &str = "/";
const BLUEZ_PATH_NAMESPACE: &str = "/org/bluez";
const BLUEZ_ADAPTER_INTERFACE: &str = "org.bluez.Adapter1";
const BLUEZ_DEVICE_INTERFACE: &str = "org.bluez.Device1";
const BLUEZ_BATTERY_INTERFACE: &str = "org.bluez.Battery1";
const SIGNAL_DEBOUNCE: Duration = Duration::from_millis(50);

const HEADSET_UUID_PREFIXES: &[&str] = &[
    "00001108-", // Headset (HSP)
    "0000111e-", // Handsfree (HFP)
    "0000110b-", // Audio Sink (A2DP)
    "00001131-", // Headset HS
    "0000184d-", // Microphone Control (LE Audio)
    "0000184e-", // Audio Stream Control (LE Audio)
    "00001850-", // Published Audio Capabilities (LE Audio)
    "00001853-", // Common Audio Service (LE Audio)
];

pub(crate) fn sanitize_device_name(text: &str) -> Option<String> {
    let clean: String = text
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{061c}'
                        | '\u{200b}'..='\u{200f}'
                        | '\u{2028}'..='\u{202e}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{feff}'
                )
        })
        .take(128)
        .collect();
    let name = clean.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

fn has_headset_uuid(dev_props: &HashMap<String, OwnedVariant>) -> bool {
    let Some(val) = dev_props.get("UUIDs") else {
        return false;
    };
    let Ok(arr) = <&zbus::Array<'_>>::try_from(val) else {
        return false;
    };
    arr.inner().iter().any(|elem| {
        <&str>::try_from(elem).ok().is_some_and(|uuid| {
            let trimmed = uuid.trim();
            HEADSET_UUID_PREFIXES.iter().any(|prefix| {
                trimmed
                    .get(..prefix.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
            })
        })
    })
}

fn classify_device_kind(dev_props: &HashMap<String, OwnedVariant>) -> BluetoothDeviceKind {
    let icon = variant_str(dev_props, "Icon")
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match icon {
        Some(icon_name)
            if icon_name.eq_ignore_ascii_case("audio-headset")
                || icon_name.eq_ignore_ascii_case("audio-headphones") =>
        {
            BluetoothDeviceKind::Headset
        }
        Some(icon_name) if !icon_name.eq_ignore_ascii_case("audio-card") => {
            BluetoothDeviceKind::Other
        }
        _ if has_headset_uuid(dev_props) => BluetoothDeviceKind::Headset,
        _ => BluetoothDeviceKind::Unknown,
    }
}

fn device_kind_rank(kind: BluetoothDeviceKind) -> u8 {
    match kind {
        BluetoothDeviceKind::Headset => 0,
        BluetoothDeviceKind::Unknown => 1,
        BluetoothDeviceKind::Other => 2,
    }
}

/// Projects a BlueZ `ObjectManager::GetManagedObjects` tree into [`BluetoothState`].
///
/// Returns `None` when no `org.bluez.Adapter1` object is present.
#[must_use]
pub fn project_bluez_objects(objects: &ManagedObjects) -> Option<BluetoothState> {
    let adapter_path = select_primary_adapter_path(objects)?;
    let adapter_props = objects
        .get(&adapter_path)?
        .iter()
        .find(|(iface, _)| iface.as_str() == BLUEZ_ADAPTER_INTERFACE)
        .map(|(_, props)| props)?;

    let powered = variant_bool(adapter_props, "Powered").unwrap_or(false);
    let adapter_name = variant_non_empty_string(adapter_props, "Alias")
        .or_else(|| variant_non_empty_string(adapter_props, "Name"));

    let mut connected_devices = Vec::new();
    for (path, ifaces) in objects {
        // Device1 objects are direct children of their adapter, not of its peers.
        if path.as_str().rsplit_once('/').map(|(parent, _)| parent) != Some(adapter_path.as_str()) {
            continue;
        }
        let Some((_, dev_props)) = ifaces
            .iter()
            .find(|(iface, _)| iface.as_str() == BLUEZ_DEVICE_INTERFACE)
        else {
            continue;
        };
        if dev_props.contains_key("Adapter")
            && variant_object_path(dev_props, "Adapter").as_ref() != Some(&adapter_path)
        {
            continue;
        }
        if variant_bool(dev_props, "Connected") != Some(true) {
            continue;
        }
        let Some(name) = ["Alias", "Name", "Address"]
            .into_iter()
            .find_map(|key| sanitize_device_name(variant_str(dev_props, key)?))
        else {
            continue;
        };
        let battery_percent = ifaces
            .iter()
            .find(|(iface, _)| iface.as_str() == BLUEZ_BATTERY_INTERFACE)
            .and_then(|(_, props)| variant_u8(props, "Percentage"))
            .filter(|&pct| pct <= 100);
        let kind = classify_device_kind(dev_props);
        connected_devices.push(BluetoothDevice {
            name,
            battery_percent,
            kind,
        });
    }
    connected_devices.sort_by(|a, b| {
        (device_kind_rank(a.kind), a.name.as_str(), a.battery_percent).cmp(&(
            device_kind_rank(b.kind),
            b.name.as_str(),
            b.battery_percent,
        ))
    });

    Some(BluetoothState {
        powered,
        adapter_name,
        connected_devices,
    })
}

fn select_primary_adapter_path(objects: &ManagedObjects) -> Option<OwnedObjectPath> {
    // Power is mutable: toggling it must not redirect the control to a different radio.
    objects
        .iter()
        .filter(|(_, ifaces)| {
            ifaces
                .keys()
                .any(|iface| iface.as_str() == BLUEZ_ADAPTER_INTERFACE)
        })
        .map(|(path, _)| path)
        .min_by(|a, b| a.as_str().cmp(b.as_str()))
        .cloned()
}

/// Watches BlueZ on `system_conn` via `ObjectManager` (`InterfacesAdded`/`InterfacesRemoved`)
/// and `PropertiesChanged`, publishing [`ServiceEvent::Bluetooth`] snapshots.
///
/// When `org.bluez` is absent on the bus (or no Bluetooth adapter exists), emits
/// `ServiceEvent::Bluetooth(None)` once and waits quietly on `NameOwnerChanged` or `shutdown`.
pub async fn run_bluetooth_watcher(
    system_conn: zbus::Connection,
    tx: async_channel::Sender<ServiceEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    if *shutdown.borrow_and_update() || tx.is_closed() {
        return;
    }

    let mut last_emitted: Option<Option<BluetoothState>> = None;

    let Some(Ok(mut owner_stream)) =
        subscribe_name_owner_changed(&system_conn, BLUEZ_SERVICE, &mut shutdown)
            .await
            .map(|res| {
                res.inspect_err(|err| {
                    tracing::warn!(error = %err, "failed to watch BlueZ bus ownership");
                })
            })
    else {
        let _ = emit_if_changed(&tx, &mut last_emitted, None, &mut shutdown).await;
        return;
    };

    let objmgr_rule = match zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(BLUEZ_SERVICE)
        .path(BLUEZ_ROOT_PATH)
        .interface("org.freedesktop.DBus.ObjectManager")
        .build()
    {
        Ok(rule) => rule,
        Err(err) => {
            tracing::warn!(error = %err, "failed to build BlueZ ObjectManager match rule");
            drop_stream_bounded(owner_stream).await;
            return;
        }
    };

    let Some(Ok(mut objmgr_stream)) = run_cancellable(
        &mut shutdown,
        zbus::MessageStream::for_match_rule(objmgr_rule, &system_conn, None),
    )
    .await
    .map(|res| {
        res.inspect_err(|err| {
            tracing::warn!(error = %err, "failed to subscribe to BlueZ ObjectManager signals");
        })
    }) else {
        drop_stream_bounded(owner_stream).await;
        return;
    };

    let props_rule = match zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(BLUEZ_SERVICE)
        .path_namespace(BLUEZ_PATH_NAMESPACE)
        .interface("org.freedesktop.DBus.Properties")
        .member("PropertiesChanged")
        .build()
    {
        Ok(rule) => rule,
        Err(err) => {
            tracing::warn!(error = %err, "failed to build BlueZ PropertiesChanged match rule");
            drop_stream_bounded(objmgr_stream).await;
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
            tracing::warn!(error = %err, "failed to subscribe to BlueZ PropertiesChanged");
        })
    }) else {
        drop_stream_bounded(objmgr_stream).await;
        drop_stream_bounded(owner_stream).await;
        return;
    };

    let initial = match is_service_owned(&system_conn, BLUEZ_SERVICE, &mut shutdown).await {
        Some(true) => match fetch_bluetooth_state(&system_conn, &mut shutdown).await {
            Some(state) => state,
            None => {
                drop_stream_bounded(props_stream).await;
                drop_stream_bounded(objmgr_stream).await;
                drop_stream_bounded(owner_stream).await;
                return;
            }
        },
        Some(false) => None,
        None => {
            drop_stream_bounded(props_stream).await;
            drop_stream_bounded(objmgr_stream).await;
            drop_stream_bounded(owner_stream).await;
            return;
        }
    };

    if !emit_if_changed(&tx, &mut last_emitted, initial, &mut shutdown).await {
        drop_stream_bounded(props_stream).await;
        drop_stream_bounded(objmgr_stream).await;
        drop_stream_bounded(owner_stream).await;
        return;
    }

    let mut pending = false;
    let coalesce_timer = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(coalesce_timer);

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
            () = &mut coalesce_timer, if pending => {
                pending = false;
                let Some(next) = fetch_bluetooth_state(&system_conn, &mut shutdown).await else {
                    break;
                };
                if !emit_if_changed(&tx, &mut last_emitted, next, &mut shutdown).await {
                    break;
                }
            }
            maybe_owner = next_stream_item(&mut owner_stream) => {
                let Some(Ok(msg)) = maybe_owner else {
                    break;
                };
                if let Some((_name, _old_owner, new_owner)) = decode_name_owner_changed(&msg) {
                    pending = false;
                    let next = if new_owner.is_empty() {
                        None
                    } else {
                        match fetch_bluetooth_state(&system_conn, &mut shutdown).await {
                            Some(state) => state,
                            None => break,
                        }
                    };
                    if !emit_if_changed(&tx, &mut last_emitted, next, &mut shutdown).await {
                        break;
                    }
                }
            }
            maybe_om = next_stream_item(&mut objmgr_stream) => {
                let Some(Ok(_msg)) = maybe_om else {
                    break;
                };
                if !pending {
                    pending = true;
                    coalesce_timer
                        .as_mut()
                        .reset(tokio::time::Instant::now() + SIGNAL_DEBOUNCE);
                }
            }
            maybe_prop = next_stream_item(&mut props_stream) => {
                let Some(Ok(msg)) = maybe_prop else {
                    break;
                };
                if is_relevant_bluez_property_change(&msg) && !pending {
                    pending = true;
                    coalesce_timer
                        .as_mut()
                        .reset(tokio::time::Instant::now() + SIGNAL_DEBOUNCE);
                }
            }
        }
    }

    drop_stream_bounded(props_stream).await;
    drop_stream_bounded(objmgr_stream).await;
    drop_stream_bounded(owner_stream).await;
}

fn is_relevant_bluez_property_change(msg: &zbus::Message) -> bool {
    let Ok((iface, changed, invalidated)) =
        msg.body()
            .deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
    else {
        return true;
    };
    let touches = |keys: &[&str]| {
        keys.iter()
            .any(|k| changed.contains_key(*k) || invalidated.iter().any(|inv| inv == k))
    };
    match iface.as_str() {
        BLUEZ_ADAPTER_INTERFACE => touches(&["Powered", "Alias", "Name"]),
        BLUEZ_DEVICE_INTERFACE => {
            touches(&["Connected", "Alias", "Name", "Address", "Icon", "UUIDs"])
        }
        BLUEZ_BATTERY_INTERFACE => touches(&["Percentage"]),
        _ => false,
    }
}

/// Sets the `Powered` property on the primary BlueZ adapter (`org.bluez.Adapter1`).
pub async fn set_bluetooth_powered(
    system_conn: &zbus::Connection,
    powered: bool,
) -> Result<(), String> {
    let om = ObjectManagerProxy::builder(system_conn)
        .destination(BLUEZ_SERVICE)
        .path(BLUEZ_ROOT_PATH)
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .map_err(|err| format!("failed to build BlueZ ObjectManagerProxy: {err}"))?;
    let objects = tokio::time::timeout(DBUS_METHOD_TIMEOUT, om.get_managed_objects())
        .await
        .map_err(|_| "timed out querying BlueZ managed objects".to_owned())?
        .map_err(|err| format!("failed to query BlueZ managed objects: {err}"))?;
    let adapter_path = select_primary_adapter_path(&objects)
        .ok_or_else(|| "no Bluetooth adapter available".to_owned())?;

    let props = PropertiesProxy::builder(system_conn)
        .destination(BLUEZ_SERVICE)
        .path(adapter_path.as_str())
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .map_err(|err| format!("failed to build BlueZ adapter PropertiesProxy: {err}"))?;
    let iface = InterfaceName::try_from(BLUEZ_ADAPTER_INTERFACE)
        .map_err(|err| format!("invalid BlueZ adapter interface name: {err}"))?;
    tokio::time::timeout(
        DBUS_METHOD_TIMEOUT,
        props.set(iface, "Powered", &Variant::from(powered)),
    )
    .await
    .map_err(|_| format!("timed out setting BlueZ Powered={powered}"))?
    .map_err(|err| format!("failed to set BlueZ Powered={powered}: {err}"))
}

async fn emit_if_changed(
    tx: &async_channel::Sender<ServiceEvent>,
    last_emitted: &mut Option<Option<BluetoothState>>,
    next: Option<BluetoothState>,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    if last_emitted.as_ref() == Some(&next) {
        return true;
    }
    *last_emitted = Some(next.clone());
    send_cancellable(tx, ServiceEvent::Bluetooth(next), shutdown).await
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
                tracing::debug!(error = %err, "failed to create DBus proxy for BlueZ check");
                return Some(false);
            }
            Err(_) => {
                tracing::debug!("timed out creating DBus proxy for BlueZ check");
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
            tracing::debug!(error = %err, "failed checking BlueZ bus ownership");
            Some(false)
        }
        Err(_) => {
            tracing::debug!("timed out checking BlueZ bus ownership");
            Some(false)
        }
    }
}

async fn fetch_bluetooth_state(
    conn: &zbus::Connection,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<Option<BluetoothState>> {
    let om = match run_cancellable_timeout(
        shutdown,
        DBUS_CALL_TIMEOUT,
        ObjectManagerProxy::builder(conn)
            .destination(BLUEZ_SERVICE)
            .path(BLUEZ_ROOT_PATH)
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .await?
    {
        Ok(Ok(proxy)) => proxy,
        Ok(Err(err)) => {
            tracing::debug!(error = %err, "failed to build BlueZ ObjectManagerProxy");
            return Some(None);
        }
        Err(_) => {
            tracing::debug!("timed out building BlueZ ObjectManagerProxy");
            return Some(None);
        }
    };

    match run_cancellable_timeout(shutdown, DBUS_CALL_TIMEOUT, om.get_managed_objects()).await? {
        Ok(Ok(objects)) => Some(project_bluez_objects(&objects)),
        Ok(Err(err)) => {
            tracing::debug!(error = %err, "BlueZ managed objects unavailable");
            Some(None)
        }
        Err(_) => {
            tracing::debug!("timed out querying BlueZ managed objects");
            Some(None)
        }
    }
}
