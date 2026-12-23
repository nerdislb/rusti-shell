//! System tray backend implementing `org.kde.StatusNotifierWatcher`,
//! `org.kde.StatusNotifierItem` inspection/activation, ARGB32 pixmap validation,
//! and `com.canonical.dbusmenu` parsing and click dispatch over session D-Bus.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use tokio::sync::{Notify, watch};
use tokio::task::{AbortHandle, JoinSet};
use zbus::fdo::{DBusProxy, PropertiesProxy, RequestNameFlags, RequestNameReply};
use zbus::message::Header;
use zbus::names::{BusName, InterfaceName, WellKnownName};
use zbus::object_server::SignalEmitter;
use zbus::proxy::CacheProperties;
use zbus::{ObjectPath, OwnedVariant, Signature, Structure, Variant};

use crate::{
    DBUS_CALL_TIMEOUT, DBUS_METHOD_TIMEOUT, ServiceEvent, TrayItem, TrayMenuItem, TrayPixmap,
    decode_name_owner_changed, drop_stream_bounded, next_stream_item, run_cancellable,
    run_cancellable_timeout, send_cancellable, variant_bool, variant_non_empty_string, variant_str,
};

const WATCHER_SERVICE: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const SNI_INTERFACE: &str = "org.kde.StatusNotifierItem";
const SNI_DEFAULT_PATH: &str = "/StatusNotifierItem";

const MAX_PIXMAP_DIM: i32 = 512;
const DEFAULT_TRAY_ICON_PX: i32 = 24;
const MAX_DBUSMENU_DEPTH: usize = 4;
const MAX_VARIANT_UNWRAP_HOPS: usize = 8;
const SIGNAL_DEBOUNCE: Duration = Duration::from_millis(50);
const WATCHER_CLEANUP_TIMEOUT: Duration = Duration::from_millis(250);

type DbusMenuLayoutTuple = (i32, HashMap<String, OwnedVariant>, Vec<OwnedVariant>);

#[zbus::proxy(interface = "org.kde.StatusNotifierItem")]
trait StatusNotifierItem {
    #[zbus(name = "Activate")]
    fn activate(&self, x: i32, y: i32) -> zbus::Result<()>;
}

#[zbus::proxy(interface = "com.canonical.dbusmenu")]
trait DBusMenu {
    #[zbus(name = "AboutToShow")]
    fn about_to_show(&self, id: i32) -> zbus::Result<bool>;

    #[zbus(name = "GetLayout")]
    fn get_layout(
        &self,
        parent_id: i32,
        recursion_depth: i32,
        property_names: &[&str],
    ) -> zbus::Result<(u32, DbusMenuLayoutTuple)>;

    #[zbus(name = "Event")]
    fn event(
        &self,
        id: i32,
        event_id: &str,
        data: &Variant<'_>,
        timestamp: u32,
    ) -> zbus::Result<()>;
}

/// Validates and converts an SNI network-byte-order ARGB32 pixmap (`[A, R, G, B]`)
/// into an RGBA8 [`TrayPixmap`] (`[R, G, B, A]`).
///
/// Rejects non-positive dimensions, dimensions exceeding `512` px, arithmetic overflow,
/// and mismatched byte lengths without panicking.
#[must_use]
pub fn decode_sni_argb32_pixmap(width: i32, height: i32, argb_bytes: &[u8]) -> Option<TrayPixmap> {
    let (w, h, expected_len) = validated_sni_pixmap_layout(width, height)?;
    if argb_bytes.len() != expected_len {
        return None;
    }

    let mut rgba = Vec::with_capacity(expected_len);
    let (pixels, remainder) = argb_bytes.as_chunks::<4>();
    if !remainder.is_empty() {
        return None;
    }
    for &[a, r, g, b] in pixels {
        rgba.extend_from_slice(&[r, g, b, a]);
    }

    Some(TrayPixmap {
        width: w,
        height: h,
        rgba,
    })
}

/// Selects and decodes the valid SNI pixmap whose dimensions are closest to `target_px`,
/// skipping any malformed or oversized entries.
///
/// On equal distance ties, prefers icons at least `target_px` wide/tall so downscaling
/// yields a sharper tray icon than upscaling.
#[must_use]
pub fn select_best_sni_pixmap(
    pixmaps: &[(i32, i32, Vec<u8>)],
    target_px: i32,
) -> Option<TrayPixmap> {
    let target = i64::from(target_px.max(1));

    let best = pixmaps
        .iter()
        .filter(|(w, h, bytes)| {
            validated_sni_pixmap_layout(*w, *h)
                .is_some_and(|(_, _, expected_len)| bytes.len() == expected_len)
        })
        .min_by_key(|(w, h, _)| {
            let dist = (i64::from(*w) - target).abs() + (i64::from(*h) - target).abs();
            let smaller_than_target = i64::from((*w).min(*h)) < target;
            let area = i64::from(*w) * i64::from(*h);
            (dist, smaller_than_target, std::cmp::Reverse(area))
        })?;

    decode_sni_argb32_pixmap(best.0, best.1, &best.2)
}

fn validate_sni_pixmap_dimensions(width: i32, height: i32) -> bool {
    width > 0 && height > 0 && width <= MAX_PIXMAP_DIM && height <= MAX_PIXMAP_DIM
}

fn validated_sni_pixmap_layout(width: i32, height: i32) -> Option<(u32, u32, usize)> {
    if !validate_sni_pixmap_dimensions(width, height) {
        return None;
    }
    let w = u32::try_from(width).ok()?;
    let h = u32::try_from(height).ok()?;
    let w_usize = usize::try_from(w).ok()?;
    let h_usize = usize::try_from(h).ok()?;
    let expected_len = w_usize.checked_mul(h_usize)?.checked_mul(4)?;
    Some((w, h, expected_len))
}

