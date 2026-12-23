//! NetworkManager connectivity and Wi-Fi radio backend over the system D-Bus.

pub mod picker;

use std::time::Duration;

use tokio::sync::watch;
use zbus::Variant;
use zbus::fdo::{DBusProxy, PropertiesProxy};
use zbus::names::{BusName, InterfaceName};
use zbus::proxy::CacheProperties;

use crate::{
    DBUS_CALL_TIMEOUT, DBUS_METHOD_TIMEOUT, NetworkKind, NetworkState, ServiceEvent,
    decode_name_owner_changed, drop_stream_bounded, next_stream_item, run_cancellable,
    run_cancellable_timeout, send_cancellable, subscribe_name_owner_changed, variant_bool,
    variant_non_empty_string, variant_object_path, variant_object_path_vec, variant_str,
    variant_u8, variant_u32,
};

const NM_SERVICE: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const NM_INTERFACE: &str = "org.freedesktop.NetworkManager";
const NM_ACTIVE_CONN_INTERFACE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const NM_WIRELESS_DEVICE_INTERFACE: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const NM_ACCESS_POINT_INTERFACE: &str = "org.freedesktop.NetworkManager.AccessPoint";
const NM_STATE_CONNECTED_LOCAL: u32 = 50;
const PROPERTIES_DEBOUNCE: Duration = Duration::from_millis(50);

/// Watches NetworkManager state on `system_conn` and publishes [`ServiceEvent::Network`]
/// snapshots whenever connectivity, Wi-Fi radio state, SSID, or signal strength changes.
///
/// When `org.freedesktop.NetworkManager` is absent on the bus, emits
/// `NetworkState { available: false, .. }` once and waits quietly on `NameOwnerChanged`
/// or `shutdown`.
pub async fn run_network_watcher(
    system_conn: zbus::Connection,
    tx: async_channel::Sender<ServiceEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    if *shutdown.borrow_and_update() || tx.is_closed() {
        return;
    }

    let mut last_emitted: Option<NetworkState> = None;

    let Some(Ok(mut owner_stream)) =
        subscribe_name_owner_changed(&system_conn, NM_SERVICE, &mut shutdown)
            .await
            .map(|res| {
                res.inspect_err(|err| {
                    tracing::warn!(error = %err, "failed to watch NetworkManager bus ownership");
                })
            })
    else {
        let _ = emit_if_changed(
            &tx,
            &mut last_emitted,
            NetworkState::default(),
            &mut shutdown,
        )
        .await;
        return;
    };

    let props_rule = match zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(NM_SERVICE)
        .path_namespace(NM_PATH)
        .interface("org.freedesktop.DBus.Properties")
        .member("PropertiesChanged")
        .build()
    {
        Ok(rule) => rule,
        Err(err) => {
            tracing::warn!(error = %err, "failed to construct NetworkManager match rule");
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
            tracing::warn!(error = %err, "failed to subscribe to NetworkManager PropertiesChanged");
        })
    }) else {
        drop_stream_bounded(owner_stream).await;
        return;
    };

    let (initial, mut active_ap_path) =
        match is_service_owned(&system_conn, NM_SERVICE, &mut shutdown).await {
            Some(true) => match fetch_network_state(&system_conn, &mut shutdown).await {
                Some(snapshot) => snapshot,
                None => {
                    drop_stream_bounded(props_stream).await;
                    drop_stream_bounded(owner_stream).await;
                    return;
                }
            },
            Some(false) => (NetworkState::default(), None),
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
                let Some((next, next_ap_path)) =
                    fetch_network_state(&system_conn, &mut shutdown).await
                else {
                    break;
                };
                active_ap_path = next_ap_path;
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
                    let (next, next_ap_path) = if new_owner.is_empty() {
                        (NetworkState::default(), None)
                    } else {
                        match fetch_network_state(&system_conn, &mut shutdown).await {
                            Some(snapshot) => snapshot,
                            None => break,
                        }
                    };
                    active_ap_path = next_ap_path;
                    if !emit_if_changed(&tx, &mut last_emitted, next, &mut shutdown).await {
                        break;
                    }
                }
            }
            maybe_prop = next_stream_item(&mut props_stream) => {
                let Some(Ok(msg)) = maybe_prop else {
                    break;
                };
                if is_relevant_nm_signal(&msg, active_ap_path.as_deref()) && !pending {
                    pending = true;
                    coalesce_timer
                        .as_mut()
                        .reset(tokio::time::Instant::now() + PROPERTIES_DEBOUNCE);
                }
            }
        }
    }

    drop_stream_bounded(props_stream).await;
    drop_stream_bounded(owner_stream).await;
}

