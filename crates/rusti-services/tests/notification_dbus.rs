use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use rusti_core::config::ServicesConfig;
use rusti_services::notifications::{NotificationCommand, NotificationSnapshot};
use rusti_services::{ServiceEvent, ServicesHandle, ServicesManager};
use tempfile::TempDir;
use tokio::sync::watch;
use zbus::export::ordered_stream::OrderedStreamExt;
use zbus::{OwnedVariant, Variant};

const NOTIFICATIONS_NAME: &str = "org.freedesktop.Notifications";
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";

struct PrivateDbus {
    _dir: TempDir,
    child: Child,
    address: String,
}

impl PrivateDbus {
    fn start() -> Self {
        let dir = TempDir::new().expect("create private dbus tempdir");
        let socket_path = dir.path().join("bus.sock");
        let config_path = dir.path().join("bus.conf");
        let config = format!(
            "<!DOCTYPE busconfig PUBLIC \"-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN\" \
             \"http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd\">\n\
             <busconfig>\n\
               <type>session</type>\n\
               <listen>unix:path={}</listen>\n\
               <policy context=\"default\">\n\
                 <allow send_destination=\"*\" eavesdrop=\"true\"/>\n\
                 <allow eavesdrop=\"true\"/>\n\
                 <allow own=\"*\"/>\n\
               </policy>\n\
             </busconfig>\n",
            socket_path.display()
        );
        fs::write(&config_path, config).expect("write private bus config");

        let mut child = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config_path.display()))
            .arg("--nofork")
            .arg("--print-address=1")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn private dbus-daemon");

        let stdout = child.stdout.take().expect("take dbus-daemon stdout");
        let mut reader = BufReader::new(stdout);
        let mut address = String::new();
        reader
            .read_line(&mut address)
            .expect("read private dbus address");
        let address = address.trim().to_owned();
        assert!(
            !address.is_empty(),
            "private dbus-daemon printed empty address"
        );

        Self {
            _dir: dir,
            child,
            address,
        }
    }
}

impl Drop for PrivateDbus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct DummyNotifications;

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl DummyNotifications {
    async fn get_capabilities(&self) -> Vec<String> {
        vec!["body".into()]
    }

    async fn get_server_information(&self) -> (String, String, String, String) {
        ("dummy".into(), "test".into(), "0".into(), "1.2".into())
    }

    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        _app_name: &str,
        _replaces_id: u32,
        _app_icon: &str,
        _summary: &str,
        _body: &str,
        _actions: Vec<String>,
        _hints: HashMap<String, OwnedVariant>,
        _expire_timeout: i32,
    ) -> u32 {
        99
    }

    async fn close_notification(&self, _id: u32) {}
}

#[zbus::proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait NotificationsApi {
    fn get_capabilities(&self) -> zbus::Result<Vec<String>>;
    fn get_server_information(&self) -> zbus::Result<(String, String, String, String)>;
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: Vec<&str>,
        hints: HashMap<&str, Variant<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;
    fn close_notification(&self, id: u32) -> zbus::Result<()>;

    #[zbus(signal)]
    fn notification_closed(&self, id: u32, reason: u32) -> zbus::Result<()>;

    #[zbus(signal)]
    fn action_invoked(&self, id: u32, action_key: String) -> zbus::Result<()>;
}

async fn connect(address: &str) -> zbus::Connection {
    zbus::connection::Builder::address(address)
        .build()
        .await
        .expect("connect to private bus")
}

async fn spawn_manager(
    session: Option<zbus::Connection>,
    system: Option<zbus::Connection>,
) -> (ServicesHandle, watch::Sender<bool>) {
    let (umbriel_tx, _umbriel_rx) = async_channel::bounded(8);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let handle = ServicesManager::spawn_with_connections(
        ServicesConfig::default(),
        session,
        system,
        umbriel_tx,
        shutdown_rx,
    );
    (handle, shutdown_tx)
}

async fn dbus_proxy(conn: &zbus::Connection) -> zbus::fdo::DBusProxy<'_> {
    zbus::fdo::DBusProxy::new(conn).await.expect("DBusProxy")
}