/// Recursively parses a `com.canonical.dbusmenu` `GetLayout` root node (`(ia{sv}av)`)
/// into visible [`TrayMenuItem`] entries.
///
/// Enforces a hard recursion limit (`MAX_DBUSMENU_DEPTH = 4`) so malformed or deeply
/// nested trees cannot overflow the stack, and skips items where `visible == false`.
#[must_use]
pub fn parse_dbusmenu_layout(root: &OwnedVariant) -> Vec<TrayMenuItem> {
    let mut remaining = 512;
    let children = match unwrap_variant(root) {
        Variant::Structure(s) if s.fields().len() == 3 => &s.fields()[2],
        Variant::Array(_) => root,
        _ => return Vec::new(),
    };
    parse_dbusmenu_children(children, 0, &mut remaining)
}

fn parse_dbusmenu_children(
    variant: &Variant<'_>,
    depth: usize,
    remaining: &mut usize,
) -> Vec<TrayMenuItem> {
    if depth >= MAX_DBUSMENU_DEPTH {
        return Vec::new();
    }
    let Variant::Array(arr) = unwrap_variant(variant) else {
        return Vec::new();
    };
    if arr.element_signature() == &Signature::U8 {
        return Vec::new();
    }
    let mut items = Vec::new();
    for elem in arr.inner() {
        // Charge malformed and hidden nodes too, across all submenus.
        if *remaining == 0 {
            break;
        }
        *remaining -= 1;
        if let Some(item) = parse_dbusmenu_item(elem, depth, remaining) {
            items.push(item);
        }
    }
    items
}

fn parse_dbusmenu_item(
    variant: &Variant<'_>,
    depth: usize,
    remaining: &mut usize,
) -> Option<TrayMenuItem> {
    if depth >= MAX_DBUSMENU_DEPTH {
        return None;
    }
    let Variant::Structure(structure) = unwrap_variant(variant) else {
        return None;
    };
    let fields = structure.fields();
    if fields.len() != 3 {
        return None;
    }

    let id = variant_to_i32(&fields[0])?;
    let Variant::Dict(props) = unwrap_variant(&fields[1]) else {
        return None;
    };

    let mut label = String::new();
    let mut enabled = true;
    let mut visible = true;
    let mut is_separator = false;
    let mut toggle_type: Option<String> = None;
    let mut toggle_state: Option<i32> = None;

    for (raw_key, raw_val) in props.iter() {
        let Variant::Str(key) = unwrap_variant(raw_key) else {
            continue;
        };
        let val = unwrap_variant(raw_val);
        match key.as_str() {
            "label" => {
                if let Variant::Str(s) = val {
                    label = s.as_str().to_owned();
                }
            }
            "enabled" => {
                if let Variant::Bool(b) = val {
                    enabled = *b;
                }
            }
            "visible" => {
                if let Variant::Bool(b) = val {
                    visible = *b;
                }
            }
            "type" => {
                if let Variant::Str(s) = val {
                    is_separator = s.as_str() == "separator";
                }
            }
            "toggle-type" => {
                if let Variant::Str(s) = val {
                    let trimmed = s.as_str().trim();
                    if !trimmed.is_empty() {
                        toggle_type = Some(trimmed.to_owned());
                    }
                }
            }
            "toggle-state" => {
                if let Some(state) = variant_to_i32(val) {
                    toggle_state = Some(state);
                }
            }
            _ => {}
        }
    }

    if !visible {
        return None;
    }

    let children = parse_dbusmenu_children(&fields[2], depth + 1, remaining);

    Some(TrayMenuItem {
        id,
        label,
        enabled,
        visible,
        is_separator,
        toggle_type,
        toggle_state,
        children,
    })
}

fn unwrap_variant<'a>(mut variant: &'a Variant<'a>) -> &'a Variant<'a> {
    let mut hops = 0;
    while let Variant::Variant(inner) = variant {
        variant = inner.as_ref();
        hops += 1;
        if hops >= MAX_VARIANT_UNWRAP_HOPS {
            break;
        }
    }
    variant
}

fn variant_to_i32(variant: &Variant<'_>) -> Option<i32> {
    match unwrap_variant(variant) {
        Variant::I32(v) => Some(*v),
        Variant::U32(v) => i32::try_from(*v).ok(),
        Variant::I16(v) => Some(i32::from(*v)),
        Variant::U16(v) => Some(i32::from(*v)),
        _ => None,
    }
}

#[derive(Debug, Clone)]
struct RegisteredItem {
    id: String,
    service: String,
    object_path: String,
    owner: String,
    generation: u64,
}

#[derive(Debug, Default)]
struct TrayRegistry {
    items: HashMap<String, RegisteredItem>,
    dirty: HashSet<String>,
    hosts: Vec<(String, String)>,
    next_generation: u64,
}