/// Enables or disables the NetworkManager Wi-Fi radio via `WirelessEnabled`.
pub async fn set_wifi_enabled(system_conn: &zbus::Connection, enabled: bool) -> Result<(), String> {
    let proxy = PropertiesProxy::builder(system_conn)
        .destination(NM_SERVICE)
        .path(NM_PATH)
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .map_err(|err| format!("failed to build NetworkManager PropertiesProxy: {err}"))?;
    let iface = InterfaceName::try_from(NM_INTERFACE)
        .map_err(|err| format!("invalid NetworkManager interface name: {err}"))?;
    tokio::time::timeout(
        DBUS_METHOD_TIMEOUT,
        proxy.set(iface, "WirelessEnabled", &Variant::from(enabled)),
    )
    .await
    .map_err(|_| format!("timed out setting NetworkManager WirelessEnabled={enabled}"))?
    .map_err(|err| format!("failed to set NetworkManager WirelessEnabled={enabled}: {err}"))
}

async fn emit_if_changed(
    tx: &async_channel::Sender<ServiceEvent>,
    last_emitted: &mut Option<NetworkState>,
    next: NetworkState,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    if last_emitted.as_ref() == Some(&next) {
        return true;
    }
    *last_emitted = Some(next.clone());
    send_cancellable(tx, ServiceEvent::Network(next), shutdown).await
}

async fn is_service_owned(
    conn: &zbus::Connection,
    name: &'static str,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<bool> {
    let dbus = match run_cancellable_timeout(shutdown, DBUS_CALL_TIMEOUT, DBusProxy::new(conn))
        .await?
    {
        Ok(Ok(proxy)) => proxy,
        Ok(Err(err)) => {
            tracing::debug!(error = %err, "failed to create DBus proxy for NetworkManager check");
            return Some(false);
        }
        Err(_) => {
            tracing::debug!("timed out creating DBus proxy for NetworkManager check");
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
            tracing::debug!(error = %err, "failed checking NetworkManager bus ownership");
            Some(false)
        }
        Err(_) => {
            tracing::debug!("timed out checking NetworkManager bus ownership");
            Some(false)
        }
    }
}

fn is_relevant_nm_signal(msg: &zbus::Message, active_ap_path: Option<&str>) -> bool {
    let header = msg.header();
    let Some(path) = header.path().map(|p| p.as_str()) else {
        return false;
    };
    if path == NM_PATH
        || path.starts_with("/org/freedesktop/NetworkManager/ActiveConnection/")
        || path.starts_with("/org/freedesktop/NetworkManager/Devices/")
    {
        return true;
    }
    if path.starts_with("/org/freedesktop/NetworkManager/AccessPoint/") {
        return active_ap_path == Some(path);
    }
    false
}

