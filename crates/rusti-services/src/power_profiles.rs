//! `power-profiles-daemon` / `tuned-ppd` system power profile watcher and setter over system D-Bus.
//!
//! Prefers the modern `org.freedesktop.UPower.PowerProfiles` bus name and falls back cleanly
//! to legacy `net.hadess.PowerProfiles` when only the legacy interface is owned. Never
//! D-Bus-activates absent services: when neither owner exists, emits `None` once and waits
//! quietly on `NameOwnerChanged`.

use std::collections::HashMap;

use tokio::sync::{mpsc, watch};
use zbus::fdo::{DBusProxy, PropertiesProxy};
use zbus::names::{BusName, InterfaceName};
use zbus::proxy::CacheProperties;
use zbus::{OwnedVariant, Variant};

use crate::{
    DBUS_CALL_TIMEOUT, DBUS_METHOD_TIMEOUT, PowerProfile, PowerProfilesState, ServiceEvent,
    decode_name_owner_changed, drop_stream_bounded, next_stream_item, run_cancellable,
    run_cancellable_timeout, send_cancellable, subscribe_name_owner_changed, variant_str,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Endpoint {
    service: &'static str,
    path: &'static str,
    interface: &'static str,
}

const UPOWER_ENDPOINT: Endpoint = Endpoint {
    service: "org.freedesktop.UPower.PowerProfiles",
    path: "/org/freedesktop/UPower/PowerProfiles",
    interface: "org.freedesktop.UPower.PowerProfiles",
};

const HADESS_ENDPOINT: Endpoint = Endpoint {
    service: "net.hadess.PowerProfiles",
    path: "/net/hadess/PowerProfiles",
    interface: "net.hadess.PowerProfiles",
};

const ENDPOINTS: [Endpoint; 2] = [UPOWER_ENDPOINT, HADESS_ENDPOINT];
const MAX_DEGRADED_REASON_CHARS: usize = 64;

fn sanitize_reason(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut count = 0usize;
    let mut pending_space = false;

    for ch in raw.chars() {
        if matches!(
            ch,
            '\u{061c}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}'
        ) {
            continue;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if count + 1 >= MAX_DEGRADED_REASON_CHARS {
                break;
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= MAX_DEGRADED_REASON_CHARS {
            break;
        }
        out.push(ch);
        count += 1;
    }

    (!out.is_empty()).then_some(out)
}

/// Projects `GetAll` properties from `org.freedesktop.UPower.PowerProfiles` (or
/// `net.hadess.PowerProfiles`) into [`PowerProfilesState`].
///
/// Returns `None` when no recognized supported profiles are advertised so callers never
/// render empty or broken profile controls.
#[must_use]
pub fn project_power_profiles(props: &HashMap<String, OwnedVariant>) -> Option<PowerProfilesState> {
    let mut available = extract_available_profiles(props);
    if available.is_empty() {
        return None;
    }
    available.sort();
    available.dedup();

    let active = variant_str(props, "ActiveProfile")
        .and_then(PowerProfile::from_dbus_name)
        .filter(|p| available.contains(p));
    let performance_degraded = variant_str(props, "PerformanceDegraded").and_then(sanitize_reason);

    Some(PowerProfilesState {
        active,
        available,
        performance_degraded,
    })
}

fn extract_available_profiles(props: &HashMap<String, OwnedVariant>) -> Vec<PowerProfile> {
    let Some(val) = props.get("Profiles") else {
        return Vec::new();
    };
    let Ok(arr) = <&zbus::Array<'_>>::try_from(val) else {
        return Vec::new();
    };
    let mut profiles = Vec::new();
    for elem in arr.inner() {
        if let Ok(entry) = HashMap::<String, OwnedVariant>::try_from(elem.clone())
            && let Some(name) = variant_str(&entry, "Profile")
            && let Some(profile) = PowerProfile::from_dbus_name(name)
        {
            profiles.push(profile);
        }
    }
    profiles
}

fn is_relevant_property_change(msg: &zbus::Message) -> bool {
    let Ok((iface, changed, invalidated)) =
        msg.body()
            .deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
    else {
        return true;
    };
    if iface != UPOWER_ENDPOINT.interface && iface != HADESS_ENDPOINT.interface {
        return false;
    }
    const KEYS: &[&str] = &["ActiveProfile", "Profiles", "PerformanceDegraded"];
    KEYS.iter()
        .any(|k| changed.contains_key(*k) || invalidated.iter().any(|inv| inv == k))
}

/// Watches `org.freedesktop.UPower.PowerProfiles` and `net.hadess.PowerProfiles` on
/// `system_conn`, publishing [`ServiceEvent::PowerProfiles`] updates on startup, external
/// property changes, service disappearance, and recovery.
pub async fn run_power_profiles_watcher(
    system_conn: zbus::Connection,
    tx: async_channel::Sender<ServiceEvent>,
    shutdown: watch::Receiver<bool>,
) {
    run_power_profiles_watcher_inner(system_conn, tx, None, shutdown).await;
}

pub(crate) async fn run_power_profiles_watcher_with_commands(
    system_conn: zbus::Connection,
    tx: async_channel::Sender<ServiceEvent>,
    cmd_rx: mpsc::Receiver<PowerProfile>,
    shutdown: watch::Receiver<bool>,
) {
    run_power_profiles_watcher_inner(system_conn, tx, Some(cmd_rx), shutdown).await;
}

async fn run_power_profiles_watcher_inner(
    system_conn: zbus::Connection,
    tx: async_channel::Sender<ServiceEvent>,
    mut cmd_rx: Option<mpsc::Receiver<PowerProfile>>,
    mut shutdown: watch::Receiver<bool>,
) {
    if *shutdown.borrow_and_update() || tx.is_closed() {
        return;
    }

    let mut last_emitted: Option<Option<PowerProfilesState>> = None;

    let Some(Ok(mut upower_owner_stream)) =
        subscribe_name_owner_changed(&system_conn, UPOWER_ENDPOINT.service, &mut shutdown)
            .await
            .map(|res| {
                res.inspect_err(|err| {
                    tracing::warn!(error = %err, "failed to watch UPower PowerProfiles ownership");
                })
            })
    else {
        if !*shutdown.borrow_and_update() {
            let _ = emit_if_changed(&tx, &mut last_emitted, None, &mut shutdown).await;
        }
        return;
    };

    let Some(Ok(mut hadess_owner_stream)) =
        subscribe_name_owner_changed(&system_conn, HADESS_ENDPOINT.service, &mut shutdown)
            .await
            .map(|res| {
                res.inspect_err(|err| {
                    tracing::warn!(error = %err, "failed to watch legacy PowerProfiles ownership");
                })
            })
    else {
        drop_stream_bounded(upower_owner_stream).await;
        if !*shutdown.borrow_and_update() {
            let _ = emit_if_changed(&tx, &mut last_emitted, None, &mut shutdown).await;
        }
        return;
    };

    let mut upower_props_stream =
        match subscribe_properties(&system_conn, UPOWER_ENDPOINT, &mut shutdown).await {
            SubscribeOutcome::Stream(stream) => *stream,
            SubscribeOutcome::Error => {
                drop_stream_bounded(hadess_owner_stream).await;
                drop_stream_bounded(upower_owner_stream).await;
                let _ = emit_if_changed(&tx, &mut last_emitted, None, &mut shutdown).await;
                return;
            }
            SubscribeOutcome::Shutdown => {
                drop_stream_bounded(hadess_owner_stream).await;
                drop_stream_bounded(upower_owner_stream).await;
                return;
            }
        };

    let mut hadess_props_stream =
        match subscribe_properties(&system_conn, HADESS_ENDPOINT, &mut shutdown).await {
            SubscribeOutcome::Stream(stream) => *stream,
            SubscribeOutcome::Error => {
                drop_stream_bounded(upower_props_stream).await;
                drop_stream_bounded(hadess_owner_stream).await;
                drop_stream_bounded(upower_owner_stream).await;
                let _ = emit_if_changed(&tx, &mut last_emitted, None, &mut shutdown).await;
                return;
            }
            SubscribeOutcome::Shutdown => {
                drop_stream_bounded(upower_props_stream).await;
                drop_stream_bounded(hadess_owner_stream).await;
                drop_stream_bounded(upower_owner_stream).await;
                return;
            }
        };

    let Some(initial) = fetch_active_power_profiles(&system_conn, &mut shutdown).await else {
        drop_stream_bounded(hadess_props_stream).await;
        drop_stream_bounded(upower_props_stream).await;
        drop_stream_bounded(hadess_owner_stream).await;
        drop_stream_bounded(upower_owner_stream).await;
        return;
    };

    if !emit_if_changed(&tx, &mut last_emitted, initial, &mut shutdown).await {
        drop_stream_bounded(hadess_props_stream).await;
        drop_stream_bounded(upower_props_stream).await;
        drop_stream_bounded(hadess_owner_stream).await;
        drop_stream_bounded(upower_owner_stream).await;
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
            maybe_profile = recv_optional_cmd(&mut cmd_rx), if cmd_rx.is_some() => {
                let Some(profile) = maybe_profile else {
                    cmd_rx = None;
                    continue;
                };
                match run_cancellable(&mut shutdown, set_power_profile(&system_conn, profile)).await {
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        tracing::warn!(
                            profile = profile.as_dbus_name(),
                            error = %err,
                            "SetPowerProfile failed"
                        );
                    }
                    None => break,
                }
                let Some(next) = fetch_active_power_profiles(&system_conn, &mut shutdown).await else {
                    break;
                };
                if !emit_if_changed(&tx, &mut last_emitted, next, &mut shutdown).await {
                    break;
                }
            }
            maybe_owner = next_stream_item(&mut upower_owner_stream) => {
                let Some(Ok(msg)) = maybe_owner else {
                    break;
                };
                if decode_name_owner_changed(&msg).is_some() {
                    let Some(next) = fetch_active_power_profiles(&system_conn, &mut shutdown).await else {
                        break;
                    };
                    if !emit_if_changed(&tx, &mut last_emitted, next, &mut shutdown).await {
                        break;
                    }
                }
            }
            maybe_owner = next_stream_item(&mut hadess_owner_stream) => {
                let Some(Ok(msg)) = maybe_owner else {
                    break;
                };
                if decode_name_owner_changed(&msg).is_some() {
                    let Some(next) = fetch_active_power_profiles(&system_conn, &mut shutdown).await else {
                        break;
                    };
                    if !emit_if_changed(&tx, &mut last_emitted, next, &mut shutdown).await {
                        break;
                    }
                }
            }
            maybe_prop = next_stream_item(&mut upower_props_stream) => {
                let Some(Ok(msg)) = maybe_prop else {
                    break;
                };
                if is_relevant_property_change(&msg) {
                    let Some(next) = fetch_active_power_profiles(&system_conn, &mut shutdown).await else {
                        break;
                    };
                    if !emit_if_changed(&tx, &mut last_emitted, next, &mut shutdown).await {
                        break;
                    }
                }
            }
            maybe_prop = next_stream_item(&mut hadess_props_stream) => {
                let Some(Ok(msg)) = maybe_prop else {
                    break;
                };
                if is_relevant_property_change(&msg) {
                    let Some(next) = fetch_active_power_profiles(&system_conn, &mut shutdown).await else {
                        break;
                    };
                    if !emit_if_changed(&tx, &mut last_emitted, next, &mut shutdown).await {
                        break;
                    }
                }
            }
        }
    }

    drop_stream_bounded(hadess_props_stream).await;
    drop_stream_bounded(upower_props_stream).await;
    drop_stream_bounded(hadess_owner_stream).await;
    drop_stream_bounded(upower_owner_stream).await;
}