impl TrayRegistry {
    fn bump_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1);
        self.next_generation
    }

    fn register_item(
        &mut self,
        service: String,
        object_path: String,
        owner: String,
    ) -> (String, bool) {
        let canonical_id = format!("{service}{object_path}");
        let generation = self.bump_generation();
        let inserted = !self.items.contains_key(&canonical_id);
        self.items.insert(
            canonical_id.clone(),
            RegisteredItem {
                id: canonical_id.clone(),
                service,
                object_path,
                owner,
                generation,
            },
        );
        self.dirty.insert(canonical_id.clone());
        (canonical_id, inserted)
    }

    fn registered_item_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.items.keys().cloned().collect();
        ids.sort();
        ids
    }

    fn evict_by_name(&mut self, vanished_name: &str) -> Vec<String> {
        let evicted: Vec<String> = self
            .items
            .values()
            .filter(|entry| entry.service == vanished_name || entry.owner == vanished_name)
            .map(|entry| entry.id.clone())
            .collect();
        for id in &evicted {
            self.items.remove(id);
            self.dirty.remove(id);
        }
        self.hosts
            .retain(|(svc, owner)| svc != vanished_name && owner != vanished_name);
        evicted
    }

    fn update_service_owner(&mut self, bus_name: &str, new_owner: &str) -> bool {
        let matching_ids: Vec<String> = self
            .items
            .values()
            .filter(|entry| entry.service == bus_name)
            .map(|entry| entry.id.clone())
            .collect();
        if matching_ids.is_empty() {
            return false;
        }
        for id in matching_ids {
            let generation = self.bump_generation();
            if let Some(entry) = self.items.get_mut(&id) {
                entry.owner = new_owner.to_owned();
                entry.generation = generation;
                self.dirty.insert(id);
            }
        }
        true
    }

    fn mark_dirty_ids(&mut self, ids: impl IntoIterator<Item = String>) {
        for id in ids {
            if self.items.contains_key(&id) {
                let generation = self.bump_generation();
                if let Some(entry) = self.items.get_mut(&id) {
                    entry.generation = generation;
                    self.dirty.insert(id);
                }
            }
        }
    }

    fn take_dirty_items(&mut self, limit: usize) -> Vec<RegisteredItem> {
        let dirty_ids: Vec<String> = self.dirty.iter().take(limit).cloned().collect();
        for id in &dirty_ids {
            self.dirty.remove(id);
        }
        dirty_ids
            .into_iter()
            .filter_map(|id| self.items.get(&id).cloned())
            .collect()
    }

    fn find_matching_ids(&self, sender: &str, path: Option<&str>) -> Vec<String> {
        self.items
            .values()
            .filter(|entry| {
                (entry.owner == sender || entry.service == sender)
                    && path.is_none_or(|p| entry.object_path == p)
            })
            .map(|entry| entry.id.clone())
            .collect()
    }
}

struct StatusNotifierWatcher {
    registry: Arc<StdMutex<TrayRegistry>>,
    wake: Arc<Notify>,
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl StatusNotifierWatcher {
    #[zbus(name = "RegisterStatusNotifierItem")]
    async fn register_status_notifier_item(
        &self,
        service: &str,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let owner = header
            .sender()
            .ok_or_else(|| {
                zbus::fdo::Error::InvalidArgs(
                    "missing D-Bus sender on RegisterStatusNotifierItem".to_owned(),
                )
            })?
            .as_str()
            .to_owned();

        let (bus_name, object_path) =
            parse_registration_target(service, &owner).map_err(zbus::fdo::Error::InvalidArgs)?;
        let owned_by_sender = match &bus_name {
            BusName::Unique(name) => name.as_str() == owner,
            BusName::WellKnown(_) => {
                let lookup = async {
                    let dbus = DBusProxy::builder(emitter.connection())
                        .cache_properties(CacheProperties::No)
                        .build()
                        .await?;
                    dbus.get_name_owner(bus_name.clone()).await
                };
                matches!(
                    tokio::time::timeout(DBUS_CALL_TIMEOUT, lookup).await,
                    Ok(Ok(actual)) if actual.as_str() == owner
                )
            }
        };
        if !owned_by_sender {
            return Err(zbus::fdo::Error::AccessDenied(
                "StatusNotifierItem name must be owned by the sender".to_owned(),
            ));
        }

        let (canonical_id, inserted) = match self.registry.lock() {
            Ok(mut guard) => {
                if object_path.len() > 1024
                    || (!guard
                        .items
                        .contains_key(&format!("{bus_name}{object_path}"))
                        && (guard.items.len() >= 64
                            || guard
                                .items
                                .values()
                                .filter(|item| item.owner == owner)
                                .count()
                                >= 8))
                {
                    return Err(zbus::fdo::Error::LimitsExceeded(
                        "Tray item limit exceeded".into(),
                    ));
                }
                guard.register_item(bus_name.to_string(), object_path, owner)
            }
            Err(_) => {
                return Err(zbus::fdo::Error::Failed(
                    "tray registry lock poisoned".to_owned(),
                ));
            }
        };

        if inserted {
            let _ = Self::status_notifier_item_registered(&emitter, &canonical_id).await;
            let _ = self
                .registered_status_notifier_items_changed(&emitter)
                .await;
        }
        self.wake.notify_one();
        Ok(())
    }

    #[zbus(name = "RegisterStatusNotifierHost")]
    async fn register_status_notifier_host(
        &self,
        service: &str,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let trimmed = service.trim();
        if trimmed.is_empty() {
            return Err(zbus::fdo::Error::InvalidArgs(
                "StatusNotifierHost service name cannot be empty".to_owned(),
            ));
        }
        let owner = header
            .sender()
            .map(|s| s.as_str().to_owned())
            .unwrap_or_default();
        if let Ok(mut guard) = self.registry.lock()
            && !guard.hosts.iter().any(|(existing, _)| existing == trimmed)
        {
            if guard.hosts.len() >= 64
                || trimmed.len() > 255
                || guard
                    .hosts
                    .iter()
                    .filter(|(_, sender)| sender == &owner)
                    .count()
                    >= 8
            {
                return Err(zbus::fdo::Error::LimitsExceeded(
                    "Tray host limit exceeded".into(),
                ));
            }
            guard.hosts.push((trimmed.to_owned(), owner));
        }
        let _ = Self::status_notifier_host_registered(&emitter).await;
        let _ = self
            .is_status_notifier_host_registered_changed(&emitter)
            .await;
        Ok(())
    }

    #[zbus(property, name = "RegisteredStatusNotifierItems")]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        self.registry
            .lock()
            .map(|guard| guard.registered_item_ids())
            .unwrap_or_default()
    }

