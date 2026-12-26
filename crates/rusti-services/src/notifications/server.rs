//! Session-bus `org.freedesktop.Notifications` server and serialized actor.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{oneshot, watch};
use zbus::OwnedVariant;
use zbus::fdo::RequestNameFlags;
use zbus::object_server::{ResponseDispatchNotifier, SignalEmitter};

use super::{
    NotificationCommand, NotificationRequest, NotificationSignal, NotificationSnapshot,
    NotificationStore,
};
use crate::{
    DBUS_CALL_TIMEOUT, ServiceEvent, run_cancellable, run_cancellable_timeout, send_cancellable,
    variant_bool, variant_u8,
};

pub(crate) const NOTIFICATIONS_SERVICE: &str = "org.freedesktop.Notifications";
pub(crate) const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";
pub(crate) const NOTIFICATION_INBOX_CAPACITY: usize = 64;
const SIGNAL_BATCH_TIMEOUT: Duration = Duration::from_millis(200);
const CLEANUP_TIMEOUT: Duration = Duration::from_millis(200);
const NAME_CALL_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) enum NotificationWork {
    LowBattery(u8),
    Agent {
        summary: String,
        address: String,
    },
    Notify {
        request: super::PreparedNotification,
        reply: oneshot::Sender<ResponseDispatchNotifier<u32>>,
    },
    Close {
        id: u32,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Command {
        cmd: NotificationCommand,
        reply: oneshot::Sender<Result<(), String>>,
    },
}

#[derive(Debug, Default)]
pub(crate) struct Policy {
    pub muted_apps: BTreeSet<String>,
    presenting: bool,
    focus_started: Option<Instant>,
    fullscreen: bool,
    // A rapid exit/entry may be coalesced by watch. Still reset the bypass.
    session: u64,
}

/// Cloneable client for UI/CLI notification commands. D-Bus I/O stays on the actor.
#[derive(Debug, Clone)]
pub struct NotificationClient {
    policy: watch::Sender<Policy>,
    tx: async_channel::Sender<NotificationWork>,
}

impl NotificationClient {
    /// Acknowledge only after the actor has added the reminder to history.
    pub async fn reminder(&self, body: String) -> Result<(), String> {
        enqueue_notify(
            &self.tx,
            NotificationRequest {
                app_name: "Rusti Calendar".into(),
                summary: "Reminder".into(),
                body,
                ..Default::default()
            },
        )
        .await
        .map(drop)
    }

    /// Internal warning: normal history and suppression, no synthetic D-Bus client.
    pub fn low_battery(&self, percent: u8) -> Result<(), String> {
        self.tx
            .try_send(NotificationWork::LowBattery(percent))
            .map_err(inbox_send_error)
    }

    /// Only the program and its state. Nothing the agent wrote is included.
    pub(crate) fn agent(&self, agent: &crate::agents::Agent) -> Result<(), String> {
        self.tx
            .try_send(NotificationWork::Agent {
                summary: format!("{} · {}", agent.app_label(), agent.state.words()),
                address: agent.address.clone(),
            })
            .map_err(inbox_send_error)
    }

    pub(crate) fn new(
        tx: async_channel::Sender<NotificationWork>,
        policy: watch::Sender<Policy>,
    ) -> Self {
        Self { tx, policy }
    }

    /// Publish only transitions. Never drop the last state behind a busy inbox.
    pub fn set_fullscreen(&self, active: bool) {
        self.policy.send_if_modified(|p| {
            if p.fullscreen == active {
                return false;
            }
            p.fullscreen = active;
            if active {
                p.session = p.session.wrapping_add(1);
            }
            true
        });
    }

    /// Only call on explicit start, renewal or end, never on a window update.
    pub fn set_focus(&self, active: bool) {
        self.policy
            .send_modify(|p| p.focus_started = active.then(Instant::now));
    }

    pub fn set_presenting(&self, active: bool) {
        self.policy
            .send_if_modified(|p| std::mem::replace(&mut p.presenting, active) != active);
    }

    pub fn set_muted_apps(&self, names: BTreeSet<String>) {
        self.policy.send_if_modified(|p| {
            if p.muted_apps == names {
                return false;
            }
            p.muted_apps = names;
            true
        });
    }

    /// Queue synchronously in caller order. Only waiting for the acknowledgement
    /// may move to another worker. A dropped receiver cancels unprocessed work.
    pub fn command(
        &self,
        cmd: NotificationCommand,
    ) -> impl Future<Output = Result<(), String>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let queued = self
            .tx
            .try_send(NotificationWork::Command { cmd, reply })
            .map_err(inbox_send_error);
        async move {
            queued?;
            rx.await
                .map_err(|_| "notifications unavailable".to_owned())?
        }
    }
}