async fn recv_optional_cmd(
    cmd_rx: &mut Option<mpsc::Receiver<PowerProfile>>,
) -> Option<PowerProfile> {
    match cmd_rx.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Switches the active system power profile after verifying that the service is present
/// and advertises `profile` in `Profiles`.
///
/// Targets the service's resolved unique bus owner so disappearing services can never be
/// D-Bus-activated or swapped mid-call. Returns `Ok(Some(state))` with the refreshed
/// snapshot on success, `Ok(None)` if the service disappeared during the request, or
/// `Err` if `profile` is unsupported or the D-Bus setter fails while the service is present.
pub async fn set_power_profile(
    system_conn: &zbus::Connection,
    profile: PowerProfile,
) -> Result<Option<PowerProfilesState>, String> {
    let Some((endpoint, owner, current)) = resolve_active_endpoint_once(system_conn).await else {
        return Ok(None);
    };
    if !current.available.contains(&profile) {
        return Err(format!(
            "power profile `{}` is not supported by this host",
            profile.as_dbus_name()
        ));
    }

    let props = PropertiesProxy::builder(system_conn)
        .destination(owner.as_str())
        .path(endpoint.path)
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .map_err(|err| format!("failed to build PowerProfiles proxy: {err}"))?;
    let iface = InterfaceName::try_from(endpoint.interface)
        .map_err(|err| format!("invalid PowerProfiles interface: {err}"))?;

    match tokio::time::timeout(
        DBUS_METHOD_TIMEOUT,
        props.set(
            iface,
            "ActiveProfile",
            &Variant::from(profile.as_dbus_name()),
        ),
    )
    .await
    {
        Ok(Ok(())) => Ok(resolve_active_endpoint_once(system_conn)
            .await
            .map(|(_, _, state)| state)),
        Ok(Err(err)) => {
            if resolve_active_endpoint_once(system_conn).await.is_none() {
                tracing::debug!("power profiles service disappeared during profile change");
                Ok(None)
            } else {
                Err(format!(
                    "failed to set power profile `{}`: {err}",
                    profile.as_dbus_name()
                ))
            }
        }
        Err(_) => Err(format!(
            "timed out setting power profile `{}`",
            profile.as_dbus_name()
        )),
    }
}

enum SubscribeOutcome {
    Stream(Box<zbus::MessageStream>),
    Error,
    Shutdown,
}

async fn subscribe_properties(
    conn: &zbus::Connection,
    endpoint: Endpoint,
    shutdown: &mut watch::Receiver<bool>,
) -> SubscribeOutcome {
    let rule = match zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(endpoint.service)
        .path(endpoint.path)
        .interface("org.freedesktop.DBus.Properties")
        .member("PropertiesChanged")
        .add_arg(endpoint.interface)
        .build()
    {
        Ok(rule) => rule,
        Err(err) => {
            tracing::warn!(error = %err, "failed to construct PowerProfiles match rule");
            return SubscribeOutcome::Error;
        }
    };
    let Some(res) = run_cancellable(
        shutdown,
        zbus::MessageStream::for_match_rule(rule, conn, None),
    )
    .await
    else {
        return SubscribeOutcome::Shutdown;
    };
    match res {
        Ok(stream) => SubscribeOutcome::Stream(Box::new(stream)),
        Err(err) => {
            tracing::warn!(error = %err, "failed to subscribe to PowerProfiles PropertiesChanged");
            SubscribeOutcome::Error
        }
    }
}

async fn emit_if_changed(
    tx: &async_channel::Sender<ServiceEvent>,
    last_emitted: &mut Option<Option<PowerProfilesState>>,
    next: Option<PowerProfilesState>,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    if last_emitted.as_ref() == Some(&next) {
        return true;
    }
    *last_emitted = Some(next.clone());
    send_cancellable(tx, ServiceEvent::PowerProfiles(next), shutdown).await
}

async fn resolve_service_owner(
    conn: &zbus::Connection,
    name: &'static str,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<Option<String>> {
    let dbus =
        match run_cancellable_timeout(shutdown, DBUS_CALL_TIMEOUT, DBusProxy::new(conn)).await? {
            Ok(Ok(proxy)) => proxy,
            Ok(Err(_)) | Err(_) => return Some(None),
        };
    let Ok(bus_name) = BusName::try_from(name) else {
        return Some(None);
    };
    match run_cancellable_timeout(shutdown, DBUS_CALL_TIMEOUT, dbus.get_name_owner(bus_name))
        .await?
    {
        Ok(Ok(owner)) => Some(Some(owner.as_str().to_owned())),
        Ok(Err(_)) | Err(_) => Some(None),
    }
}

async fn fetch_active_power_profiles(
    conn: &zbus::Connection,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<Option<PowerProfilesState>> {
    for endpoint in ENDPOINTS {
        let Some(owner) = resolve_service_owner(conn, endpoint.service, shutdown).await? else {
            continue;
        };
        let state = fetch_endpoint_state(conn, endpoint, &owner, shutdown).await?;
        if state.is_some() {
            return Some(state);
        }
    }
    Some(None)
}

async fn fetch_endpoint_state(
    conn: &zbus::Connection,
    endpoint: Endpoint,
    owner: &str,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<Option<PowerProfilesState>> {
    let proxy = match run_cancellable_timeout(
        shutdown,
        DBUS_CALL_TIMEOUT,
        PropertiesProxy::builder(conn)
            .destination(owner)
            .path(endpoint.path)
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .await?
    {
        Ok(Ok(proxy)) => proxy,
        Ok(Err(err)) => {
            tracing::debug!(error = %err, "failed to build PowerProfiles PropertiesProxy");
            return Some(None);
        }
        Err(_) => {
            tracing::debug!("timed out building PowerProfiles PropertiesProxy");
            return Some(None);
        }
    };

    let Ok(iface) = InterfaceName::try_from(endpoint.interface) else {
        return Some(None);
    };
    let props =
        match run_cancellable_timeout(shutdown, DBUS_CALL_TIMEOUT, proxy.get_all(iface)).await? {
            Ok(Ok(props)) => props,
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "PowerProfiles properties unavailable");
                return Some(None);
            }
            Err(_) => {
                tracing::debug!("timed out reading PowerProfiles properties");
                return Some(None);
            }
        };

    Some(project_power_profiles(&props))
}

async fn resolve_active_endpoint_once(
    conn: &zbus::Connection,
) -> Option<(Endpoint, String, PowerProfilesState)> {
    let dbus = tokio::time::timeout(DBUS_CALL_TIMEOUT, DBusProxy::new(conn))
        .await
        .ok()?
        .ok()?;
    for endpoint in ENDPOINTS {
        let Ok(bus_name) = BusName::try_from(endpoint.service) else {
            continue;
        };
        let Ok(Ok(owner)) =
            tokio::time::timeout(DBUS_CALL_TIMEOUT, dbus.get_name_owner(bus_name)).await
        else {
            continue;
        };
        let owner = owner.as_str().to_owned();
        if let Some(state) = fetch_endpoint_state_once(conn, endpoint, &owner).await {
            return Some((endpoint, owner, state));
        }
    }
    None
}

async fn fetch_endpoint_state_once(
    conn: &zbus::Connection,
    endpoint: Endpoint,
    owner: &str,
) -> Option<PowerProfilesState> {
    let proxy = tokio::time::timeout(
        DBUS_CALL_TIMEOUT,
        PropertiesProxy::builder(conn)
            .destination(owner)
            .path(endpoint.path)
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .await
    .ok()?
    .ok()?;
    let iface = InterfaceName::try_from(endpoint.interface).ok()?;
    let props = tokio::time::timeout(DBUS_CALL_TIMEOUT, proxy.get_all(iface))
        .await
        .ok()?
        .ok()?;
    project_power_profiles(&props)
}