    #[zbus(property, name = "IsStatusNotifierHostRegistered")]
    fn is_status_notifier_host_registered(&self) -> bool {
        // rusti itself acts as the active StatusNotifierHost.
        true
    }

    #[zbus(property, name = "ProtocolVersion")]
    fn protocol_version(&self) -> i32 {
        0
    }

    #[zbus(signal, name = "StatusNotifierItemRegistered")]
    async fn status_notifier_item_registered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal, name = "StatusNotifierItemUnregistered")]
    async fn status_notifier_item_unregistered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal, name = "StatusNotifierHostRegistered")]
    async fn status_notifier_host_registered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

fn parse_registration_target<'a>(
    service: &'a str,
    caller_unique_name: &'a str,
) -> Result<(BusName<'a>, String), String> {
    let raw = service.trim();
    if raw.is_empty() {
        return Err("StatusNotifierItem service argument is empty".to_owned());
    }

    let (bus_name, object_path) = if raw.starts_with('/') {
        (caller_unique_name, raw.to_owned())
    } else if let Some((bus, rest)) = raw.split_once('/') {
        (bus, format!("/{rest}"))
    } else {
        (raw, SNI_DEFAULT_PATH.to_owned())
    };

    let bus_name = BusName::try_from(bus_name)
        .map_err(|err| format!("invalid StatusNotifierItem bus name `{bus_name}`: {err}"))?;
    ObjectPath::try_from(object_path.as_str())
        .map_err(|err| format!("invalid StatusNotifierItem object path `{object_path}`: {err}"))?;

    Ok((bus_name, object_path))
}

fn parse_sni_item_id(item_id: &str) -> Result<(String, String), String> {
    let trimmed = item_id.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') {
        return Err(format!("invalid tray item id `{item_id}`"));
    }
    let (bus_name, object_path) = if let Some((bus, rest)) = trimmed.split_once('/') {
        (bus.to_owned(), format!("/{rest}"))
    } else {
        (trimmed.to_owned(), SNI_DEFAULT_PATH.to_owned())
    };

    BusName::try_from(bus_name.as_str())
        .map_err(|err| format!("invalid tray item bus name `{bus_name}`: {err}"))?;
    ObjectPath::try_from(object_path.as_str())
        .map_err(|err| format!("invalid tray item object path `{object_path}`: {err}"))?;

    Ok((bus_name, object_path))
}