fn inbox_send_error(err: async_channel::TrySendError<NotificationWork>) -> String {
    match err {
        async_channel::TrySendError::Full(_) => "notifications busy".to_owned(),
        async_channel::TrySendError::Closed(_) => "notifications unavailable".to_owned(),
    }
}

async fn enqueue_notify(
    tx: &async_channel::Sender<NotificationWork>,
    request: NotificationRequest,
) -> Result<ResponseDispatchNotifier<u32>, String> {
    let (reply, rx) = oneshot::channel();
    tx.try_send(NotificationWork::Notify {
        request: request.into(),
        reply,
    })
    .map_err(inbox_send_error)?;
    rx.await.map_err(|_| "notifications unavailable".to_owned())
}

async fn enqueue_close(
    tx: &async_channel::Sender<NotificationWork>,
    id: u32,
) -> Result<(), String> {
    let (reply, rx) = oneshot::channel();
    tx.try_send(NotificationWork::Close { id, reply })
        .map_err(inbox_send_error)?;
    rx.await
        .map_err(|_| "notifications unavailable".to_owned())?
}

struct NotificationsIface {
    tx: async_channel::Sender<NotificationWork>,
    slots: tokio::sync::Semaphore,
}

impl NotificationsIface {
    fn new(tx: async_channel::Sender<NotificationWork>) -> Self {
        // Bound both D-Bus methods together and leave room for local commands.
        Self {
            tx,
            slots: tokio::sync::Semaphore::new(NOTIFICATION_INBOX_CAPACITY - 8),
        }
    }