async fn name_has_owner(conn: &zbus::Connection) -> bool {
    dbus_proxy(conn)
        .await
        .name_has_owner(zbus::names::BusName::from_static_str(NOTIFICATIONS_NAME).expect("name"))
        .await
        .expect("NameHasOwner")
}

async fn queued_owners(conn: &zbus::Connection) -> Vec<String> {
    dbus_proxy(conn)
        .await
        .list_queued_owners(
            zbus::names::WellKnownName::from_static_str(NOTIFICATIONS_NAME).expect("well known"),
        )
        .await
        .expect("ListQueuedOwners")
        .into_iter()
        .map(|name| name.to_string())
        .collect()
}

async fn name_owner(conn: &zbus::Connection) -> Option<String> {
    dbus_proxy(conn)
        .await
        .get_name_owner(zbus::names::BusName::from_static_str(NOTIFICATIONS_NAME).expect("name"))
        .await
        .ok()
        .map(|name| name.to_string())
}

async fn wait_snapshot<F>(handle: &ServicesHandle, mut pred: F) -> NotificationSnapshot
where
    F: FnMut(&NotificationSnapshot) -> bool,
{
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match handle.event_rx.recv().await.expect("event channel open") {
                ServiceEvent::Notifications(snapshot) if pred(&snapshot) => {
                    return (*snapshot).clone();
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for notification snapshot")
}

async fn shutdown_bounded(handle: ServicesHandle, shutdown_tx: watch::Sender<bool>) {
    shutdown_tx.send(true).expect("signal shutdown");
    tokio::time::timeout(Duration::from_secs(2), handle.join())
        .await
        .expect("notification supervisor shutdown must be bounded");
}

async fn notify(
    proxy: &NotificationsApiProxy<'_>,
    replaces_id: u32,
    summary: &str,
    actions: Vec<&str>,
    hints: HashMap<&str, Variant<'_>>,
    expire_timeout: i32,
) -> zbus::Result<u32> {
    proxy
        .notify(
            "test-app",
            replaces_id,
            "dialog-information",
            summary,
            "",
            actions,
            hints,
            expire_timeout,
        )
        .await
}

async fn next_closed(
    stream: &mut NotificationClosedStream,
    timeout: Duration,
    label: &str,
) -> (u32, u32) {
    let msg = tokio::time::timeout(timeout, stream.next())
        .await
        .unwrap_or_else(|_| panic!("{label}"))
        .expect("signal");
    let args = msg.args().expect("decode NotificationClosed");
    (*args.id(), *args.reason())
}

async fn next_invoked(
    stream: &mut ActionInvokedStream,
    timeout: Duration,
    label: &str,
) -> (u32, String) {
    let msg = tokio::time::timeout(timeout, stream.next())
        .await
        .unwrap_or_else(|_| panic!("{label}"))
        .expect("signal");
    let args = msg.args().expect("decode ActionInvoked");
    (*args.id(), args.action_key().to_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owns_only_free_name_and_releases_on_shutdown() {
    let bus = PrivateDbus::start();
    let session = connect(&bus.address).await;
    let rusti_unique = session
        .unique_name()
        .expect("session unique name")
        .as_str()
        .to_owned();
    let client = connect(&bus.address).await;
    let (handle, shutdown_tx) = spawn_manager(Some(session), None).await;
    let snapshot = wait_snapshot(&handle, |snap| snap.available).await;
    assert!(snapshot.available);
    assert!(!snapshot.dnd);
    assert_eq!(
        name_owner(&client).await.as_deref(),
        Some(rusti_unique.as_str())
    );

    shutdown_bounded(handle, shutdown_tx).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !name_has_owner(&client).await,
        "rusti must release a name it acquired"
    );

    let competitor = zbus::connection::Builder::address(bus.address.as_str())
        .name(NOTIFICATIONS_NAME)
        .serve_at(NOTIFICATIONS_PATH, DummyNotifications)
        .build()
        .await
        .expect("start competing notification owner");
    let competitor_owner = name_owner(&client)
        .await
        .expect("competitor must own the name");

    let rusti_session = connect(&bus.address).await;
    let rusti_unique = rusti_session
        .unique_name()
        .expect("rusti unique name")
        .as_str()
        .to_owned();
    let (handle, shutdown_tx) = spawn_manager(Some(rusti_session), None).await;
    let snapshot = wait_snapshot(&handle, |snap| !snap.available).await;
    assert!(!snapshot.available);
    assert_eq!(
        name_owner(&client).await.as_deref(),
        Some(competitor_owner.as_str()),
        "rusti must not replace an existing owner"
    );
    let queued = queued_owners(&client).await;
    assert!(
        !queued.iter().any(|name| name == &rusti_unique),
        "rusti must not queue for the notification name, queued={queued:?} rusti={rusti_unique}"
    );
    let err = handle
        .notification_client()
        .command(NotificationCommand::ToggleDnd)
        .await
        .expect_err("commands fail while notifications are unavailable");
    assert!(
        err.to_lowercase().contains("unavailable"),
        "unavailable command error: {err}"
    );

    drop(competitor);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !name_has_owner(&client).await,
        "rusti must not acquire a queued name after the previous owner exits"
    );
    handle
        .notification_client()
        .command(NotificationCommand::ToggleDnd)
        .await
        .expect_err("still unavailable after previous owner exits");

    shutdown_bounded(handle, shutdown_tx).await;
    assert_eq!(
        name_owner(&client).await.as_deref(),
        None,
        "existing owner must keep the name through rusti exit; nobody owns it after competitor drop"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protocol_signatures_ids_and_close_reasons() {
    let bus = PrivateDbus::start();
    let session = connect(&bus.address).await;
    let client = connect(&bus.address).await;
    let (handle, shutdown_tx) = spawn_manager(Some(session), None).await;
    wait_snapshot(&handle, |snap| snap.available).await;

    let proxy = NotificationsApiProxy::new(&client)
        .await
        .expect("notification proxy");
    let mut closed = proxy
        .receive_notification_closed()
        .await
        .expect("subscribe NotificationClosed");

    let caps = proxy.get_capabilities().await.expect("GetCapabilities");
    assert_eq!(caps, ["actions", "body"]);

    let (name, _vendor, version, spec) = proxy
        .get_server_information()
        .await
        .expect("GetServerInformation");
    assert_eq!(name, "rusti");
    assert_eq!(version, env!("CARGO_PKG_VERSION"));
    assert_eq!(spec, "1.3");

    let first = notify(&proxy, 0, "one", vec![], HashMap::new(), 0)
        .await
        .expect("Notify");
    assert_eq!(first, 1);
    let second = notify(&proxy, 0, "two", vec![], HashMap::new(), 0)
        .await
        .expect("Notify");
    assert_eq!(second, 2);
    wait_snapshot(&handle, |snap| {
        snap.entries.len() == 2 && snap.entries[0].key.id == 2
    })
    .await;

    proxy
        .close_notification(second)
        .await
        .expect("CloseNotification");
    let (closed_id, closed_reason) = next_closed(
        &mut closed,
        Duration::from_secs(2),
        "NotificationClosed for protocol close",
    )
    .await;
    assert_eq!(closed_id, second);
    assert_eq!(closed_reason, 3);

    proxy
        .close_notification(second)
        .await
        .expect_err("CloseNotification of unknown id must be a D-Bus error");

    let expiring = notify(&proxy, 0, "expire", vec![], HashMap::new(), 120)
        .await
        .expect("Notify timeout");
    let (expired_id, expired_reason) = next_closed(
        &mut closed,
        Duration::from_secs(2),
        "NotificationClosed for expiry",
    )
    .await;
    assert_eq!(expired_id, expiring);
    assert_eq!(expired_reason, 1);

    shutdown_bounded(handle, shutdown_tx).await;
}

// On one thread, waking the method handler cannot preempt the actor that closes the toast.
#[tokio::test]
async fn notify_reply_precedes_immediate_and_timed_close() {
    use zbus::message::Type;

    let bus = PrivateDbus::start();
    let session = connect(&bus.address).await;
    let client = connect(&bus.address).await;
    let (handle, shutdown_tx) = spawn_manager(Some(session), None).await;
    wait_snapshot(&handle, |s| s.available).await;
    handle
        .notification_client()
        .command(NotificationCommand::ToggleDnd)
        .await
        .expect("enable DND");

    // Observe both messages in wire order, not through separate proxy queues.
    let rule = zbus::MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(NOTIFICATIONS_NAME)
        .member("NotificationClosed")
        .build()
        .expect("close rule");
    dbus_proxy(&client)
        .await
        .add_match_rule(rule)
        .await
        .expect("subscribe to closes");
    let mut messages = zbus::MessageStream::from(&client);
    for (transient, timeout, reason) in [(true, 0, 4), (false, 1, 1)] {
        let hints = HashMap::from([("transient", Variant::from(transient))]);
        let call = zbus::Message::method_call(NOTIFICATIONS_PATH, "Notify")
            .destination(NOTIFICATIONS_NAME)
            .interface(NOTIFICATIONS_NAME)
            .build(&(
                "test-app",
                0u32,
                "",
                "quiet",
                "",
                Vec::<&str>::new(),
                hints,
                timeout,
            ))
            .expect("build Notify");
        let (first, second) = tokio::time::timeout(Duration::from_secs(2), async {
            client.send(&call).await.expect("send Notify");
            let first = messages
                .next()
                .await
                .expect("first message")
                .expect("read first");
            let second = messages
                .next()
                .await
                .expect("second message")
                .expect("read second");
            (first, second)
        })
        .await
        .expect("Notify reply and close");
        assert_eq!(
            (first.message_type(), second.message_type()),
            (Type::MethodReturn, Type::Signal),
            "transient={transient}: {first:?} then {second:?}"
        );
        assert_eq!(
            first.header().reply_serial(),
            Some(call.primary_header().serial_num())
        );
        let id = first.body().deserialize::<u32>().expect("notification ID");
        assert_eq!(
            second.header().member().expect("signal name").as_str(),
            "NotificationClosed"
        );
        assert_eq!(
            second.body().deserialize::<(u32, u32)>().expect("close"),
            (id, reason)
        );
    }
    shutdown_bounded(handle, shutdown_tx).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actions_dnd_and_resident_signals() {
    let bus = PrivateDbus::start();
    let session = connect(&bus.address).await;
    let client = connect(&bus.address).await;
    let (handle, shutdown_tx) = spawn_manager(Some(session), None).await;
    wait_snapshot(&handle, |snap| snap.available).await;

    let proxy = NotificationsApiProxy::new(&client)
        .await
        .expect("notification proxy");
    let mut closed = proxy
        .receive_notification_closed()
        .await
        .expect("subscribe NotificationClosed");
    let mut invoked = proxy
        .receive_action_invoked()
        .await
        .expect("subscribe ActionInvoked");

    let id = notify(
        &proxy,
        0,
        "click me",
        vec!["default", "Open", "later", "Snooze"],
        HashMap::new(),
        0,
    )
    .await
    .expect("Notify with actions");
    wait_snapshot(&handle, |snap| snap.toasts.iter().any(|key| key.id == id)).await;

    handle
        .notification_client()
        .command(NotificationCommand::InvokeLatest)
        .await
        .expect("InvokeLatest");
    let (action_id, action_key) =
        next_invoked(&mut invoked, Duration::from_secs(2), "ActionInvoked").await;
    assert_eq!(action_id, id);
    assert_eq!(action_key, "default");
    let (closed_id, closed_reason) =
        next_closed(&mut closed, Duration::from_secs(2), "Closed after invoke").await;
    assert_eq!(closed_id, id);
    assert_eq!(closed_reason, 2);

    let mut resident_hints: HashMap<&str, Variant<'_>> = HashMap::new();
    resident_hints.insert("resident", true.into());
    let resident_id = notify(
        &proxy,
        0,
        "stay",
        vec!["default", "Keep", "custom-key", "Do"],
        resident_hints,
        0,
    )
    .await
    .expect("resident Notify");
    let resident_snap = wait_snapshot(&handle, |snap| {
        snap.entries
            .iter()
            .any(|entry| entry.key.id == resident_id && entry.active && entry.resident)
    })
    .await;
    let resident_key = resident_snap
        .entries
        .iter()
        .find(|entry| entry.key.id == resident_id)
        .expect("resident row")
        .key;
    handle
        .notification_client()
        .command(NotificationCommand::Invoke(
            resident_key,
            "custom-key".into(),
        ))
        .await
        .expect("Invoke resident custom action");
    let (custom_id, custom_key) = next_invoked(
        &mut invoked,
        Duration::from_secs(2),
        "ActionInvoked custom-key",
    )
    .await;
    assert_eq!(custom_id, resident_id);
    assert_eq!(custom_key, "custom-key");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(80), closed.next())
            .await
            .is_err(),
        "resident invoke must not emit NotificationClosed"
    );
    wait_snapshot(&handle, |snap| {
        snap.entries
            .iter()
            .any(|entry| entry.key.id == resident_id && entry.active)
    })
    .await;

    handle
        .notification_client()
        .command(NotificationCommand::ToggleDnd)
        .await
        .expect("ToggleDnd on");
    wait_snapshot(&handle, |snap| snap.dnd && snap.toasts.is_empty()).await;

    let silent = notify(&proxy, 0, "quiet", vec![], HashMap::new(), 0)
        .await
        .expect("Notify under DND");
    wait_snapshot(&handle, |snap| {
        snap.dnd
            && snap.toasts.is_empty()
            && snap.entries.iter().any(|entry| entry.key.id == silent)
    })
    .await;

    handle
        .notification_client()
        .command(NotificationCommand::ToggleDnd)
        .await
        .expect("ToggleDnd off");
    wait_snapshot(&handle, |snap| {
        !snap.dnd
            && snap.toasts.is_empty()
            && snap.entries.iter().any(|entry| entry.key.id == silent)
    })
    .await;

    shutdown_bounded(handle, shutdown_tx).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_cancels_deadlines() {
    let bus = PrivateDbus::start();
    let session = connect(&bus.address).await;
    let client = connect(&bus.address).await;
    let (handle, shutdown_tx) = spawn_manager(Some(session), None).await;
    wait_snapshot(&handle, |snap| snap.available).await;

    let proxy = NotificationsApiProxy::new(&client)
        .await
        .expect("notification proxy");
    let mut closed = proxy
        .receive_notification_closed()
        .await
        .expect("subscribe NotificationClosed");

    let id = notify(&proxy, 0, "first", vec![], HashMap::new(), 200)
        .await
        .expect("initial Notify");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let replaced = notify(&proxy, id, "second", vec![], HashMap::new(), 200)
        .await
        .expect("replacement Notify");
    assert_eq!(replaced, id);
    wait_snapshot(&handle, |snap| {
        snap.entries.len() == 1 && snap.entries[0].summary == "second"
    })
    .await;

    tokio::time::sleep(Duration::from_millis(130)).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(20), closed.next())
            .await
            .is_err(),
        "stale 200ms deadline must not close the replacement"
    );

    let (expired_id, expired_reason) = next_closed(
        &mut closed,
        Duration::from_millis(200),
        "replacement expires on the new deadline",
    )
    .await;
    assert_eq!(expired_id, id);
    assert_eq!(expired_reason, 1);

    shutdown_bounded(handle, shutdown_tx).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_hints_and_absent_bus_degrade() {
    let bus = PrivateDbus::start();
    let session = connect(&bus.address).await;
    let client = connect(&bus.address).await;
    let (handle, shutdown_tx) = spawn_manager(Some(session), None).await;
    wait_snapshot(&handle, |snap| snap.available).await;

    let proxy = NotificationsApiProxy::new(&client)
        .await
        .expect("notification proxy");
    let mut closed = proxy
        .receive_notification_closed()
        .await
        .expect("subscribe NotificationClosed");

    let mut hints: HashMap<&str, Variant<'_>> = HashMap::new();
    hints.insert("urgency", "2".into());
    hints.insert("transient", 1u32.into());
    hints.insert("resident", "yes".into());
    hints.insert("image-data", vec![1u8, 2, 3].into());
    hints.insert("sound-file", "/tmp/x".into());
    hints.insert("x-unknown", true.into());
    let id = notify(&proxy, 0, "odd hints", vec![], hints, -1)
        .await
        .expect("malformed hints must be ignored, not fail Notify");
    wait_snapshot(&handle, |snap| {
        snap.entries.iter().any(|entry| {
            entry.key.id == id && entry.urgency == 1 && !entry.transient && !entry.resident
        })
    })
    .await;
    let (expired_id, expired_reason) = next_closed(
        &mut closed,
        Duration::from_secs(6),
        "normal urgency still expires",
    )
    .await;
    assert_eq!(expired_id, id);
    assert_eq!(expired_reason, 1);

    shutdown_bounded(handle, shutdown_tx).await;

    let (handle, shutdown_tx) = spawn_manager(None, None).await;
    let snapshot = wait_snapshot(&handle, |snap| !snap.available).await;
    assert!(!snapshot.available);
    let err = handle
        .notification_client()
        .command(NotificationCommand::Clear)
        .await
        .expect_err("missing bus disables notification commands");
    assert!(
        err.to_lowercase().contains("unavailable"),
        "missing bus error: {err}"
    );
    shutdown_bounded(handle, shutdown_tx).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_clears_state_and_rejects_commands() {
    let mut bus = PrivateDbus::start();
    let session = connect(&bus.address).await;
    let client = connect(&bus.address).await;
    let (handle, shutdown_tx) = spawn_manager(Some(session.clone()), None).await;
    wait_snapshot(&handle, |s| s.available).await;
    let commands = handle.notification_client();
    commands
        .command(NotificationCommand::ToggleDnd)
        .await
        .expect("enable DND");
    let proxy = NotificationsApiProxy::new(&client).await.expect("proxy");
    notify(&proxy, 0, "persistent", vec![], HashMap::new(), 0)
        .await
        .expect("Notify");
    wait_snapshot(&handle, |s| s.dnd && !s.entries.is_empty()).await;

    bus.child.kill().expect("stop only the private daemon");
    bus.child.wait().expect("reap private daemon");
    tokio::time::timeout(Duration::from_secs(2), session.closed())
        .await
        .expect("session disconnected");
    let offline = wait_snapshot(&handle, |s| !s.available).await;
    assert!(offline == NotificationSnapshot::default());
    let err = tokio::time::timeout(
        Duration::from_secs(1),
        commands.command(NotificationCommand::ToggleDnd),
    )
    .await
    .expect("reply after disconnect")
    .expect_err("must not toggle offline");
    assert!(err.contains("unavailable"));
    shutdown_bounded(handle, shutdown_tx).await;
}

async fn block_signal_batch(
    command: NotificationCommand,
) -> (PrivateDbus, ServicesHandle, watch::Sender<bool>) {
    let bus = PrivateDbus::start();
    let session = connect(&bus.address).await;
    let client = connect(&bus.address).await;
    let (handle, shutdown_tx) = spawn_manager(Some(session.clone()), None).await;
    wait_snapshot(&handle, |s| s.available).await;
    let proxy = NotificationsApiProxy::new(&client).await.expect("proxy");
    for _ in 0..20 {
        notify(&proxy, 0, "persistent", vec![], HashMap::new(), 0)
            .await
            .expect("Notify");
    }
    wait_snapshot(&handle, |s| s.entries.len() == 20).await;

    // Only our unreaped child can have this PID. Drop kills and reaps it even on panic.
    assert!(
        Command::new("kill")
            .arg("-STOP")
            .arg(bus.child.id().to_string())
            .status()
            .expect("pause private bus")
            .success()
    );
    let padding = "x".repeat(1024 * 1024);
    // Socket buffer sizes differ between machines. Require a blocked write,
    // not a particular number of bytes accepted before the socket fills.
    let fill = async {
        for _ in 0..32 {
            session
                .emit_signal(None::<&str>, "/test", "org.example.Test", "Fill", &padding)
                .await
                .expect("fill private socket");
        }
    };
    assert!(
        tokio::time::timeout(Duration::from_millis(150), fill)
            .await
            .is_err()
    );
    assert!(!session.is_closed());
    assert!(
        tokio::time::timeout(
            Duration::from_millis(50),
            session.emit_signal(None::<&str>, "/test", "org.example.Test", "Probe", &())
        )
        .await
        .is_err(),
        "even a small signal must block"
    );

    let commands = handle.notification_client();
    tokio::time::timeout(Duration::from_secs(1), commands.command(command))
        .await
        .expect("reply before signal delivery")
        .expect("start signal batch");
    (bus, handle, shutdown_tx)
}

// Keep the actor on this thread so it cannot race the test between the
// first poll of the queued command and the shutdown signal.
#[tokio::test]
async fn shutdown_during_blocked_signal_batch_cancels_waiters() {
    let (_bus, handle, shutdown_tx) = block_signal_batch(NotificationCommand::Clear).await;
    let commands = handle.notification_client();
    let pending = commands.command(NotificationCommand::ToggleDnd);
    tokio::pin!(pending);
    // Poll once so the oneshot is queued before shutdown.
    tokio::select! {
        biased;
        _ = &mut pending => panic!("expected command to queue behind blocked signals"),
        _ = std::future::ready(()) => {}
    }
    shutdown_bounded(handle, shutdown_tx).await;
    let error = tokio::time::timeout(Duration::from_secs(1), pending)
        .await
        .expect("queued reply released")
        .expect_err("must cancel pending command");
    assert!(error.contains("unavailable"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_signal_batch_has_one_budget() {
    let (_bus, handle, shutdown_tx) = block_signal_batch(NotificationCommand::Clear).await;
    let commands = handle.notification_client();
    tokio::time::timeout(
        Duration::from_secs(1),
        commands.command(NotificationCommand::ToggleDnd),
    )
    .await
    .expect("a batch must not wait per signal")
    .expect("toggle after batch");
    shutdown_bounded(handle, shutdown_tx).await;
}

#[tokio::test]
async fn cancelled_command_does_not_run_after_a_blocked_batch() {
    let (_bus, handle, shutdown_tx) = block_signal_batch(NotificationCommand::DismissLatest).await;
    let commands = handle.notification_client();
    // Cancel immediately after enqueue, without relying on a short timer.
    tokio::select! {
        biased;
        _ = commands.command(NotificationCommand::Clear) => panic!("expected a queued clear"),
        _ = std::future::ready(()) => {}
    }
    tokio::time::timeout(
        Duration::from_secs(1),
        commands.command(NotificationCommand::DismissLatest),
    )
    .await
    .expect("batch finished")
    .expect("cancelled clear must leave other entries active");
    shutdown_bounded(handle, shutdown_tx).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_preserves_a_name_already_owned_by_the_shared_connection() {
    let bus = PrivateDbus::start();
    let session = connect(&bus.address).await;
    let client = connect(&bus.address).await;
    session
        .request_name_with_flags(
            NOTIFICATIONS_NAME,
            zbus::fdo::RequestNameFlags::DO_NOT_QUEUE,
        )
        .await
        .expect("reserve name before manager starts");
    let owner = name_owner(&client).await.expect("initial owner");
    let (handle, shutdown_tx) = spawn_manager(Some(session.clone()), None).await;
    let initial = wait_snapshot(&handle, |_| true).await;
    shutdown_bounded(handle, shutdown_tx).await;
    assert_eq!(name_owner(&client).await, Some(owner));
    assert!(!initial.available);
    assert!(
        session
            .release_name(NOTIFICATIONS_NAME)
            .await
            .expect("original owner releases name")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flood_and_stalled_ui_do_not_hang_shutdown() {
    let bus = PrivateDbus::start();
    let session = connect(&bus.address).await;
    let client = connect(&bus.address).await;
    let (handle, shutdown_tx) = spawn_manager(Some(session), None).await;
    wait_snapshot(&handle, |snap| snap.available).await;

    let proxy = NotificationsApiProxy::new(&client)
        .await
        .expect("notification proxy");

    let mut jobs = Vec::new();
    for _ in 0..80 {
        let proxy = proxy.clone();
        jobs.push(tokio::spawn(async move {
            notify(&proxy, 0, "flood", vec![], HashMap::new(), 0).await
        }));
    }
    let mut successes = 0usize;
    let mut busy = 0usize;
    for job in jobs {
        match job.await.expect("join notify task") {
            Ok(id) => {
                assert!(id > 0);
                successes += 1;
            }
            Err(_) => busy += 1,
        }
    }
    assert!(successes >= 1, "at least one Notify must succeed");
    let _ = busy;

    let last = notify(&proxy, 0, "tail", vec![], HashMap::new(), 0)
        .await
        .expect("later Notify after flood");
    wait_snapshot(&handle, |snap| {
        snap.available && snap.entries.iter().any(|entry| entry.key.id == last)
    })
    .await;

    let started = std::time::Instant::now();
    shutdown_bounded(handle, shutdown_tx).await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "stalled UI must not hang shutdown"
    );
    assert!(
        !name_has_owner(&client).await,
        "name released after flooded shutdown"
    );

    let session = connect(&bus.address).await;
    let (handle, shutdown_tx) = spawn_manager(Some(session), None).await;
    wait_snapshot(&handle, |snap| snap.available).await;
    for i in 0..200 {
        notify(&proxy, 0, "burst", vec![], HashMap::new(), 0)
            .await
            .unwrap_or_else(|_| panic!("burst Notify {i}"));
    }
    let mut notification_events = 0usize;
    let deadline = std::time::Instant::now() + Duration::from_millis(400);
    let mut last_seen = None;
    while std::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(20), handle.event_rx.recv()).await {
            Ok(Ok(ServiceEvent::Notifications(snapshot))) => {
                notification_events += 1;
                last_seen = Some(snapshot);
            }
            Ok(Ok(_)) => {}
            _ => break,
        }
    }
    assert!(
        notification_events < 200,
        "latest-state handoff must not queue a full history per burst item, got {notification_events}"
    );
    let last_seen = last_seen.expect("at least one coalesced snapshot");
    assert!(last_seen.available);
    assert!(!last_seen.entries.is_empty());
    shutdown_bounded(handle, shutdown_tx).await;
}

#[tokio::test]
async fn live_policy_mutes_without_losing_actions_and_never_replays() {
    let bus = PrivateDbus::start();
    let session = connect(&bus.address).await;
    let client = connect(&bus.address).await;
    let (handle, shutdown_tx) = spawn_manager(Some(session), None).await;
    wait_snapshot(&handle, |s| s.available).await;
    let proxy = NotificationsApiProxy::new(&client).await.expect("proxy");
    let commands = handle.notification_client();
    commands.set_muted_apps(["test-app".into()].into());
    let id = notify(
        &proxy,
        0,
        "silent",
        vec!["default", "Open"],
        HashMap::new(),
        0,
    )
    .await
    .expect("notification policy test");
    let s = wait_snapshot(&handle, |s| s.unread == 1).await;
    assert!(!s.dnd && s.toasts.is_empty());
    let mut invoked = proxy
        .receive_action_invoked()
        .await
        .expect("notification policy test");
    commands
        .command(NotificationCommand::Invoke(
            s.entries[0].key,
            "default".into(),
        ))
        .await
        .expect("notification policy test");
    assert_eq!(
        next_invoked(&mut invoked, Duration::from_secs(2), "muted action").await,
        (id, "default".to_string())
    );
    commands.set_muted_apps(Default::default());
    commands.set_fullscreen(true);
    wait_snapshot(&handle, |s| s.automatic_dnd).await;
    notify(&proxy, 0, "auto", vec![], HashMap::new(), 0)
        .await
        .expect("notification policy test");
    wait_snapshot(&handle, |s| s.dnd && s.unread == 1).await;
    commands.set_fullscreen(false);
    let s = wait_snapshot(&handle, |s| !s.dnd && s.unread == 1).await;
    assert!(s.toasts.is_empty());
    shutdown_bounded(handle, shutdown_tx).await;
}