/// Hosts `org.kde.StatusNotifierWatcher` on `session_conn`, inspects registered
/// `org.kde.StatusNotifierItem` peers with bounded timeouts, evicts disconnected clients
/// on `NameOwnerChanged`, and publishes [`ServiceEvent::Tray`] snapshots.
///
/// Acquires `org.kde.StatusNotifierWatcher` with [`RequestNameFlags::DO_NOT_QUEUE`] only.
/// If another shell already owns the watcher name, logs a single warning, emits an empty
/// tray snapshot, and returns gracefully without failing startup.
pub async fn run_tray_watcher(
    session_conn: zbus::Connection,
    tx: async_channel::Sender<ServiceEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    if *shutdown.borrow_and_update() || tx.is_closed() {
        return;
    }

    // Subscribe before exporting the watcher: the first registrant may disconnect
    // as soon as the bus publishes our name.
    let owner_rule = match zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .build()
    {
        Ok(rule) => rule,
        Err(err) => {
            tracing::warn!(error = %err, "failed to build NameOwnerChanged match rule for tray");
            return;
        }
    };
    let Some(Ok(Ok(mut owner_stream))) = run_cancellable_timeout(
        &mut shutdown,
        DBUS_CALL_TIMEOUT,
        zbus::MessageStream::for_match_rule(owner_rule, &session_conn, None),
    )
    .await
    else {
        tracing::debug!("tray owner subscription unavailable or cancelled");
        return;
    };

    let registry = Arc::new(StdMutex::new(TrayRegistry::default()));
    let wake = Arc::new(Notify::new());
    let watcher = StatusNotifierWatcher {
        registry: Arc::clone(&registry),
        wake: Arc::clone(&wake),
    };

    let registered_obj = match run_cancellable(
        &mut shutdown,
        session_conn.object_server().at(WATCHER_PATH, watcher),
    )
    .await
    {
        Some(Ok(None)) => true,
        Some(Ok(Some(_))) => {
            tracing::warn!(
                path = WATCHER_PATH,
                "StatusNotifierWatcher object already registered on connection; tray disabled"
            );
            let _ = send_cancellable(&tx, ServiceEvent::Tray(Vec::new()), &mut shutdown).await;
            return;
        }
        Some(Err(err)) => {
            tracing::warn!(
                error = %err,
                "failed to export StatusNotifierWatcher on session bus; tray disabled"
            );
            let _ = send_cancellable(&tx, ServiceEvent::Tray(Vec::new()), &mut shutdown).await;
            return;
        }
        None => return,
    };

    let acquired = acquire_watcher_name(&session_conn, &mut shutdown).await;
    match acquired {
        Some(true) => {}
        Some(false) => {
            if registered_obj {
                let _ = tokio::time::timeout(
                    WATCHER_CLEANUP_TIMEOUT,
                    session_conn
                        .object_server()
                        .remove::<StatusNotifierWatcher, _>(WATCHER_PATH),
                )
                .await;
            }
            let _ = send_cancellable(&tx, ServiceEvent::Tray(Vec::new()), &mut shutdown).await;
            return;
        }
        None => {
            if registered_obj {
                let _ = tokio::time::timeout(
                    WATCHER_CLEANUP_TIMEOUT,
                    session_conn
                        .object_server()
                        .remove::<StatusNotifierWatcher, _>(WATCHER_PATH),
                )
                .await;
            }
            return;
        }
    }

    let sni_rule = match zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(SNI_INTERFACE)
        .build()
    {
        Ok(rule) => rule,
        Err(err) => {
            tracing::warn!(error = %err, "failed to build StatusNotifierItem signal match rule");
            drop_stream_bounded(owner_stream).await;
            cleanup_watcher(&session_conn).await;
            return;
        }
    };

    let Some(Ok(mut sni_stream)) = run_cancellable(
        &mut shutdown,
        zbus::MessageStream::for_match_rule(sni_rule, &session_conn, None),
    )
    .await
    .map(|res| {
        res.inspect_err(|err| {
            tracing::warn!(error = %err, "failed to subscribe to StatusNotifierItem signals");
        })
    }) else {
        drop_stream_bounded(owner_stream).await;
        cleanup_watcher(&session_conn).await;
        return;
    };

    let mut last_emitted: Option<Vec<TrayItem>> = None;
    let mut cached_items: HashMap<String, TrayItem> = HashMap::new();
    let mut in_flight: HashMap<String, AbortHandle> = HashMap::new();
    let mut queries: JoinSet<(String, u64, Option<TrayItem>)> = JoinSet::new();
    let mut pending_sni_refresh: HashSet<String> = HashSet::new();
    let coalesce_timer = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(coalesce_timer);

    if !emit_tray_if_changed(&tx, &mut last_emitted, Vec::new(), &mut shutdown).await {
        drop_stream_bounded(sni_stream).await;
        drop_stream_bounded(owner_stream).await;
        cleanup_watcher(&session_conn).await;
        return;
    }

    // Drain any registrations that arrived between acquiring the bus name and entering the loop.
    spawn_dirty_queries(&session_conn, &registry, &mut in_flight, &mut queries);

    loop {
        if *shutdown.borrow_and_update() || tx.is_closed() {
            break;
        }

        let has_pending_refresh = !pending_sni_refresh.is_empty();
        let has_queries = !queries.is_empty();

        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            () = wake.notified() => {
                spawn_dirty_queries(&session_conn, &registry, &mut in_flight, &mut queries);
            }
            () = &mut coalesce_timer, if has_pending_refresh => {
                let ids: Vec<String> = pending_sni_refresh.drain().collect();
                if let Ok(mut guard) = registry.lock() {
                    guard.mark_dirty_ids(ids);
                }
                spawn_dirty_queries(&session_conn, &registry, &mut in_flight, &mut queries);
            }
            Some(join_res) = queries.join_next_with_id(), if has_queries => {
                // Refill the freed slot even after a failed or superseded query.
                spawn_dirty_queries(&session_conn, &registry, &mut in_flight, &mut queries);
                if let Ok((task_id, (item_id, generation, maybe_item))) = join_res {
                    // A completed task can race cancellation. Never remove its replacement.
                    if in_flight.get(&item_id).map(AbortHandle::id) != Some(task_id) {
                        continue;
                    }
                    in_flight.remove(&item_id);
                    let current_generation = registry
                        .lock()
                        .ok()
                        .and_then(|guard| guard.items.get(&item_id).map(|entry| entry.generation));
                    if current_generation == Some(generation)
                        && let Some(item) = maybe_item
                    {
                        cached_items.insert(item_id, item);
                        let snapshot = sorted_tray_items(&cached_items);
                        if !emit_tray_if_changed(&tx, &mut last_emitted, snapshot, &mut shutdown).await {
                            break;
                        }
                    }
                }
            }
            maybe_owner = next_stream_item(&mut owner_stream) => {
                let Some(Ok(msg)) = maybe_owner else {
                    break;
                };
                let Some((name, _old_owner, new_owner)) = decode_name_owner_changed(&msg) else {
                    continue;
                };
                if new_owner.is_empty() {
                    let evicted = registry
                        .lock()
                        .map(|mut guard| guard.evict_by_name(&name))
                        .unwrap_or_default();
                    if !evicted.is_empty() {
                        for id in &evicted {
                            cached_items.remove(id);
                            if let Some(query) = in_flight.remove(id) {
                                query.abort();
                            }
                            pending_sni_refresh.remove(id);
                        }
                        emit_unregistered_signals(&session_conn, &evicted).await;
                        let snapshot = sorted_tray_items(&cached_items);
                        if !emit_tray_if_changed(
                            &tx,
                            &mut last_emitted,
                            snapshot,
                            &mut shutdown,
                        )
                        .await
                        {
                            break;
                        }
                    }
                } else {
                    let updated = registry
                        .lock()
                        .map(|mut guard| guard.update_service_owner(&name, &new_owner))
                        .unwrap_or(false);
                    if updated {
                        spawn_dirty_queries(&session_conn, &registry, &mut in_flight, &mut queries);
                    }
                }
            }
            maybe_sni = next_stream_item(&mut sni_stream) => {
                let Some(Ok(msg)) = maybe_sni else {
                    break;
                };
                let header = msg.header();
                let Some(sender) = header.sender().map(|s| s.as_str()) else {
                    continue;
                };
                let path = header.path().map(|p| p.as_str());
                let matched_ids = registry
                    .lock()
                    .map(|guard| guard.find_matching_ids(sender, path))
                    .unwrap_or_default();
                if !matched_ids.is_empty() {
                    let was_empty = pending_sni_refresh.is_empty();
                    pending_sni_refresh.extend(matched_ids);
                    if was_empty {
                        coalesce_timer
                            .as_mut()
                            .reset(tokio::time::Instant::now() + SIGNAL_DEBOUNCE);
                    }
                }
            }
        }
    }

    queries.abort_all();
    drop_stream_bounded(sni_stream).await;
    drop_stream_bounded(owner_stream).await;
    cleanup_watcher(&session_conn).await;
}

