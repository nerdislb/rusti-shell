use std::io::{BufRead, BufReader};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusti_services::bluetooth::picker::{Command, Device, run_with_connection};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::time::timeout;
use zbus::fdo::{ManagedObjects, RequestNameFlags, RequestNameReply};
use zbus::message::Header;
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Str};

const ADAPTER: &str = "/org/bluez/hci0";
const PAIRED: &str = "/org/bluez/hci0/dev_11";
const NEARBY: &str = "/org/bluez/hci0/dev_22";
const OTHER: &str = "/org/bluez/hci1/dev_33";

struct PrivateBus {
    _dir: TempDir,
    child: Child,
    address: String,
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl PrivateBus {
    fn new() -> Self {
        let dir = TempDir::new().expect("private bus directory");
        let config = dir.path().join("bus.conf");
        std::fs::write(
            &config,
            format!(
                r#"<busconfig><type>session</type>
            <listen>unix:path={}/bus</listen><auth>EXTERNAL</auth>
            <policy context="default"><allow send_destination="*"/><allow receive_sender="*"/>
            <allow own="*"/></policy></busconfig>"#,
                dir.path().display()
            ),
        )
        .expect("bus config");
        let child = std::process::Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("private dbus-daemon");
        let mut bus = Self {
            _dir: dir,
            child,
            address: String::new(),
        };
        BufReader::new(bus.child.stdout.take().expect("stdout"))
            .read_line(&mut bus.address)
            .expect("bus address");
        assert!(bus.address.starts_with("unix:path="));
        bus
    }

    async fn connect(&self) -> Connection {
        zbus::connection::Builder::address(self.address.trim())
            .build()
            .await
            .expect("private connection")
    }

    async fn run(&self, command: Command) -> Result<Vec<Device>, &'static str> {
        run_with_connection(self.connect().await, command).await
    }
}

#[derive(Default)]
struct State {
    connected: bool,
    forgotten: bool,
    reject_scan: bool,
    scan_started: Arc<Notify>,
    scanner: Option<String>,
    newly_paired: bool,
    agent: Option<(String, OwnedObjectPath)>,
    pairing: Arc<Notify>,
    finish_pair: Arc<Notify>,
    actions: Vec<String>,
}

#[derive(Clone, Default)]
struct Bluez(Arc<Mutex<State>>);

impl Bluez {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().expect("state")
    }
}

fn path(value: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(value).expect("fixture object path")
}

#[zbus::interface(name = "org.freedesktop.DBus.ObjectManager")]
impl Bluez {
    fn get_managed_objects(&self) -> ManagedObjects {
        let state = self.state();
        let mut objects = ManagedObjects::new();
        let mut add = |p: &str, iface: &str, props: Vec<(&str, OwnedVariant)>| {
            objects.entry(path(p)).or_default().insert(
                iface.try_into().expect("interface"),
                props.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
            );
        };
        for p in [ADAPTER, "/org/bluez/hci1"] {
            add(p, "org.bluez.Adapter1", vec![("Powered", true.into())]);
        }
        add(
            PAIRED,
            "org.bluez.Device1",
            vec![
                ("Alias", Str::from("  H\ne\u{202e}adphones  ").into()),
                ("Paired", true.into()),
                ("Connected", state.connected.into()),
            ],
        );
        add(
            PAIRED,
            "org.bluez.Battery1",
            vec![("Percentage", 84u8.into())],
        );
        add(
            NEARBY,
            "org.bluez.Device1",
            vec![
                ("Alias", Str::from("\t").into()),
                ("Name", Str::from("Speaker").into()),
                ("Paired", state.newly_paired.into()),
                ("Connected", false.into()),
            ],
        );
        add(
            NEARBY,
            "org.bluez.Battery1",
            vec![("Percentage", 255u8.into())],
        );
        for p in [OTHER, "/org/bluez/hci0/nested/dev_44"] {
            add(p, "org.bluez.Device1", vec![("Paired", true.into())]);
        }
        if state.forgotten {
            objects.remove(&path(PAIRED));
        }
        objects
    }
}

struct MockAdapter(Bluez);

#[zbus::interface(name = "org.bluez.Adapter1")]
impl MockAdapter {
    fn start_discovery(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<()> {
        let mut state = self.0.state();
        state.actions.push("start".into());
        if state.reject_scan {
            return Err(zbus::fdo::Error::Failed("private radio diagnostic".into()));
        }
        state.scanner = Some(header.sender().expect("sender").to_string());
        state.scan_started.notify_one();
        Ok(())
    }

    fn stop_discovery(&self, #[zbus(header)] header: Header<'_>) {
        let mut state = self.0.state();
        state.actions.push("stop".into());
        if state.scanner.take().as_deref() == header.sender().map(|name| name.as_str()) {
            state.connected = true;
        }
    }

    fn remove_device(&self, device: OwnedObjectPath) {
        let mut state = self.0.state();
        state.actions.push(format!("forget {device}"));
        state.forgotten = true;
    }
}

struct MockAgents(Bluez);

#[zbus::interface(name = "org.bluez.AgentManager1")]
impl MockAgents {
    fn register_agent(
        &self,
        agent: OwnedObjectPath,
        capability: &str,
        #[zbus(header)] header: Header<'_>,
    ) {
        let mut state = self.0.state();
        state.actions.push(format!("register {capability}"));
        state.agent = Some((header.sender().expect("sender").to_string(), agent));
    }