    fn reserve(&self) -> zbus::fdo::Result<tokio::sync::SemaphorePermit<'_>> {
        self.slots
            .try_acquire()
            .map_err(|_| zbus::fdo::Error::LimitsExceeded("notifications busy".into()))
    }
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl NotificationsIface {
    async fn get_capabilities(&self) -> Vec<String> {
        vec!["actions".into(), "body".into()]
    }

    async fn get_server_information(&self) -> (String, String, String, String) {
        (
            "rusti".into(),
            "rusti".into(),
            env!("CARGO_PKG_VERSION").into(),
            "1.3".into(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedVariant>,
        expire_timeout: i32,
    ) -> zbus::fdo::Result<ResponseDispatchNotifier<u32>> {
        let request = NotificationRequest {
            app_name,
            replaces_id,
            app_icon,
            summary,
            body,
            actions,
            urgency: variant_u8(&hints, "urgency").unwrap_or(1),
            resident: variant_bool(&hints, "resident").unwrap_or(false),
            transient: variant_bool(&hints, "transient").unwrap_or(false),
            expire_timeout,
        };
        drop(hints);
        let _slot = self.reserve()?;
        enqueue_notify(&self.tx, request)
            .await
            .map_err(zbus::fdo::Error::Failed)
    }

    async fn close_notification(&self, id: u32) -> zbus::fdo::Result<()> {
        let _slot = self.reserve()?;
        enqueue_close(&self.tx, id)
            .await
            .map_err(zbus::fdo::Error::Failed)
    }

    #[zbus(signal)]
    async fn notification_closed(
        emitter: &SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn action_invoked(
        emitter: &SignalEmitter<'_>,
        id: u32,
        action_key: &str,
    ) -> zbus::Result<()>;
}

pub(crate) async fn run_notification_service(
    session: Option<zbus::Connection>,
    inbox_tx: async_channel::Sender<NotificationWork>,
    inbox_rx: async_channel::Receiver<NotificationWork>,
    mut policy: watch::Receiver<Policy>,
    event_tx: async_channel::Sender<ServiceEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut owned = None;
    if let Some(conn) = session.as_ref()
        && !event_tx.is_closed()
        && own_notifications(conn, inbox_tx, &mut shutdown).await
    {
        owned = Some(conn);
        let mut store = NotificationStore::default();
        let session = {
            let p = policy.borrow_and_update();
            store.presenting = p.presenting;
            store.sync_focus(p.focus_started);
            store.set_policy(p.fullscreen, p.muted_apps.clone());
            p.session
        };
        let (updates, mut snapshots) = watch::channel(Arc::new(store.snapshot()));
        // Scope the relay to this connection: a pending online snapshot must
        // never overtake the final offline state when a stalled UI resumes.
        let relay = async {
            loop {
                let snapshot = snapshots.borrow_and_update().clone();
                if event_tx
                    .send(ServiceEvent::Notifications(snapshot))
                    .await
                    .is_err()
                    || snapshots.changed().await.is_err()
                {
                    return;
                }
            }
        };
        tokio::select! {
            biased;
            _ = conn.closed() => {}
            _ = event_tx.closed() => {}
            _ = run_cancellable(&mut shutdown, relay) => {}
            _ = serve(conn, &inbox_rx, store, updates, policy, session, &event_tx) => {}
        }
    }

    // Closing an async_channel still leaves queued oneshots alive with their senders.
    inbox_rx.close();
    while inbox_rx.try_recv().is_ok() {}
    if let Some(conn) = owned {
        cleanup_notifications(conn).await;
    }
    let offline = ServiceEvent::Notifications(Arc::new(NotificationSnapshot::default()));
    let _ = send_cancellable(&event_tx, offline, &mut shutdown).await;
}

async fn serve(
    conn: &zbus::Connection,
    inbox_rx: &async_channel::Receiver<NotificationWork>,
    mut store: NotificationStore,
    updates: watch::Sender<Arc<NotificationSnapshot>>,
    mut policy: watch::Receiver<Policy>,
    mut session: u64,
    event_tx: &async_channel::Sender<ServiceEvent>,
) {
    loop {
        let mut signals = tokio::select! {
            biased;
            Ok(()) = policy.changed() => {
                let mut signals = store.expire(Instant::now());
                let p = policy.borrow_and_update();
                if session != p.session {
                    store.bypass = false;
                    session = p.session;
                }
                store.presenting = p.presenting;
                store.sync_focus(p.focus_started);
                signals.extend(store.set_policy(p.fullscreen, p.muted_apps.clone()));
                signals
            }
            maybe = inbox_rx.recv() => {
                let Ok(work) = maybe else { return };
                let Ok(signals) = apply_work(&mut store, work).await else {
                    // Continuing could close an ID whose reply is still blocked.
                    tracing::warn!("timed out dispatching Notify reply; notifications disabled");
                    return;
                };
                signals
            }
            _ = crate::sleep_until_deadline(store.next_deadline()) => store.expire(Instant::now()),
        };
        updates.send_replace(Arc::new(store.snapshot()));
        signals.retain(|signal| match signal {
            NotificationSignal::ShowAgent(address) => {
                if event_tx
                    .try_send(ServiceEvent::ShowAgent(address.clone()))
                    .is_err()
                {
                    tracing::debug!("could not queue agent action");
                }
                false
            }
            _ => true,
        });
        // A clear can close the entire history. Bound the whole ordered batch,
        // including object lookup, rather than restarting the timeout per row.
        if !signals.is_empty() {
            let _ = tokio::time::timeout(SIGNAL_BATCH_TIMEOUT, emit_signals(conn, signals)).await;
        }
        // async_channel can stay ready indefinitely. Repoll shutdown, disconnect
        // and the UI relay even under sustained load.
        tokio::task::yield_now().await;
    }
}

async fn own_notifications(
    conn: &zbus::Connection,
    inbox_tx: async_channel::Sender<NotificationWork>,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    let iface = NotificationsIface::new(inbox_tx);
    match run_cancellable(shutdown, conn.object_server().at(NOTIFICATIONS_PATH, iface)).await {
        None => return false,
        Some(Ok(None)) => {}
        Some(Ok(Some(_))) => {
            tracing::warn!("Notifications object already registered; notifications disabled");
            return false;
        }
        Some(Err(_)) => {
            tracing::warn!("failed to export Notifications; notifications disabled");
            return false;
        }
    }

    match run_cancellable_timeout(
        shutdown,
        NAME_CALL_TIMEOUT,
        conn.request_name_with_flags(NOTIFICATIONS_SERVICE, RequestNameFlags::DO_NOT_QUEUE),
    )
    .await
    {
        // AlreadyOwner belongs to another user of the shared connection.
        Some(Ok(Ok(zbus::fdo::RequestNameReply::PrimaryOwner))) => return true,
        Some(Ok(Ok(_))) => {
            tracing::warn!("Notifications name already owned; notifications disabled")
        }
        Some(Ok(Err(_))) => {
            tracing::warn!("failed to acquire Notifications name; notifications disabled")
        }
        Some(Err(_)) => {
            tracing::warn!("timed out requesting Notifications name; notifications disabled")
        }
        None => {}
    }
    remove_notifications_object(conn).await;
    false
}

async fn apply_work(
    store: &mut NotificationStore,
    work: NotificationWork,
) -> Result<Vec<NotificationSignal>, tokio::time::error::Elapsed> {
    let now = Instant::now();
    let mut signals = store.expire(now);
    // A caller may have timed out behind a blocked signal batch. Expirations
    // still count, but never execute its abandoned request.
    match work {
        NotificationWork::LowBattery(percent) => {
            let (_, extra) = store.notify(
                NotificationRequest {
                    app_name: "Rusti Battery".into(),
                    summary: format!("Low battery: {percent}%"),
                    body: "Connect the charger.".into(),
                    ..Default::default()
                },
                now,
            );
            signals.extend(extra);
        }
        NotificationWork::Agent { summary, address } => {
            signals.extend(store.notify_agent(summary, address, now));
        }
        NotificationWork::Notify { ref reply, .. } if reply.is_closed() => {}
        NotificationWork::Close { ref reply, .. } | NotificationWork::Command { ref reply, .. }
            if reply.is_closed() => {}
        NotificationWork::Notify { request, reply } => {
            let (id, extra) = store.notify_prepared(request, now);
            signals.extend(extra);
            // Waking the method handler does not send its reply. Gate both this
            // batch and the next expiry/command on zbus dispatching the ID.
            let (response, dispatched) = ResponseDispatchNotifier::new(id);
            let _ = reply.send(response);
            tokio::time::timeout(DBUS_CALL_TIMEOUT, dispatched).await?;
        }
        NotificationWork::Close { id, reply } => {
            let _ = reply.send(store.close(id).map(|extra| signals.extend(extra)));
        }
        NotificationWork::Command { cmd, reply } => {
            let _ = reply.send(store.command(cmd).map(|extra| signals.extend(extra)));
        }
    }
    Ok(signals)
}

async fn emit_signals(conn: &zbus::Connection, signals: Vec<NotificationSignal>) {
    let Ok(iface) = conn
        .object_server()
        .interface::<_, NotificationsIface>(NOTIFICATIONS_PATH)
        .await
    else {
        return;
    };
    let emitter = iface.signal_emitter();
    for signal in signals {
        let result = match signal {
            NotificationSignal::Closed { id, reason } => {
                NotificationsIface::notification_closed(emitter, id, reason).await
            }
            NotificationSignal::ActionInvoked { id, key } => {
                NotificationsIface::action_invoked(emitter, id, &key).await
            }
            NotificationSignal::ShowAgent(_) => continue,
        };
        if result.is_err() && conn.is_closed() {
            break;
        }
    }
}

async fn cleanup_notifications(conn: &zbus::Connection) {
    if !conn.is_closed() {
        let _ =
            tokio::time::timeout(CLEANUP_TIMEOUT, conn.release_name(NOTIFICATIONS_SERVICE)).await;
    }
    remove_notifications_object(conn).await;
}

async fn remove_notifications_object(conn: &zbus::Connection) {
    let _ = tokio::time::timeout(
        CLEANUP_TIMEOUT,
        conn.object_server()
            .remove::<NotificationsIface, _>(NOTIFICATIONS_PATH),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn manual_toggle_follows_quiet_timer_even_when_polled_first() {
        let (tx, rx) = async_channel::bounded(2);
        let client = NotificationClient::new(tx, watch::channel(Policy::default()).0);
        let mut store = NotificationStore::default();
        let timer = client.command(NotificationCommand::EnableDnd(Some(Duration::from_secs(
            60,
        ))));
        let manual = client.command(NotificationCommand::ToggleDnd);
        let (second, first, ()) = tokio::join!(biased; manual, timer, async {
            for _ in 0..2 {
                apply_work(&mut store, rx.recv().await.expect("command")).await.expect("apply");
            }
        });
        first.expect("timer");
        second.expect("toggle");
        assert!(!store.snapshot().dnd);
        assert!(store.snapshot().dnd_until.is_none());
    }

    #[tokio::test]
    async fn reminder_is_acknowledged_inside_dnd_but_not_when_closed() {
        let (tx, rx) = async_channel::bounded(1);
        let client = NotificationClient::new(tx, watch::channel(Policy::default()).0);
        let mut store = NotificationStore::default();
        store.command(NotificationCommand::ToggleDnd).expect("dnd");
        let (sent, applied) = tokio::join!(client.reminder("Lunch".into()), async {
            apply_work(&mut store, rx.recv().await.expect("reminder")).await
        });
        sent.expect("ack");
        applied.expect("apply");
        let snapshot = store.snapshot();
        assert_eq!(snapshot.entries[0].app_name, "Rusti Calendar");
        assert_eq!(snapshot.entries[0].body, "Lunch");
        assert!(snapshot.toasts.is_empty());
        drop(rx);
        assert!(client.reminder("Missed".into()).await.is_err());
    }

    #[tokio::test]
    async fn battery_warning_uses_normal_unread_and_dnd_policy() {
        let (tx, rx) = async_channel::bounded(1);
        let client = NotificationClient::new(tx, watch::channel(Policy::default()).0);
        let mut store = NotificationStore::default();
        for quiet in [false, true] {
            if quiet {
                store.command(NotificationCommand::ToggleDnd).expect("dnd");
            }
            client.low_battery(17).expect("queue");
            assert!(client.low_battery(16).is_err());
            apply_work(&mut store, rx.try_recv().expect("warning"))
                .await
                .expect("apply");
            let snapshot = store.snapshot();
            assert_eq!(snapshot.entries[0].app_name, "Rusti Battery");
            assert_eq!(snapshot.entries[0].summary, "Low battery: 17%");
            assert_eq!(snapshot.unread, if quiet { 2 } else { 1 });
            assert_eq!(snapshot.toasts.is_empty(), quiet);
        }
    }

    #[tokio::test]
    async fn agent_notification_shows_the_agent_and_a_replacement_does_not() {
        use crate::agents::{Agent, AgentState, Need};
        let (tx, rx) = async_channel::bounded(1);
        let client = NotificationClient::new(tx, watch::channel(Policy::default()).0);
        let mut store = NotificationStore::default();
        let agent = Agent {
            space: String::new(),
            address: "t7".into(),
            app: "claude".into(),
            name: "private-project".into(),
            state: AgentState::Blocked(Need::Permission),
            since_ms: 1,
            helper: false,
            helpers: 0,
        };
        for key in ["default", "show"] {
            client.agent(&agent).expect("queue");
            apply_work(&mut store, rx.try_recv().expect("work"))
                .await
                .expect("apply");
            let entry = store.snapshot().entries[0].clone();
            assert_eq!(entry.app_name, "Rusti Agents");
            assert_eq!(entry.summary, "Claude · Waiting for permission");
            assert!(entry.body.is_empty());
            let signals = store
                .command(NotificationCommand::Invoke(entry.key, key.into()))
                .expect("invoke");
            assert_eq!(signals[0], NotificationSignal::ShowAgent("t7".into()));
        }
        // A bus client may take over the ID, but not the address behind it.
        client.agent(&agent).expect("queue");
        apply_work(&mut store, rx.try_recv().expect("work"))
            .await
            .expect("apply");
        let id = store.snapshot().entries[0].key.id;
        store.notify(
            NotificationRequest {
                replaces_id: id,
                actions: vec!["default".into(), "Open".into()],
                ..Default::default()
            },
            Instant::now(),
        );
        let signals = store
            .command(NotificationCommand::InvokeLatest)
            .expect("invoke");
        assert!(matches!(
            signals[0],
            NotificationSignal::ActionInvoked { .. }
        ));
    }

    #[tokio::test]
    async fn notify_bounds_payload_before_it_enters_the_inbox() {
        let (tx, rx) = async_channel::bounded(1);
        let request = NotificationRequest {
            app_name: "a".repeat(8192),
            app_icon: "/".repeat(8192),
            summary: "s".repeat(8192),
            body: "b".repeat(8192),
            actions: (0..100)
                .flat_map(|i| [i.to_string(), "l".repeat(1024)])
                .collect(),
            ..Default::default()
        };
        let send = enqueue_notify(&tx, request);
        tokio::pin!(send);
        tokio::select! {
            _ = &mut send => panic!("expected a pending reply"),
            work = rx.recv() => {
                let Ok(NotificationWork::Notify{request,..}) = work else {panic!("expected notify")};
                assert!(request.app_name.capacity() <= 128);
                assert!(request.app_icon.is_empty());
                assert!(request.summary.capacity() <= 256);
                assert!(request.body.capacity() <= 4096);
                assert_eq!(request.actions.len(), 8);
                assert!(request.actions.iter().all(|(k,l)| k.capacity() <= 128 && l.capacity() <= 128));
            }
        }
    }

    #[tokio::test]
    async fn dbus_pressure_leaves_room_for_notification_commands() {
        let (tx, rx) = async_channel::bounded(NOTIFICATION_INBOX_CAPACITY);
        let client = NotificationClient::new(tx.clone(), watch::channel(Policy::default()).0);
        let iface = NotificationsIface::new(tx);
        let mut pending = Vec::new();
        for id in 1..=64 {
            let mut close = Box::pin(iface.close_notification(id));
            tokio::select! {
                biased;
                result = &mut close => {assert!(result.is_err()); break;},
                () = std::future::ready(()) => pending.push(close),
            }
        }
        assert!(!pending.is_empty());
        let cmd = client.command(NotificationCommand::ToggleDnd);
        tokio::select! {
            biased;
            result = cmd => panic!("expected queued command: {result:?}"),
            () = std::future::ready(()) => assert_eq!(rx.len(), pending.len()+1),
        }
    }
}