async fn acquire_watcher_name(
    conn: &zbus::Connection,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<bool> {
    let dbus =
        match run_cancellable_timeout(shutdown, DBUS_CALL_TIMEOUT, DBusProxy::new(conn)).await? {
            Ok(Ok(proxy)) => proxy,
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "failed to create DBusProxy for tray watcher");
                return Some(false);
            }
            Err(_) => {
                tracing::warn!("timed out creating DBusProxy for tray watcher");
                return Some(false);
            }
        };

    let Ok(name) = WellKnownName::try_from(WATCHER_SERVICE) else {
        return Some(false);
    };

    match run_cancellable_timeout(
        shutdown,
        DBUS_CALL_TIMEOUT,
        dbus.request_name(name, RequestNameFlags::DO_NOT_QUEUE),
    )
    .await?
    {
        // AlreadyOwner is another component's claim on the shared connection.
        Ok(Ok(RequestNameReply::PrimaryOwner)) => Some(true),
        Ok(Ok(reply)) => {
            tracing::warn!(
                service = WATCHER_SERVICE,
                reply = %reply,
                "StatusNotifierWatcher is already owned on the session bus; system tray watcher disabled"
            );
            Some(false)
        }
        Ok(Err(err)) => {
            tracing::warn!(
                service = WATCHER_SERVICE,
                error = %err,
                "failed to acquire StatusNotifierWatcher on session bus; system tray watcher disabled"
            );
            Some(false)
        }
        Err(_) => {
            tracing::warn!(
                service = WATCHER_SERVICE,
                "timed out requesting StatusNotifierWatcher on session bus; system tray watcher disabled"
            );
            Some(false)
        }
    }
}

async fn cleanup_watcher(conn: &zbus::Connection) {
    if let Ok(Ok(dbus)) = tokio::time::timeout(WATCHER_CLEANUP_TIMEOUT, DBusProxy::new(conn)).await
        && let Ok(name) = WellKnownName::try_from(WATCHER_SERVICE)
    {
        let _ = tokio::time::timeout(WATCHER_CLEANUP_TIMEOUT, dbus.release_name(name)).await;
    }
    let _ = tokio::time::timeout(
        WATCHER_CLEANUP_TIMEOUT,
        conn.object_server()
            .remove::<StatusNotifierWatcher, _>(WATCHER_PATH),
    )
    .await;
}

async fn emit_unregistered_signals(conn: &zbus::Connection, evicted: &[String]) {
    let Ok(iface_ref) = conn
        .object_server()
        .interface::<_, StatusNotifierWatcher>(WATCHER_PATH)
        .await
    else {
        return;
    };
    let emitter = iface_ref.signal_emitter();
    for id in evicted {
        let _ = tokio::time::timeout(
            WATCHER_CLEANUP_TIMEOUT,
            StatusNotifierWatcher::status_notifier_item_unregistered(emitter, id),
        )
        .await;
    }
    let iface = iface_ref.get().await;
    let _ = tokio::time::timeout(
        WATCHER_CLEANUP_TIMEOUT,
        iface.registered_status_notifier_items_changed(emitter),
    )
    .await;
}

fn spawn_dirty_queries(
    conn: &zbus::Connection,
    registry: &Arc<StdMutex<TrayRegistry>>,
    in_flight: &mut HashMap<String, AbortHandle>,
    queries: &mut JoinSet<(String, u64, Option<TrayItem>)>,
) {
    let dirty_items = registry
        .lock()
        .map(|mut guard| {
            // Dirty IDs have a newer generation. Cancel even when all slots are occupied.
            for id in &guard.dirty {
                if let Some(query) = in_flight.remove(id) {
                    query.abort();
                }
            }
            guard.take_dirty_items(16usize.saturating_sub(queries.len()))
        })
        .unwrap_or_default();

    for entry in dirty_items {
        let id = entry.id.clone();
        let conn = conn.clone();
        let query = queries.spawn(async move {
            let item = fetch_sni_item_bounded(&conn, &entry).await;
            (entry.id, entry.generation, item)
        });
        in_flight.insert(id, query);
    }
}

fn sorted_tray_items(cached: &HashMap<String, TrayItem>) -> Vec<TrayItem> {
    let mut items: Vec<TrayItem> = cached.values().cloned().collect();
    items.sort_by(|a, b| a.id.cmp(&b.id));
    items
}

async fn emit_tray_if_changed(
    tx: &async_channel::Sender<ServiceEvent>,
    last_emitted: &mut Option<Vec<TrayItem>>,
    next: Vec<TrayItem>,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    if last_emitted.as_ref() == Some(&next) {
        return true;
    }
    *last_emitted = Some(next.clone());
    send_cancellable(tx, ServiceEvent::Tray(next), shutdown).await
}