async fn fetch_network_state(
    conn: &zbus::Connection,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<(NetworkState, Option<String>)> {
    let props = match get_all_props(conn, NM_PATH, NM_INTERFACE, shutdown).await? {
        Ok(props) => props,
        Err(err) => {
            tracing::debug!(error = %err, "NetworkManager properties unavailable");
            return Some((NetworkState::default(), None));
        }
    };

    let nm_state = variant_u32(&props, "State").unwrap_or(0);
    let wifi_enabled = variant_bool(&props, "WirelessEnabled").unwrap_or(false);
    let primary_path = variant_object_path(&props, "PrimaryConnection");
    let primary_type = variant_str(&props, "PrimaryConnectionType").unwrap_or("");
    let active_connections = variant_object_path_vec(&props, "ActiveConnections");

    let mut state = NetworkState {
        available: true,
        kind: NetworkKind::Disconnected,
        wifi_enabled,
        ssid: None,
        strength: None,
    };

    if nm_state < NM_STATE_CONNECTED_LOCAL {
        return Some((state, None));
    }

    let primary = primary_path.filter(|path| path.as_str() != "/");
    if let Some(primary) = &primary
        && let Some((kind, ssid, strength, ap_path)) =
            inspect_active_connection(conn, primary.as_str(), primary_type, shutdown).await?
    {
        state.kind = kind;
        state.ssid = ssid;
        state.strength = strength;
        return Some((state, ap_path));
    }

    // A VPN or a local-only network may have no primary physical link.
    for path in active_connections {
        if path.as_str() == "/" || Some(&path) == primary.as_ref() {
            continue;
        }
        if let Some((kind, ssid, strength, ap_path)) =
            inspect_active_connection(conn, path.as_str(), "", shutdown).await?
        {
            state.kind = kind;
            state.ssid = ssid;
            state.strength = strength;
            return Some((state, ap_path));
        }
    }

    Some((state, None))
}

type ActiveConnectionInfo = (NetworkKind, Option<String>, Option<u8>, Option<String>);

async fn inspect_active_connection(
    conn: &zbus::Connection,
    active_path: &str,
    hint_type: &str,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<Option<ActiveConnectionInfo>> {
    let props = match get_all_props(conn, active_path, NM_ACTIVE_CONN_INTERFACE, shutdown).await? {
        Ok(props) => props,
        Err(err) => {
            tracing::debug!(
                path = active_path,
                error = %err,
                "failed to inspect NetworkManager ActiveConnection"
            );
            let kind = classify_connection_type(hint_type);
            return Some((kind != NetworkKind::Disconnected).then_some((kind, None, None, None)));
        }
    };

    // NM_ACTIVE_CONNECTION_STATE_ACTIVATED. Other states are transitional.
    if variant_u32(&props, "State").is_some_and(|s| s != 2) {
        return Some(None);
    }
    let conn_type = if !hint_type.is_empty() {
        hint_type
    } else {
        variant_str(&props, "Type").unwrap_or("")
    };
    // Do not mistake unrelated container bridges for the VPN's uplink.
    if hint_type.is_empty() && conn_type == "bridge" {
        return Some(None);
    }
    let kind = classify_connection_type(conn_type);
    if kind == NetworkKind::Disconnected {
        return Some(None);
    }
    if kind == NetworkKind::Ethernet {
        return Some(Some((NetworkKind::Ethernet, None, None, None)));
    }

    // SpecificObject can still identify the original AP after roaming.
    let conn_id = variant_non_empty_string(&props, "Id");
    let mut ap_path = None;
    for dev_path in variant_object_path_vec(&props, "Devices") {
        if dev_path.as_str() == "/" {
            continue;
        }
        if let Ok(dev_props) = get_all_props(
            conn,
            dev_path.as_str(),
            NM_WIRELESS_DEVICE_INTERFACE,
            shutdown,
        )
        .await?
            && let Some(active_ap) = variant_object_path(&dev_props, "ActiveAccessPoint")
                .filter(|path| path.as_str() != "/")
        {
            ap_path = Some(active_ap);
            break;
        }
    }
    let ap_path = ap_path.or_else(|| {
        variant_object_path(&props, "SpecificObject").filter(|path| path.as_str() != "/")
    });

    let active_ap_str = ap_path.as_ref().map(|path| path.as_str().to_owned());
    let mut ssid = None;
    let mut strength = None;
    if let Some(ap) = ap_path
        && let Ok(ap_props) =
            get_all_props(conn, ap.as_str(), NM_ACCESS_POINT_INTERFACE, shutdown).await?
    {
        if let Some(ssid_val) = ap_props.get("Ssid")
            && let Ok(bytes) = Vec::<u8>::try_from(ssid_val.clone())
        {
            let decoded = String::from_utf8_lossy(&bytes).trim().to_owned();
            if !decoded.is_empty() {
                ssid = Some(decoded);
            }
        }
        strength = variant_u8(&ap_props, "Strength").map(|s| s.min(100));
    }

    if ssid.is_none() {
        ssid = conn_id;
    }

    Some(Some((NetworkKind::Wifi, ssid, strength, active_ap_str)))
}

fn classify_connection_type(conn_type: &str) -> NetworkKind {
    match conn_type {
        "802-11-wireless" => NetworkKind::Wifi,
        "802-3-ethernet" => NetworkKind::Ethernet,
        other if other.contains("wireless") || other.contains("wifi") => NetworkKind::Wifi,
        other
            if other.contains("ethernet")
                || other.contains("bridge")
                || other.contains("bond")
                || other.contains("vlan") =>
        {
            NetworkKind::Ethernet
        }
        _ => NetworkKind::Disconnected,
    }
}

async fn get_all_props(
    conn: &zbus::Connection,
    path: &str,
    interface: &str,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<Result<std::collections::HashMap<String, zbus::OwnedVariant>, String>> {
    let proxy = match run_cancellable_timeout(
        shutdown,
        DBUS_CALL_TIMEOUT,
        PropertiesProxy::builder(conn)
            .destination(NM_SERVICE)
            .path(path)
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .await?
    {
        Ok(Ok(proxy)) => proxy,
        Ok(Err(err)) => return Some(Err(err.to_string())),
        Err(_) => return Some(Err("NetworkManager PropertiesProxy timed out".to_owned())),
    };
    let iface = match InterfaceName::try_from(interface) {
        Ok(iface) => iface,
        Err(err) => return Some(Err(err.to_string())),
    };
    match run_cancellable_timeout(shutdown, DBUS_CALL_TIMEOUT, proxy.get_all(iface)).await? {
        Ok(res) => Some(res.map_err(|err| err.to_string())),
        Err(_) => Some(Err(format!(
            "NetworkManager GetAll timed out for `{path}` ({interface})"
        ))),
    }
}