    fn request_default_agent(&self, _agent: OwnedObjectPath) {
        self.0.state().actions.push("default".into());
    }

    fn unregister_agent(&self, agent: OwnedObjectPath, #[zbus(header)] header: Header<'_>) {
        let mut state = self.0.state();
        if state.agent.take() == Some((header.sender().expect("sender").to_string(), agent)) {
            state.actions.push("unregister".into());
        }
    }
}

struct MockDevice(Bluez, &'static str);

#[zbus::interface(name = "org.bluez.Device1")]
impl MockDevice {
    async fn pair(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<()> {
        let finish = {
            let mut state = self.0.state();
            state.actions.push(format!("pair {}", self.1));
            if state.agent.as_ref().map(|(name, _)| name.as_str())
                != header.sender().map(|sender| sender.as_str())
            {
                return Err(zbus::fdo::Error::Failed("no app agent".into()));
            }
            state.pairing.notify_one();
            state.finish_pair.clone()
        };
        finish.notified().await;
        self.0.state().newly_paired = true;
        Ok(())
    }

    #[zbus(property)]
    fn set_trusted(&mut self, _trusted: bool) {
        self.0.state().actions.push("trust".into());
    }

    fn connect(&self) {
        let mut state = self.0.state();
        state.actions.push(format!("connect {}", self.1));
        state.connected = true;
    }

    fn disconnect(&self) {
        let mut state = self.0.state();
        state.actions.push(format!("disconnect {}", self.1));
        state.connected = false;
    }
}

async fn serve(bus: &PrivateBus, mock: &Bluez) -> Connection {
    let conn = bus.connect().await;
    conn.object_server()
        .at("/", mock.clone())
        .await
        .expect("manager");
    conn.object_server()
        .at("/org/bluez", MockAgents(mock.clone()))
        .await
        .expect("agent manager");
    conn.object_server()
        .at(ADAPTER, MockAdapter(mock.clone()))
        .await
        .expect("adapter");
    for target in [PAIRED, NEARBY, OTHER, "/org/bluez/hci0/stale"] {
        conn.object_server()
            .at(target, MockDevice(mock.clone(), target))
            .await
            .expect("device");
    }
    assert_eq!(
        conn.request_name_with_flags("org.bluez", RequestNameFlags::DO_NOT_QUEUE)
            .await
            .expect("claim BlueZ"),
        RequestNameReply::PrimaryOwner
    );
    conn
}

#[tokio::test]
async fn list_includes_nearby_devices_only_under_the_primary_adapter() {
    let bus = PrivateBus::new();
    let _bluez = serve(&bus, &Bluez::default()).await;
    assert_eq!(
        bus.run(Command::List).await,
        Ok(vec![
            Device {
                path: PAIRED.into(),
                name: "Headphones".into(),
                paired: true,
                connected: false,
                battery: Some(84)
            },
            Device {
                path: NEARBY.into(),
                name: "Speaker".into(),
                paired: false,
                connected: false,
                battery: None
            },
        ])
    );
}

#[tokio::test]
async fn connect_and_disconnect_revalidate_the_device_and_refresh() {
    let bus = PrivateBus::new();
    let mock = Bluez::default();
    let _bluez = serve(&bus, &mock).await;
    for target in ["not a path", OTHER, "/org/bluez/hci0/stale", ADAPTER] {
        assert!(bus.run(Command::Connect(target.into())).await.is_err());
        assert!(bus.run(Command::Disconnect(target.into())).await.is_err());
    }
    assert!(bus.run(Command::Connect(NEARBY.into())).await.is_err());
    assert!(
        bus.run(Command::Connect(PAIRED.into()))
            .await
            .expect("connect")[0]
            .connected
    );
    assert!(
        !bus.run(Command::Disconnect(PAIRED.into()))
            .await
            .expect("disconnect")[0]
            .connected
    );
    assert_eq!(
        mock.state().actions,
        [format!("connect {PAIRED}"), format!("disconnect {PAIRED}")]
    );
}

#[tokio::test]
async fn forget_removes_only_the_confirmed_current_bond() {
    let bus = PrivateBus::new();
    let mock = Bluez::default();
    let _bluez = serve(&bus, &mock).await;
    for target in [NEARBY, OTHER, "/org/bluez/hci0/stale"] {
        assert!(bus.run(Command::Forget(target.into())).await.is_err());
    }
    let remaining = bus
        .run(Command::Forget(PAIRED.into()))
        .await
        .expect("forget");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].path, NEARBY);
    assert!(bus.run(Command::Forget(PAIRED.into())).await.is_err());
    assert_eq!(mock.state().actions, [format!("forget {PAIRED}")]);
}

fn rejected(reply: zbus::Result<()>) {
    assert!(
        matches!(reply, Err(zbus::Error::MethodError(ref name, ..)) if name.as_str() == "org.bluez.Error.Rejected"),
        "{reply:?}"
    );
}

#[tokio::test]
async fn only_bluez_can_authorize_just_works_once_for_the_confirmed_device() {
    let bus = PrivateBus::new();
    let mock = Bluez::default();
    let bluez = serve(&bus, &mock).await;
    for target in [OTHER, PAIRED, "/org/bluez/hci0/stale"] {
        assert!(bus.run(Command::Pair(target.into())).await.is_err());
    }
    let started = mock.state().pairing.clone();
    let task = tokio::spawn(run_with_connection(
        bus.connect().await,
        Command::Pair(NEARBY.into()),
    ));
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("Pair started");
    let (client, object) = mock.state().agent.clone().expect("registered");
    let other = bus.connect().await;
    let spoof = zbus::Proxy::new(&other, client.as_str(), object.as_str(), "org.bluez.Agent1")
        .await
        .expect("peer proxy");
    let agent = zbus::Proxy::new(&bluez, client.as_str(), object.as_str(), "org.bluez.Agent1")
        .await
        .expect("agent proxy");
    let target = path(NEARBY);
    rejected(spoof.call("RequestAuthorization", &target).await);
    rejected(agent.call("RequestAuthorization", &path(PAIRED)).await);
    agent
        .call::<_, _, ()>("RequestAuthorization", &target)
        .await
        .expect("Just Works");
    rejected(agent.call("RequestAuthorization", &target).await);
    rejected(agent.call("RequestConfirmation", &(&target, 0u32)).await);
    rejected(agent.call("RequestPasskey", &target).await);
    rejected(agent.call("RequestPinCode", &target).await);
    rejected(
        agent
            .call("DisplayPasskey", &(&target, 123456u32, 0u16))
            .await,
    );
    rejected(agent.call("DisplayPinCode", &(&target, "0000")).await);
    rejected(agent.call("AuthorizeService", &(&target, "profile")).await);
    mock.state().finish_pair.notify_one();
    assert!(task.await.expect("join").expect("paired")[1].paired);
    assert_eq!(
        mock.state().actions,
        [
            "register NoInputNoOutput".to_owned(),
            format!("pair {NEARBY}"),
            "unregister".to_owned()
        ]
    );
}

#[tokio::test]
async fn scan_refreshes_after_releasing_only_its_own_discovery_lease() {
    let bus = PrivateBus::new();
    let mock = Bluez::default();
    let _bluez = serve(&bus, &mock).await;
    mock.state().reject_scan = true;
    let error = bus.run(Command::Scan).await.expect_err("discovery denied");
    assert!(!error.contains("private"));
    assert_eq!(mock.state().actions, ["start"]);
    mock.state().reject_scan = false;
    let start = std::time::Instant::now();
    let devices = timeout(Duration::from_secs(10), bus.run(Command::Scan))
        .await
        .expect("bounded scan")
        .expect("scan");
    assert!(start.elapsed() >= Duration::from_secs(6));
    assert!(devices[0].connected);
    assert_eq!(mock.state().actions, ["start", "start", "stop"]);
}

#[tokio::test]
async fn aborting_discovery_drops_the_lease_owning_connection() {
    let bus = PrivateBus::new();
    let mock = Bluez::default();
    let bluez = serve(&bus, &mock).await;
    let started = mock.state().scan_started.clone();
    let task = tokio::spawn(run_with_connection(bus.connect().await, Command::Scan));
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("discovery started");
    let scanner = mock.state().scanner.clone().expect("lease owner");
    task.abort();
    assert!(task.await.expect_err("aborted").is_cancelled());
    wait_for_disconnect(&bluez, &scanner).await;
}

async fn wait_for_disconnect(bluez: &Connection, client: &str) {
    let dbus = zbus::fdo::DBusProxy::new(bluez).await.expect("dbus");
    timeout(Duration::from_secs(2), async {
        while dbus
            .name_has_owner(client.try_into().expect("client name"))
            .await
            .expect("owner check")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("connection closed");
}

#[tokio::test]
async fn aborting_pair_drops_the_registered_agent_connection() {
    let bus = PrivateBus::new();
    let mock = Bluez::default();
    let bluez = serve(&bus, &mock).await;
    let started = mock.state().pairing.clone();
    let task = tokio::spawn(run_with_connection(
        bus.connect().await,
        Command::Pair(NEARBY.into()),
    ));
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("Pair started");
    let (client, _) = mock.state().agent.clone().expect("registered");
    task.abort();
    assert!(task.await.expect_err("aborted").is_cancelled());
    wait_for_disconnect(&bluez, &client).await;
    mock.state().finish_pair.notify_one();
}

#[tokio::test]
async fn absent_bluez_is_unavailable_without_activation() {
    let bus = PrivateBus::new();
    assert_eq!(
        bus.run(Command::List).await,
        Err("Bluetooth is unavailable.")
    );
}