async fn fetch_sni_item_bounded(
    conn: &zbus::Connection,
    entry: &RegisteredItem,
) -> Option<TrayItem> {
    let query = async {
        let proxy = PropertiesProxy::builder(conn)
            .destination(entry.service.as_str())
            .path(entry.object_path.as_str())
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(|err| err.to_string())?;
        let iface = InterfaceName::try_from(SNI_INTERFACE).map_err(|err| err.to_string())?;
        proxy.get_all(iface).await.map_err(|err| err.to_string())
    };

    let mut props = match tokio::time::timeout(DBUS_CALL_TIMEOUT, query).await {
        Ok(Ok(props)) => props,
        Ok(Err(err)) => {
            tracing::debug!(
                item_id = %entry.id,
                error = %err,
                "StatusNotifierItem GetAll failed; skipping item"
            );
            return None;
        }
        Err(_) => {
            tracing::debug!(
                item_id = %entry.id,
                "StatusNotifierItem GetAll timed out; skipping unresponsive item"
            );
            return None;
        }
    };

    let needs_attention = variant_str(&props, "Status")
        .is_some_and(|status| status.eq_ignore_ascii_case("NeedsAttention"));

    let title = variant_non_empty_string(&props, "Title")
        .or_else(|| variant_non_empty_string(&props, "Id"))
        .unwrap_or_else(|| entry.service.clone());

    let tooltip = props
        .get("ToolTip")
        .map(extract_sni_tooltip)
        .unwrap_or_default();

    let icon_name = if needs_attention {
        variant_non_empty_string(&props, "AttentionIconName")
            .or_else(|| variant_non_empty_string(&props, "IconName"))
    } else {
        variant_non_empty_string(&props, "IconName")
    };

    let icon_theme_path = variant_non_empty_string(&props, "IconThemePath");

    let attention_pixmap = if needs_attention {
        props
            .remove("AttentionIconPixmap")
            .and_then(|val| select_best_sni_pixmap(&extract_sni_pixmaps(val), DEFAULT_TRAY_ICON_PX))
    } else {
        None
    };
    let pixmap = attention_pixmap.or_else(|| {
        props
            .remove("IconPixmap")
            .and_then(|val| select_best_sni_pixmap(&extract_sni_pixmaps(val), DEFAULT_TRAY_ICON_PX))
    });

    let menu_path = props.get("Menu").and_then(extract_sni_menu_path);
    let item_is_menu = variant_bool(&props, "ItemIsMenu").unwrap_or(false);

    Some(TrayItem {
        id: entry.id.clone(),
        service: entry.service.clone(),
        object_path: entry.object_path.clone(),
        title,
        tooltip,
        icon_name,
        icon_theme_path,
        pixmap,
        menu_path,
        item_is_menu,
    })
}

fn extract_sni_tooltip(val: &OwnedVariant) -> String {
    match unwrap_variant(val) {
        Variant::Str(s) => s.as_str().trim().to_owned(),
        Variant::Structure(structure) => {
            let fields = structure.fields();
            let title = fields
                .get(2)
                .and_then(|v| match unwrap_variant(v) {
                    Variant::Str(s) => Some(s.as_str().trim()),
                    _ => None,
                })
                .unwrap_or("");
            let body = fields
                .get(3)
                .and_then(|v| match unwrap_variant(v) {
                    Variant::Str(s) => Some(s.as_str().trim()),
                    _ => None,
                })
                .unwrap_or("");
            match (title.is_empty(), body.is_empty()) {
                (false, false) => format!("{title}\n{body}"),
                (false, true) => title.to_owned(),
                (true, false) => body.to_owned(),
                (true, true) => String::new(),
            }
        }
        _ => String::new(),
    }
}

fn extract_sni_menu_path(val: &OwnedVariant) -> Option<String> {
    let raw = match unwrap_variant(val) {
        Variant::ObjectPath(path) => path.as_str(),
        Variant::Str(s) => s.as_str(),
        _ => return None,
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "/" || !trimmed.starts_with('/') {
        return None;
    }
    ObjectPath::try_from(trimmed).ok()?;
    Some(trimmed.to_owned())
}

fn extract_sni_pixmaps(val: OwnedVariant) -> Vec<(i32, i32, Vec<u8>)> {
    let mut current = Variant::from(val);
    let mut hops = 0;
    while let Variant::Variant(inner) = current {
        current = *inner;
        hops += 1;
        if hops >= MAX_VARIANT_UNWRAP_HOPS {
            return Vec::new();
        }
    }

    let Variant::Array(arr) = current else {
        return Vec::new();
    };
    if arr.element_signature() == &Signature::U8 {
        return Vec::new();
    }

    let Ok(elements) = Vec::<Variant<'_>>::try_from(arr) else {
        return Vec::new();
    };

    let mut out = Vec::with_capacity(elements.len());
    for elem in elements {
        let Variant::Structure(structure) = elem else {
            continue;
        };
        let mut fields = structure.into_fields();
        if fields.len() != 3 {
            continue;
        }
        let Some(bytes_var) = fields.pop() else {
            continue;
        };
        let Some(height_var) = fields.pop() else {
            continue;
        };
        let Some(width_var) = fields.pop() else {
            continue;
        };
        let (Ok(w), Ok(h)) = (i32::try_from(width_var), i32::try_from(height_var)) else {
            continue;
        };
        if !validate_sni_pixmap_dimensions(w, h) {
            continue;
        }
        let Variant::Array(byte_arr) = bytes_var else {
            continue;
        };
        if let Ok(bytes) = Vec::<u8>::try_from(byte_arr) {
            out.push((w, h, bytes));
        }
    }
    out
}

/// Invokes `org.kde.StatusNotifierItem::Activate(x, y)` on `item_id` with a bounded timeout.
pub async fn activate_tray_item(
    session_conn: &zbus::Connection,
    item_id: &str,
    x: i32,
    y: i32,
) -> Result<(), String> {
    let (service, object_path) = parse_sni_item_id(item_id)?;
    let proxy = tokio::time::timeout(
        DBUS_CALL_TIMEOUT,
        StatusNotifierItemProxy::builder(session_conn)
            .destination(service.as_str())
            .path(object_path.as_str())
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .await
    .map_err(|_| format!("timed out building SNI proxy for `{item_id}`"))?
    .map_err(|err| format!("failed to build SNI proxy for `{item_id}`: {err}"))?;

    tokio::time::timeout(DBUS_METHOD_TIMEOUT, proxy.activate(x, y))
        .await
        .map_err(|_| format!("SNI Activate timed out for `{item_id}`"))?
        .map_err(|err| format!("SNI Activate failed for `{item_id}`: {err}"))
}

async fn resolve_tray_menu_path(
    session_conn: &zbus::Connection,
    service: &str,
    object_path: &str,
    item_id: &str,
) -> Result<String, String> {
    let proxy = tokio::time::timeout(
        DBUS_CALL_TIMEOUT,
        PropertiesProxy::builder(session_conn)
            .destination(service)
            .path(object_path)
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .await
    .map_err(|_| format!("timed out building SNI PropertiesProxy for `{item_id}`"))?
    .map_err(|err| format!("failed to build SNI PropertiesProxy for `{item_id}`: {err}"))?;

    let iface = InterfaceName::try_from(SNI_INTERFACE)
        .map_err(|err| format!("invalid SNI interface name: {err}"))?;
    let val = tokio::time::timeout(DBUS_CALL_TIMEOUT, proxy.get(iface, "Menu"))
        .await
        .map_err(|_| format!("timed out reading SNI Menu path for `{item_id}`"))?
        .map_err(|err| format!("failed reading SNI Menu path for `{item_id}`: {err}"))?;

    extract_sni_menu_path(&val)
        .ok_or_else(|| format!("tray item `{item_id}` does not expose a DBusMenu path"))
}

/// Fetches and parses the `com.canonical.dbusmenu` menu tree for `item_id`.
///
/// All remote D-Bus calls (`Menu` lookup, optional `AboutToShow(0)`, and `GetLayout`)
/// are strictly bounded so an unresponsive client cannot stall the session bus.
pub async fn fetch_tray_menu(
    session_conn: &zbus::Connection,
    item_id: &str,
) -> Result<Vec<TrayMenuItem>, String> {
    let (service, object_path) = parse_sni_item_id(item_id)?;
    let menu_path = resolve_tray_menu_path(session_conn, &service, &object_path, item_id).await?;

    let proxy = tokio::time::timeout(
        DBUS_CALL_TIMEOUT,
        DBusMenuProxy::builder(session_conn)
            .destination(service.as_str())
            .path(menu_path.as_str())
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .await
    .map_err(|_| format!("timed out building DBusMenu proxy for `{item_id}`"))?
    .map_err(|err| format!("failed to build DBusMenu proxy for `{item_id}`: {err}"))?;

    // Notify lazy Electron/GTK menus before GetLayout, ignoring servers without AboutToShow.
    match tokio::time::timeout(DBUS_CALL_TIMEOUT, proxy.about_to_show(0)).await {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            tracing::debug!(
                item_id = item_id,
                error = %err,
                "DBusMenu AboutToShow(0) unsupported or failed; continuing to GetLayout"
            );
        }
        Err(_) => {
            return Err(format!("DBusMenu AboutToShow timed out for `{item_id}`"));
        }
    }

    let (_revision, layout) =
        tokio::time::timeout(DBUS_METHOD_TIMEOUT, proxy.get_layout(0, -1, &[]))
            .await
            .map_err(|_| format!("DBusMenu GetLayout timed out for `{item_id}`"))?
            .map_err(|err| format!("DBusMenu GetLayout failed for `{item_id}`: {err}"))?;

    let structure = Structure::from(layout);
    let root = OwnedVariant::try_from(structure)
        .map_err(|err| format!("failed to wrap DBusMenu layout for `{item_id}`: {err}"))?;
    Ok(parse_dbusmenu_layout(&root))
}

/// Sends a `com.canonical.dbusmenu::Event(menu_item_id, "clicked", 0, 0)` invocation to `item_id`
/// with a bounded timeout.
pub async fn click_tray_menu_item(
    session_conn: &zbus::Connection,
    item_id: &str,
    menu_item_id: i32,
) -> Result<(), String> {
    let (service, object_path) = parse_sni_item_id(item_id)?;
    let menu_path = resolve_tray_menu_path(session_conn, &service, &object_path, item_id).await?;

    let proxy = tokio::time::timeout(
        DBUS_CALL_TIMEOUT,
        DBusMenuProxy::builder(session_conn)
            .destination(service.as_str())
            .path(menu_path.as_str())
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .await
    .map_err(|_| format!("timed out building DBusMenu proxy for `{item_id}`"))?
    .map_err(|err| format!("failed to build DBusMenu proxy for `{item_id}`: {err}"))?;

    let empty_data = Variant::from(0i32);
    tokio::time::timeout(
        DBUS_METHOD_TIMEOUT,
        proxy.event(menu_item_id, "clicked", &empty_data, 0),
    )
    .await
    .map_err(|_| format!("DBusMenu Event(clicked) timed out for `{item_id}`"))?
    .map_err(|err| format!("DBusMenu Event(clicked) failed for `{item_id}`: {err}"))
}
