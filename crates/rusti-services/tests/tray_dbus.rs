use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::os::fd::OwnedFd;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusti_core::config::ServicesConfig;
use rusti_services::tray::{
    activate_tray_item, click_tray_menu_item, decode_sni_argb32_pixmap, fetch_tray_menu,
    parse_dbusmenu_layout, run_tray_watcher, select_best_sni_pixmap,
};
use rusti_services::{
    InhibitorState, ServiceCommand, ServiceEvent, ServicesManager, SessionAction, TrayMenuItem,
    TrayPixmap,
};
use rusti_umbriel::UmbrielAction;
use tempfile::TempDir;
use tokio::net::unix::pipe;
use tokio::sync::watch;
use zbus::{OwnedObjectPath, OwnedVariant, Structure};

struct PrivateDbus {
    _dir: TempDir,
    child: Child,
    address: String,
}

impl PrivateDbus {
    async fn connect(&self) -> zbus::Connection {
        zbus::connection::Builder::address(self.address.as_str())
            .build()
            .await
            .expect("connect to private bus")
    }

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

type DbusMenuLayout = (i32, HashMap<String, OwnedVariant>, Vec<OwnedVariant>);
type SniPixmapEntry = (i32, i32, Vec<u8>);
type SniToolTip = (String, Vec<SniPixmapEntry>, String, String);

fn make_menu_node(
    id: i32,
    props: HashMap<String, OwnedVariant>,
    children: Vec<OwnedVariant>,
) -> OwnedVariant {
    let structure = Structure::from((id, props, children));
    OwnedVariant::try_from(structure).expect("encode dbusmenu node")
}

fn owned_str(s: &str) -> OwnedVariant {
    OwnedVariant::from(zbus::Str::from(s))
}

#[test]
fn test_decode_sni_argb32_pixmap_converts_network_order_and_rejects_malformed() {
    // Valid 2x1 ARGB32 network byte order -> RGBA8
    let argb = [0xFF, 0x11, 0x22, 0x33, 0x80, 0xAA, 0xBB, 0xCC];
    let decoded = decode_sni_argb32_pixmap(2, 1, &argb).expect("valid 2x1 ARGB32 pixmap");
    assert_eq!(
        decoded,
        TrayPixmap {
            width: 2,
            height: 1,
            rgba: vec![0x11, 0x22, 0x33, 0xFF, 0xAA, 0xBB, 0xCC, 0x80],
        }
    );

    // Boundary: 512x1 is accepted, 513x1 is rejected.
    let valid_edge = vec![0xFFu8; 512 * 4];
    let decoded_edge = decode_sni_argb32_pixmap(512, 1, &valid_edge).expect("512x1 within limit");
    assert_eq!(decoded_edge.width, 512);
    assert_eq!(decoded_edge.height, 1);
    assert_eq!(decoded_edge.rgba.len(), 512 * 4);
    assert!(decode_sni_argb32_pixmap(513, 1, &vec![0u8; 513 * 4]).is_none());
    assert!(decode_sni_argb32_pixmap(1, 513, &vec![0u8; 513 * 4]).is_none());

    // Rejects zero, negative, oversized, overflow, and mismatched lengths without panicking.
    assert!(decode_sni_argb32_pixmap(0, 1, &[]).is_none());
    assert!(decode_sni_argb32_pixmap(1, 0, &[]).is_none());
    assert!(decode_sni_argb32_pixmap(-4, 4, &[0u8; 64]).is_none());
    assert!(decode_sni_argb32_pixmap(4, -4, &[0u8; 64]).is_none());
    assert!(decode_sni_argb32_pixmap(i32::MIN, 1, &[]).is_none());
    assert!(decode_sni_argb32_pixmap(i32::MAX, i32::MAX, &[]).is_none());
    assert!(decode_sni_argb32_pixmap(2, 1, &argb[..7]).is_none());
    assert!(decode_sni_argb32_pixmap(2, 1, &[0u8; 12]).is_none());

    // select_best_sni_pixmap picks closest valid dimension and skips malformed entries.
    let make_valid_sq = |dim: i32, r: u8| -> (i32, i32, Vec<u8>) {
        let mut bytes = Vec::with_capacity((dim * dim * 4) as usize);
        for _ in 0..(dim * dim) {
            bytes.extend_from_slice(&[0xFF, r, 0x00, 0x00]);
        }
        (dim, dim, bytes)
    };
    let candidates = vec![
        (24, 24, vec![0u8; 10]), // malformed length -> skipped despite exact target size
        (-24, 24, vec![0u8; 2304]), // negative -> skipped
        (600, 600, vec![0u8; 4]), // oversized -> skipped
        make_valid_sq(16, 0x10),
        make_valid_sq(22, 0x22),
        make_valid_sq(48, 0x48),
    ];
    let best = select_best_sni_pixmap(&candidates, 24).expect("select closest valid pixmap");
    assert_eq!(best.width, 22);
    assert_eq!(best.height, 22);
    assert_eq!(best.rgba[0], 0x22);

    // Tie-breaker: 16 vs 32 for target 24 prefers 32 (crisper downscale than upscale).
    let tie = vec![make_valid_sq(16, 0x16), make_valid_sq(32, 0x32)];
    let best_tie = select_best_sni_pixmap(&tie, 24).expect("tie break favors larger");
    assert_eq!(best_tie.width, 32);

    // All malformed or empty -> None.
    assert!(select_best_sni_pixmap(&[], 24).is_none());
    assert!(select_best_sni_pixmap(&[(0, 0, vec![]), (24, 24, vec![1, 2])], 24).is_none());
}

#[test]
fn test_parse_dbusmenu_layout_extracts_nested_tree_skips_invisible_and_caps_depth() {
    let mut open_props = HashMap::new();
    open_props.insert("label".to_owned(), owned_str("Open Window"));

    let mut hidden_props = HashMap::new();
    hidden_props.insert("label".to_owned(), owned_str("Hidden Entry"));
    hidden_props.insert("visible".to_owned(), OwnedVariant::from(false));
    let hidden_child = make_menu_node(
        21,
        HashMap::from([("label".to_owned(), owned_str("Hidden Child"))]),
        vec![],
    );

    let mut sep_props = HashMap::new();
    sep_props.insert("type".to_owned(), owned_str("separator"));

    let mut toggle_props = HashMap::new();
    toggle_props.insert("label".to_owned(), owned_str("Mute"));
    toggle_props.insert("enabled".to_owned(), OwnedVariant::from(false));
    toggle_props.insert("toggle-type".to_owned(), owned_str("checkmark"));
    toggle_props.insert("toggle-state".to_owned(), OwnedVariant::from(1i32));

    // Build 6-level deep chain (depth 0..=5); max depth 4 must keep levels 0..=3 and drop >= 4.
    let level5 = make_menu_node(
        105,
        HashMap::from([("label".to_owned(), owned_str("Level 5"))]),
        vec![],
    );
    let level4 = make_menu_node(
        104,
        HashMap::from([("label".to_owned(), owned_str("Level 4"))]),
        vec![level5],
    );
    let level3 = make_menu_node(
        103,
        HashMap::from([("label".to_owned(), owned_str("Level 3"))]),
        vec![level4],
    );
    let level2 = make_menu_node(
        102,
        HashMap::from([("label".to_owned(), owned_str("Level 2"))]),
        vec![level3],
    );
    let level1 = make_menu_node(
        101,
        HashMap::from([("label".to_owned(), owned_str("Level 1"))]),
        vec![level2],
    );
    let level0 = make_menu_node(
        100,
        HashMap::from([("label".to_owned(), owned_str("Level 0"))]),
        vec![level1],
    );

    let root = make_menu_node(
        0,
        HashMap::new(),
        vec![
            make_menu_node(1, open_props, vec![]),
            make_menu_node(2, hidden_props, vec![hidden_child]),
            make_menu_node(3, sep_props, vec![]),
            make_menu_node(4, toggle_props, vec![]),
            level0,
        ],
    );

    let items = parse_dbusmenu_layout(&root);
    assert_eq!(items.len(), 4, "invisible item must be skipped");
    assert_eq!(
        items[0],
        TrayMenuItem {
            id: 1,
            label: "Open Window".to_owned(),
            enabled: true,
            visible: true,
            is_separator: false,
            toggle_type: None,
            toggle_state: None,
            children: vec![],
        }
    );
    assert!(items[1].is_separator);
    assert_eq!(items[1].id, 3);
    assert_eq!(items[2].id, 4);
    assert_eq!(items[2].label, "Mute");
    assert!(!items[2].enabled);
    assert_eq!(items[2].toggle_type.as_deref(), Some("checkmark"));
    assert_eq!(items[2].toggle_state, Some(1));

    // Verify nesting depth capped at 4 (indices 100 -> 101 -> 102 -> 103, 104 truncated).
    let d0 = &items[3];
    assert_eq!(d0.id, 100);
    let d1 = &d0.children[0];
    assert_eq!(d1.id, 101);
    let d2 = &d1.children[0];
    assert_eq!(d2.id, 102);
    let d3 = &d2.children[0];
    assert_eq!(d3.id, 103);
    assert!(
        d3.children.is_empty(),
        "recursion beyond max depth 4 must be truncated cleanly"
    );

    // Malformed non-structure root returns empty vec without panicking.
    assert!(parse_dbusmenu_layout(&OwnedVariant::from(99i32)).is_empty());
}

#[zbus::proxy(
    interface = "org.kde.StatusNotifierWatcher",
    default_service = "org.kde.StatusNotifierWatcher",
    default_path = "/StatusNotifierWatcher"
)]
trait TestStatusNotifierWatcher {
    #[zbus(name = "RegisterStatusNotifierItem")]
    fn register_status_notifier_item(&self, service: &str) -> zbus::Result<()>;

    #[zbus(name = "RegisterStatusNotifierHost")]
    fn register_status_notifier_host(&self, service: &str) -> zbus::Result<()>;

    #[zbus(property, name = "RegisteredStatusNotifierItems")]
    fn registered_status_notifier_items(&self) -> zbus::Result<Vec<String>>;

    #[zbus(property, name = "IsStatusNotifierHostRegistered")]
    fn is_status_notifier_host_registered(&self) -> zbus::Result<bool>;

    #[zbus(property, name = "ProtocolVersion")]
    fn protocol_version(&self) -> zbus::Result<i32>;
}

struct MockSniItem {
    id: String,
    title: String,
    icon_name: String,
    icon_theme_path: String,
    pixmaps: Vec<(i32, i32, Vec<u8>)>,
    tooltip_title: String,
    tooltip_body: String,
    menu_path: String,
    item_is_menu: bool,
    activations: Arc<Mutex<Vec<(i32, i32)>>>,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl MockSniItem {
    #[zbus(property, name = "Id")]
    fn id(&self) -> &str {
        &self.id
    }

    #[zbus(property, name = "Title")]
    fn title(&self) -> &str {
        &self.title
    }

    #[zbus(property, name = "Status")]
    fn status(&self) -> &str {
        "Active"
    }

    #[zbus(property, name = "IconName")]
    fn icon_name(&self) -> &str {
        &self.icon_name
    }

    #[zbus(property, name = "IconThemePath")]
    fn icon_theme_path(&self) -> &str {
        &self.icon_theme_path
    }

    #[zbus(property, name = "IconPixmap")]
    fn icon_pixmap(&self) -> Vec<SniPixmapEntry> {
        self.pixmaps.clone()
    }

    #[zbus(property, name = "ToolTip")]
    fn tool_tip(&self) -> SniToolTip {
        (
            String::new(),
            Vec::new(),
            self.tooltip_title.clone(),
            self.tooltip_body.clone(),
        )
    }

    #[zbus(property, name = "Menu")]
    fn menu(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(self.menu_path.as_str()).expect("valid menu path")
    }

    #[zbus(property, name = "ItemIsMenu")]
    fn item_is_menu(&self) -> bool {
        self.item_is_menu
    }

    #[zbus(name = "Activate")]
    fn activate(&self, x: i32, y: i32) {
        self.activations
            .lock()
            .expect("lock activations")
            .push((x, y));
    }

    #[zbus(signal, name = "NewTitle")]
    async fn new_title(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;
}

struct MockDBusMenu {
    events: Arc<Mutex<Vec<(i32, String)>>>,
}

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl MockDBusMenu {
    #[zbus(name = "AboutToShow")]
    fn about_to_show(&self, _id: i32) -> bool {
        false
    }

    #[zbus(name = "GetLayout")]
    fn get_layout(
        &self,
        _parent_id: i32,
        _recursion_depth: i32,
        _property_names: Vec<String>,
    ) -> (u32, DbusMenuLayout) {
        let open = make_menu_node(
            10,
            HashMap::from([("label".to_owned(), owned_str("Open"))]),
            vec![],
        );
        let hidden = make_menu_node(
            11,
            HashMap::from([
                ("label".to_owned(), owned_str("Hidden")),
                ("visible".to_owned(), OwnedVariant::from(false)),
            ]),
            vec![],
        );
        let sep = make_menu_node(
            12,
            HashMap::from([("type".to_owned(), owned_str("separator"))]),
            vec![],
        );
        let sub_child = make_menu_node(
            42,
            HashMap::from([("label".to_owned(), owned_str("Quit"))]),
            vec![],
        );
        let sub = make_menu_node(
            13,
            HashMap::from([("label".to_owned(), owned_str("Actions"))]),
            vec![sub_child],
        );
        (1, (0, HashMap::new(), vec![open, hidden, sep, sub]))
    }

    #[zbus(name = "Event")]
    fn event(&self, id: i32, event_id: String, _data: OwnedVariant, _timestamp: u32) {
        self.events
            .lock()
            .expect("lock menu events")
            .push((id, event_id));
    }
}

#[tokio::test]
async fn test_tray_watcher_registers_fetches_dbusmenu_and_evicts_on_client_disconnect() {
    let bus = PrivateDbus::start();

    let conn_a = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("connect watcher connection A");

    let (event_tx, event_rx) = async_channel::bounded(32);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let watcher_handle = tokio::spawn(run_tray_watcher(conn_a.clone(), event_tx, shutdown_rx));

    // Wait for initial empty tray snapshot signaling watcher readiness.
    let initial = tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
        .await
        .expect("timed out waiting for initial tray event")
        .expect("event channel open");
    assert_eq!(initial, ServiceEvent::Tray(Vec::new()));

    // Verify StatusNotifierWatcher properties are exported accurately (uncached live queries).
    let watcher_probe = TestStatusNotifierWatcherProxy::builder(&conn_a)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .expect("create watcher proxy");
    assert_eq!(
        watcher_probe
            .protocol_version()
            .await
            .expect("protocol version"),
        0
    );
    assert!(
        watcher_probe
            .is_status_notifier_host_registered()
            .await
            .expect("host registered")
    );
    assert!(
        watcher_probe
            .registered_status_notifier_items()
            .await
            .expect("registered items")
            .is_empty()
    );
    watcher_probe
        .register_status_notifier_host("org.kde.StatusNotifierHost-rusti-test")
        .await
        .expect("register host");

    // A second watcher on the same bus must NOT replace connection A and must degrade cleanly.
    let conn_conflict = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("connect second watcher");
    let (conflict_tx, conflict_rx) = async_channel::bounded(8);
    let (_conflict_shutdown_tx, conflict_shutdown_rx) = watch::channel(false);
    let conflict_handle = tokio::spawn(run_tray_watcher(
        conn_conflict,
        conflict_tx,
        conflict_shutdown_rx,
    ));
    tokio::time::timeout(Duration::from_secs(2), conflict_handle)
        .await
        .expect("conflicting watcher must exit gracefully")
        .expect("conflicting watcher task panicked");
    assert_eq!(
        conflict_rx.try_recv().ok(),
        Some(ServiceEvent::Tray(Vec::new()))
    );

    // Register mock SNI + DBusMenu on connection B using path-only registration ("/StatusNotifierItem").
    let activations = Arc::new(Mutex::new(Vec::new()));
    let menu_events = Arc::new(Mutex::new(Vec::new()));
    let argb_2x1 = vec![0xFF, 0x11, 0x22, 0x33, 0x80, 0xAA, 0xBB, 0xCC];
    let conn_b = zbus::connection::Builder::address(bus.address.as_str())
        .serve_at(
            "/StatusNotifierItem",
            MockSniItem {
                id: "mock-app".to_owned(),
                title: "Mock Tray App".to_owned(),
                icon_name: "mock-tray-icon".to_owned(),
                icon_theme_path: "/tmp/mock-icons".to_owned(),
                pixmaps: vec![(2, 1, argb_2x1)],
                tooltip_title: "Mock Tray".to_owned(),
                tooltip_body: "Connected".to_owned(),
                menu_path: "/MenuBar".to_owned(),
                item_is_menu: false,
                activations: Arc::clone(&activations),
            },
        )
        .serve_at(
            "/MenuBar",
            MockDBusMenu {
                events: Arc::clone(&menu_events),
            },
        )
        .build()
        .await
        .expect("connect mock tray client B");

    TestStatusNotifierWatcherProxy::new(&conn_b)
        .await
        .expect("watcher proxy on B")
        .register_status_notifier_item("/StatusNotifierItem")
        .await
        .expect("register path-only SNI item");

    let items = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Tray(items) = event_rx.recv().await.expect("event channel open")
                && !items.is_empty()
            {
                return items;
            }
        }
    })
    .await
    .expect("timed out waiting for registered tray item");

    assert_eq!(items.len(), 1);
    let item_b = &items[0];
    assert_eq!(item_b.title, "Mock Tray App");
    assert_eq!(item_b.tooltip, "Mock Tray\nConnected");
    assert_eq!(item_b.icon_name.as_deref(), Some("mock-tray-icon"));
    assert_eq!(item_b.icon_theme_path.as_deref(), Some("/tmp/mock-icons"));
    assert_eq!(item_b.menu_path.as_deref(), Some("/MenuBar"));
    assert_eq!(
        item_b.pixmap,
        Some(TrayPixmap {
            width: 2,
            height: 1,
            rgba: vec![0x11, 0x22, 0x33, 0xFF, 0xAA, 0xBB, 0xCC, 0x80],
        })
    );

    // Exercise Activate, fetch_tray_menu, and click_tray_menu_item against connection B.
    activate_tray_item(&conn_a, &item_b.id, 12, 34)
        .await
        .expect("activate tray item");
    assert_eq!(
        *activations.lock().expect("lock activations"),
        vec![(12, 34)]
    );

    let menu = fetch_tray_menu(&conn_a, &item_b.id)
        .await
        .expect("fetch DBusMenu layout");
    assert_eq!(menu.len(), 3, "hidden item must be filtered out");
    assert_eq!(menu[0].id, 10);
    assert_eq!(menu[0].label, "Open");
    assert!(menu[1].is_separator);
    assert_eq!(menu[2].id, 13);
    assert_eq!(menu[2].children.len(), 1);
    assert_eq!(menu[2].children[0].id, 42);
    assert_eq!(menu[2].children[0].label, "Quit");

    click_tray_menu_item(&conn_a, &item_b.id, 42)
        .await
        .expect("click DBusMenu item");
    assert_eq!(
        *menu_events.lock().expect("lock menu events"),
        vec![(42, "clicked".to_owned())]
    );

    // Emit a live SNI NewTitle signal from connection B and verify debounced snapshot refresh.
    {
        let sni_b_iface = conn_b
            .object_server()
            .interface::<_, MockSniItem>("/StatusNotifierItem")
            .await
            .expect("resolve mock SNI B interface");
        let mut dev = sni_b_iface.get_mut().await;
        dev.title = "Mock Tray App (Updated)".to_owned();
        MockSniItem::new_title(sni_b_iface.signal_emitter())
            .await
            .expect("emit NewTitle");
    }
    let updated_items = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Tray(items) = event_rx.recv().await.expect("event channel open")
                && items.iter().any(|it| it.title == "Mock Tray App (Updated)")
            {
                return items;
            }
        }
    })
    .await
    .expect("timed out waiting for live SNI NewTitle update");
    assert_eq!(updated_items.len(), 1);
    assert_eq!(updated_items[0].title, "Mock Tray App (Updated)");

    // Register a second SNI client on connection C using Electron/Ayatana `service/object/path` format.
    let conn_c = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.example.ElectronTray")
        .serve_at(
            "/org/ayatana/NotificationItem/electron_tray",
            MockSniItem {
                id: "electron-tray".to_owned(),
                title: "Electron App".to_owned(),
                icon_name: "electron-icon".to_owned(),
                icon_theme_path: String::new(),
                pixmaps: Vec::new(),
                tooltip_title: String::new(),
                tooltip_body: String::new(),
                menu_path: "/".to_owned(),
                item_is_menu: true,
                activations: Arc::new(Mutex::new(Vec::new())),
            },
        )
        .build()
        .await
        .expect("connect mock tray client C");

    TestStatusNotifierWatcherProxy::new(&conn_c)
        .await
        .expect("watcher proxy on C")
        .register_status_notifier_item(
            "org.example.ElectronTray/org/ayatana/NotificationItem/electron_tray",
        )
        .await
        .expect("register service/path SNI item");

    let two_items = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Tray(items) = event_rx.recv().await.expect("event channel open")
                && items.len() == 2
            {
                return items;
            }
        }
    })
    .await
    .expect("timed out waiting for second tray item");
    assert!(
        two_items
            .iter()
            .any(|item| item.title == "Electron App" && item.item_is_menu)
    );

    // Drop connection C abruptly -> evicted via NameOwnerChanged.
    drop(conn_c);
    let after_drop_c = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Tray(items) = event_rx.recv().await.expect("event channel open")
                && items.len() == 1
            {
                return items;
            }
        }
    })
    .await
    .expect("timed out waiting for connection C eviction");
    assert_eq!(after_drop_c[0].title, "Mock Tray App (Updated)");

    // Drop connection B abruptly without unregistering -> Tray(empty) arrives via NameOwnerChanged.
    drop(conn_b);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Tray(items) = event_rx.recv().await.expect("event channel open")
                && items.is_empty()
            {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for Tray(empty) after connection B disconnect");

    assert!(
        watcher_probe
            .registered_status_notifier_items()
            .await
            .expect("registered items after eviction")
            .is_empty()
    );

    shutdown_tx.send(true).expect("signal tray shutdown");
    tokio::time::timeout(Duration::from_millis(500), watcher_handle)
        .await
        .expect("tray watcher did not exit promptly on shutdown")
        .expect("tray watcher panicked");
}

async fn start_test_watcher(
    conn: &zbus::Connection,
) -> (
    async_channel::Receiver<ServiceEvent>,
    watch::Sender<bool>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, rx) = async_channel::bounded(8);
    let (shutdown, shutdown_rx) = watch::channel(false);
    let task = tokio::spawn(run_tray_watcher(conn.clone(), tx, shutdown_rx));
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("initial tray snapshot")
            .expect("tray channel open"),
        ServiceEvent::Tray(Vec::new())
    );
    (rx, shutdown, task)
}

async fn stop_test_watcher(shutdown: watch::Sender<bool>, task: tokio::task::JoinHandle<()>) {
    shutdown.send_replace(true);
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("watcher shutdown")
        .expect("watcher panicked");
}

#[test]
fn tray_budget_covers_the_entire_menu() {
    let groups = (1..=4)
        .map(|id| {
            let children = (1..=150)
                .map(|i| make_menu_node(id * 1000 + i, HashMap::new(), vec![]))
                .collect();
            make_menu_node(id, HashMap::new(), children)
        })
        .collect();
    let tree = parse_dbusmenu_layout(&make_menu_node(0, HashMap::new(), groups));
    assert_eq!(
        tree.iter().map(|n| 1 + n.children.len()).sum::<usize>(),
        512
    );
}

#[tokio::test]
async fn tray_budget_limits_items_and_hosts_but_allows_refreshes() {
    let bus = PrivateDbus::start();
    let conn = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("watcher");
    let (_events, stop, task) = start_test_watcher(&conn).await;
    let client = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("client");
    let watcher = TestStatusNotifierWatcherProxy::new(&client)
        .await
        .expect("proxy");
    for i in 0..8 {
        watcher
            .register_status_notifier_item(&format!("/item{i}"))
            .await
            .expect("register item");
        watcher
            .register_status_notifier_host(&format!("org.example.Host{i}"))
            .await
            .expect("register host");
    }
    watcher
        .register_status_notifier_item("/item0")
        .await
        .expect("refresh existing item");
    watcher
        .register_status_notifier_host("org.example.Host0")
        .await
        .expect("existing host");
    assert!(
        watcher
            .register_status_notifier_item("/extra")
            .await
            .is_err()
    );
    assert!(
        watcher
            .register_status_notifier_host("org.example.Extra")
            .await
            .is_err()
    );
    let other = bus.connect().await;
    let peer = TestStatusNotifierWatcherProxy::new(&other)
        .await
        .expect("second proxy");
    peer.register_status_notifier_item("/extra")
        .await
        .expect("independent sender");
    peer.register_status_notifier_host("org.example.Extra")
        .await
        .expect("independent host");
    stop_test_watcher(stop, task).await;
}

#[tokio::test]
async fn test_tray_watcher_preserves_name_owned_by_shared_connection() {
    const NAME: &str = "org.kde.StatusNotifierWatcher";
    let bus = PrivateDbus::start();
    let shared = bus.connect().await;
    let observer = bus.connect().await;
    shared
        .request_name_with_flags(NAME, zbus::fdo::RequestNameFlags::DO_NOT_QUEUE)
        .await
        .expect("reserve watcher name");
    let (_events, shutdown, task) = start_test_watcher(&shared).await;
    stop_test_watcher(shutdown, task).await;

    let dbus = zbus::fdo::DBusProxy::new(&observer)
        .await
        .expect("bus proxy");
    let owner = dbus
        .get_name_owner(NAME.try_into().expect("watcher name"))
        .await
        .expect("watcher must not release a pre-existing claim");
    assert_eq!(
        owner.as_str(),
        shared.unique_name().expect("shared name").as_str()
    );
}

#[tokio::test]
async fn test_tray_watcher_only_registers_names_owned_by_sender() {
    let bus = PrivateDbus::start();
    let conn = bus.connect().await;
    let (events, shutdown, task) = start_test_watcher(&conn).await;
    let peer = bus.connect().await;
    peer.request_name_with_flags(
        "org.example.Peer",
        zbus::fdo::RequestNameFlags::DO_NOT_QUEUE,
    )
    .await
    .expect("reserve peer name");
    let client = bus.connect().await;
    let watcher = TestStatusNotifierWatcherProxy::builder(&client)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .expect("watcher proxy");

    for target in [
        peer.unique_name().expect("peer name").as_str(),
        "org.example.Peer/Item",
        "org.example.Unclaimed",
    ] {
        let error = watcher
            .register_status_notifier_item(target)
            .await
            .expect_err("cannot register a foreign or unowned name");
        assert!(
            matches!(&error, zbus::Error::FDO(reason)
                if matches!(reason.as_ref(), zbus::fdo::Error::AccessDenied(_))),
            "{error}"
        );
    }
    assert!(
        watcher
            .registered_status_notifier_items()
            .await
            .expect("registry")
            .is_empty()
    );
    assert!(events.is_empty());

    let own = client.unique_name().expect("client name").as_str();
    watcher
        .register_status_notifier_item(own)
        .await
        .expect("own unique name");
    client
        .request_name_with_flags(
            "org.example.Client",
            zbus::fdo::RequestNameFlags::DO_NOT_QUEUE,
        )
        .await
        .expect("reserve client name");
    watcher
        .register_status_notifier_item("org.example.Client/Item")
        .await
        .expect("own well-known name");
    assert_eq!(
        watcher
            .registered_status_notifier_items()
            .await
            .expect("registry"),
        [
            format!("{own}/StatusNotifierItem"),
            "org.example.Client/Item".to_owned()
        ]
    );
    stop_test_watcher(shutdown, task).await;
}

struct GatedSniItem {
    requests: async_channel::Sender<tokio::sync::oneshot::Sender<String>>,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl GatedSniItem {
    #[zbus(property)]
    async fn title(&self) -> String {
        let (reply, title) = tokio::sync::oneshot::channel();
        self.requests.send(reply).await.expect("record GetAll");
        title.await.expect("release GetAll")
    }
}

#[tokio::test]
async fn test_tray_watcher_discards_late_query_without_refreshing_again() {
    let bus = PrivateDbus::start();
    let conn = bus.connect().await;
    let (events, shutdown, task) = start_test_watcher(&conn).await;
    let (requests, queries) = async_channel::bounded(4);
    let client = zbus::connection::Builder::address(bus.address.as_str())
        .serve_at("/StatusNotifierItem", GatedSniItem { requests })
        .build()
        .await
        .expect("connect tray client");
    let watcher = TestStatusNotifierWatcherProxy::new(&client)
        .await
        .expect("watcher proxy");
    let register = || async {
        watcher
            .register_status_notifier_item("/StatusNotifierItem")
            .await
            .expect("register item");
        tokio::time::timeout(Duration::from_secs(1), queries.recv())
            .await
            .expect("GetAll")
            .expect("query channel open")
    };
    let old = register().await;
    let current = register().await;
    current
        .send("current".into())
        .expect("release current query");
    let ServiceEvent::Tray(items) = tokio::time::timeout(Duration::from_secs(1), events.recv())
        .await
        .expect("current snapshot")
        .expect("event channel open")
    else {
        panic!("expected tray snapshot")
    };
    assert_eq!(items[0].title, "current");
    old.send("stale".into()).expect("release stale query");
    tokio::select! {
        event = events.recv() => panic!("late reply published: {event:?}"),
        _ = queries.recv() => panic!("late reply triggered a redundant GetAll"),
        () = tokio::time::sleep(Duration::from_millis(200)) => {}
    }
    stop_test_watcher(shutdown, task).await;
}

#[tokio::test]
async fn test_tray_watcher_repeated_stalled_item_does_not_block_another_client() {
    let bus = PrivateDbus::start();
    let conn = bus.connect().await;
    let (events, shutdown, task) = start_test_watcher(&conn).await;
    let gated_client = || async {
        let (requests, queries) = async_channel::bounded(1);
        let client = zbus::connection::Builder::address(bus.address.as_str())
            .serve_at("/StatusNotifierItem", GatedSniItem { requests })
            .build()
            .await
            .expect("connect tray client");
        (client, queries)
    };
    let (stalled, queries) = gated_client().await;
    let (peer, peer_queries) = gated_client().await;
    let watcher = TestStatusNotifierWatcherProxy::new(&stalled)
        .await
        .expect("watcher proxy");
    let other = TestStatusNotifierWatcherProxy::new(&peer)
        .await
        .expect("peer proxy");

    // Confirm each GetAll started, and keep every reply pending past the peer's snapshot.
    let mut pending = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), async {
        for _ in 0..16 {
            watcher
                .register_status_notifier_item("/StatusNotifierItem")
                .await
                .expect("register stalled item");
            pending.push(queries.recv().await.expect("stalled GetAll"));
        }
        other
            .register_status_notifier_item("/StatusNotifierItem")
            .await
            .expect("register peer");
        peer_queries
            .recv()
            .await
            .expect("peer GetAll")
            .send("healthy".into())
            .expect("release peer");
        let ServiceEvent::Tray(items) = events.recv().await.expect("event channel open") else {
            panic!("expected tray snapshot")
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "healthy");
    })
    .await
    .expect("peer must appear before the stalled queries time out");
    stop_test_watcher(shutdown, task).await;
    for reply in pending {
        reply.send("stale".into()).expect("release stalled query");
    }
}

struct HungSniItem;

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl HungSniItem {
    #[zbus(property, name = "Title")]
    async fn title(&self) -> String {
        std::future::pending().await
    }

    #[zbus(name = "Activate")]
    async fn activate(&self, _x: i32, _y: i32) {
        std::future::pending::<()>().await;
    }
}

#[tokio::test]
async fn test_tray_watcher_skips_hung_sni_client_and_bounds_activate() {
    let bus = PrivateDbus::start();

    let conn_a = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("connect watcher");
    let (event_tx, event_rx) = async_channel::bounded(32);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let watcher_handle = tokio::spawn(run_tray_watcher(conn_a.clone(), event_tx, shutdown_rx));

    let initial = tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
        .await
        .expect("initial tray event")
        .expect("channel open");
    assert_eq!(initial, ServiceEvent::Tray(Vec::new()));

    // Register a hung SNI client AND a responsive SNI client.
    let conn_hung = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.example.AaaHungTray")
        .serve_at("/StatusNotifierItem", HungSniItem)
        .build()
        .await
        .expect("connect hung tray client");
    TestStatusNotifierWatcherProxy::new(&conn_hung)
        .await
        .expect("watcher proxy on hung")
        .register_status_notifier_item("org.example.AaaHungTray")
        .await
        .expect("register hung tray item");

    let conn_ok = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.example.ZzzHealthyTray")
        .serve_at(
            "/StatusNotifierItem",
            MockSniItem {
                id: "healthy".to_owned(),
                title: "Healthy Tray".to_owned(),
                icon_name: "ok".to_owned(),
                icon_theme_path: String::new(),
                pixmaps: Vec::new(),
                tooltip_title: String::new(),
                tooltip_body: String::new(),
                menu_path: "/".to_owned(),
                item_is_menu: false,
                activations: Arc::new(Mutex::new(Vec::new())),
            },
        )
        .build()
        .await
        .expect("connect healthy tray client");
    TestStatusNotifierWatcherProxy::new(&conn_ok)
        .await
        .expect("watcher proxy on healthy")
        .register_status_notifier_item("org.example.ZzzHealthyTray")
        .await
        .expect("register healthy tray item");

    let items = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if let ServiceEvent::Tray(items) = event_rx.recv().await.expect("channel open")
                && items.iter().any(|it| it.title == "Healthy Tray")
            {
                return items;
            }
        }
    })
    .await
    .expect("tray watcher stalled on hung SNI client");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].title, "Healthy Tray");

    // Calling Activate on the hung item must fail with a bounded timeout error instead of hanging.
    let started = Instant::now();
    let act_res =
        activate_tray_item(&conn_a, "org.example.AaaHungTray/StatusNotifierItem", 0, 0).await;
    assert!(act_res.is_err(), "hung Activate must return timeout Err");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "hung Activate took too long: {:?}",
        started.elapsed()
    );

    drop(conn_hung);
    drop(conn_ok);
    shutdown_tx.send(true).expect("signal shutdown");
    tokio::time::timeout(Duration::from_millis(500), watcher_handle)
        .await
        .expect("watcher prompt shutdown")
        .expect("watcher panicked");
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.login1")]
enum MockLogindError {
    #[zbus(error)]
    ZBus(zbus::Error),
    BlockedByInhibitorLock(String),
}

#[derive(Default)]
struct MockLogindState {
    inhibit_read_ends: Vec<fs::File>,
    reject_suspend_with_inhibitor_lock: usize,
    suspend_rejected_count: usize,
    suspend_calls: Vec<(bool, bool)>, // (interactive, lid_fd_was_already_closed)
}

struct MockLogindManager {
    state: Arc<Mutex<MockLogindState>>,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl MockLogindManager {
    #[zbus(name = "Inhibit")]
    fn inhibit(
        &self,
        _what: String,
        _who: String,
        _why: String,
        _mode: String,
    ) -> zbus::fdo::Result<zbus::OwnedFd> {
        let (tx, rx) = pipe::pipe().map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?;
        let write_fd: OwnedFd = tx
            .into_nonblocking_fd()
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?;
        let read_file = fs::File::from(
            rx.into_nonblocking_fd()
                .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?,
        );
        self.state
            .lock()
            .expect("lock logind state")
            .inhibit_read_ends
            .push(read_file);
        Ok(zbus::OwnedFd::from(write_fd))
    }

    #[zbus(name = "Suspend")]
    fn suspend(&self, interactive: bool) -> Result<(), MockLogindError> {
        let mut guard = self.state.lock().expect("lock logind state");
        let lid_closed = guard.inhibit_read_ends.first().is_some_and(|read_end| {
            let mut buf = [0u8; 1];
            matches!((&*read_end).read(&mut buf), Ok(0))
        });
        if guard.reject_suspend_with_inhibitor_lock > 0 {
            guard.reject_suspend_with_inhibitor_lock -= 1;
            guard.suspend_rejected_count += 1;
            return Err(MockLogindError::BlockedByInhibitorLock(
                "Operation inhibited by lid-awake lock".to_owned(),
            ));
        }
        guard.suspend_calls.push((interactive, lid_closed));
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_services_manager_command_dispatch_lid_awake_suspend_and_tray_menu() {
    let bus = PrivateDbus::start();

    let logind_state = Arc::new(Mutex::new(MockLogindState::default()));
    let _logind_conn = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.freedesktop.login1")
        .serve_at(
            "/org/freedesktop/login1",
            MockLogindManager {
                state: Arc::clone(&logind_state),
            },
        )
        .build()
        .await
        .expect("start mock logind");

    let session_conn = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("connect mock session bus");
    let system_conn = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("connect mock system bus");

    let (umbriel_tx, umbriel_rx) = async_channel::bounded(16);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let config = ServicesConfig {
        lock_command: "swaylock -f --test".to_owned(),
        ..ServicesConfig::default()
    };

    let handle = ServicesManager::spawn_with_connections(
        config,
        Some(session_conn),
        Some(system_conn),
        umbriel_tx,
        shutdown_rx,
    );

    // Wait until tray watcher is ready on the private bus.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Tray(items) =
                handle.event_rx.recv().await.expect("event channel open")
                && items.is_empty()
            {
                break;
            }
        }
    })
    .await
    .expect("wait for initial tray ready");

    // 1. Toggle Lid-Awake ON -> verify InhibitorState { lid_awake: true } and open FD.
    handle
        .cmd_tx
        .send(ServiceCommand::ToggleLidAwake)
        .await
        .expect("send ToggleLidAwake");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Inhibitors(st) =
                handle.event_rx.recv().await.expect("event channel open")
                && st.lid_awake
            {
                assert!(!st.caffeine);
                break;
            }
        }
    })
    .await
    .expect("wait for lid_awake=true event");

    {
        let guard = logind_state.lock().expect("lock logind state");
        assert_eq!(guard.inhibit_read_ends.len(), 1);
        let mut buf = [0u8; 1];
        assert!(matches!(
            (&guard.inhibit_read_ends[0]).read(&mut buf),
            Err(err) if err.kind() == ErrorKind::WouldBlock
        ));
    }

    // 2. Explicit user Suspend MUST release Lid-Awake FD FIRST before calling logind Suspend!
    handle
        .cmd_tx
        .send(ServiceCommand::Session(SessionAction::Suspend))
        .await
        .expect("send Session(Suspend)");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Inhibitors(st) =
                handle.event_rx.recv().await.expect("event channel open")
                && !st.lid_awake
            {
                break;
            }
        }
    })
    .await
    .expect("wait for lid_awake=false before suspend");

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if !logind_state
                .lock()
                .expect("lock logind state")
                .suspend_calls
                .is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("wait for mock logind Suspend call");
    assert_eq!(
        logind_state
            .lock()
            .expect("lock logind state")
            .suspend_calls,
        vec![(false, true)],
        "lid-awake FD must be closed BEFORE logind Suspend(false) is invoked"
    );

    // A timed Caffeine activation must expire even when the command queue stays idle.
    handle
        .cmd_tx
        .send(ServiceCommand::CaffeineFor(Duration::from_millis(100)))
        .await
        .expect("timed caffeine");
    for enabled in [true, false] {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let ServiceEvent::Inhibitors(st) =
                    handle.event_rx.recv().await.expect("event channel open")
                {
                    assert_eq!(st.caffeine, enabled);
                    assert_eq!(st.caffeine_until.is_some(), enabled);
                    break;
                }
            }
        })
        .await
        .expect("timed caffeine event");
    }

    // 3. Session Lock & Logout dispatch expected UmbrielActions (and honor UpdateConfig).
    handle
        .cmd_tx
        .send(ServiceCommand::Session(SessionAction::Lock))
        .await
        .expect("send Lock");
    let lock_action = tokio::time::timeout(Duration::from_secs(2), umbriel_rx.recv())
        .await
        .expect("receive Lock action")
        .expect("umbriel channel open");
    assert_eq!(
        lock_action,
        UmbrielAction::Spawn {
            command: "swaylock -f --test".to_owned(),
        }
    );

    handle
        .cmd_tx
        .send(ServiceCommand::UpdateConfig(ServicesConfig {
            lock_command: "hyprlock".to_owned(),
            ..ServicesConfig::default()
        }))
        .await
        .expect("send UpdateConfig");
    handle
        .cmd_tx
        .send(ServiceCommand::Session(SessionAction::Lock))
        .await
        .expect("send Lock after UpdateConfig");
    let updated_lock = tokio::time::timeout(Duration::from_secs(2), umbriel_rx.recv())
        .await
        .expect("receive updated Lock action")
        .expect("umbriel channel open");
    assert_eq!(
        updated_lock,
        UmbrielAction::Spawn {
            command: "hyprlock".to_owned(),
        }
    );

    handle
        .cmd_tx
        .send(ServiceCommand::Session(SessionAction::Logout))
        .await
        .expect("send Logout");
    let logout_action = tokio::time::timeout(Duration::from_secs(2), umbriel_rx.recv())
        .await
        .expect("receive Logout action")
        .expect("umbriel channel open");
    assert_eq!(logout_action, UmbrielAction::SessionQuit);

    // 4. Register a tray item and test ServicesHandle::fetch_tray_menu + TrayClickMenuItem + TrayActivate!
    let activations = Arc::new(Mutex::new(Vec::new()));
    let menu_events = Arc::new(Mutex::new(Vec::new()));
    let tray_client = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.example.ManagerTray")
        .serve_at(
            "/StatusNotifierItem",
            MockSniItem {
                id: "mgr-tray".to_owned(),
                title: "Manager Tray".to_owned(),
                icon_name: "mgr".to_owned(),
                icon_theme_path: String::new(),
                pixmaps: Vec::new(),
                tooltip_title: String::new(),
                tooltip_body: String::new(),
                menu_path: "/MenuBar".to_owned(),
                item_is_menu: false,
                activations: Arc::clone(&activations),
            },
        )
        .serve_at(
            "/MenuBar",
            MockDBusMenu {
                events: Arc::clone(&menu_events),
            },
        )
        .build()
        .await
        .expect("connect manager tray client");

    TestStatusNotifierWatcherProxy::new(&tray_client)
        .await
        .expect("watcher proxy")
        .register_status_notifier_item("org.example.ManagerTray")
        .await
        .expect("register manager tray item");

    let tray_items = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Tray(items) =
                handle.event_rx.recv().await.expect("event channel open")
                && !items.is_empty()
            {
                return items;
            }
        }
    })
    .await
    .expect("wait for manager tray item");
    let item_id = tray_items[0].id.clone();

    let fetched_menu = handle
        .fetch_tray_menu(&item_id)
        .await
        .expect("fetch_tray_menu via ServicesHandle");
    assert_eq!(fetched_menu.len(), 3);
    assert_eq!(fetched_menu[0].label, "Open");

    handle
        .cmd_tx
        .send(ServiceCommand::TrayActivate {
            item_id: item_id.clone(),
            x: 5,
            y: 6,
        })
        .await
        .expect("send TrayActivate");
    handle
        .cmd_tx
        .send(ServiceCommand::TrayClickMenuItem {
            item_id,
            menu_item_id: 42,
        })
        .await
        .expect("send TrayClickMenuItem");

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let act_done = !activations.lock().expect("lock activations").is_empty();
            let menu_done = !menu_events.lock().expect("lock menu events").is_empty();
            if act_done && menu_done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("wait for TrayActivate & TrayClickMenuItem delivery");
    assert_eq!(*activations.lock().expect("lock activations"), vec![(5, 6)]);
    assert_eq!(
        *menu_events.lock().expect("lock menu events"),
        vec![(42, "clicked".to_owned())]
    );

    drop(tray_client);
    shutdown_tx.send(true).expect("signal manager shutdown");
    tokio::time::timeout(Duration::from_secs(1), handle.join())
        .await
        .expect("ServicesManager did not shut down cleanly within 1 s");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_services_manager_retries_suspend_after_releasing_lid_awake_inhibitor() {
    let bus = PrivateDbus::start();

    let logind_state = Arc::new(Mutex::new(MockLogindState {
        reject_suspend_with_inhibitor_lock: 2,
        ..MockLogindState::default()
    }));
    let _logind_conn = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.freedesktop.login1")
        .serve_at(
            "/org/freedesktop/login1",
            MockLogindManager {
                state: Arc::clone(&logind_state),
            },
        )
        .build()
        .await
        .expect("start mock logind");

    let system_conn = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("connect mock system bus");

    let (umbriel_tx, umbriel_rx) = async_channel::bounded(8);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let config = ServicesConfig {
        lock_command: "swaylock -f".to_owned(),
        ..ServicesConfig::default()
    };

    let handle = ServicesManager::spawn_with_connections(
        config,
        None,
        Some(system_conn),
        umbriel_tx,
        shutdown_rx,
    );

    // Enable Lid-Awake inhibitor first.
    handle
        .cmd_tx
        .send(ServiceCommand::ToggleLidAwake)
        .await
        .expect("send ToggleLidAwake");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Inhibitors(st) =
                handle.event_rx.recv().await.expect("event channel open")
                && st.lid_awake
            {
                break;
            }
        }
    })
    .await
    .expect("wait for lid_awake=true");

    // Request Suspend: mock rejects first 2 calls with org.freedesktop.login1.BlockedByInhibitorLock
    // (simulating systemd-logind v262 deferred FIFO hangup handling) and accepts the 3rd call.
    handle
        .cmd_tx
        .send(ServiceCommand::Session(SessionAction::Suspend))
        .await
        .expect("send Session(Suspend)");

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Inhibitors(st) =
                handle.event_rx.recv().await.expect("event channel open")
                && !st.lid_awake
            {
                break;
            }
        }
    })
    .await
    .expect("wait for lid_awake=false");

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if !logind_state
                .lock()
                .expect("lock logind state")
                .suspend_calls
                .is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Suspend must succeed on retry after transient BlockedByInhibitorLock");

    {
        let guard = logind_state.lock().expect("lock logind state");
        assert_eq!(guard.suspend_rejected_count, 2);
        assert_eq!(guard.suspend_calls, vec![(false, true)]);
    }

    // When Lid-Awake was NOT active, BlockedByInhibitorLock (from an unrelated app) must NOT retry.
    logind_state
        .lock()
        .expect("lock logind state")
        .reject_suspend_with_inhibitor_lock = 2;
    handle
        .cmd_tx
        .send(ServiceCommand::Session(SessionAction::Suspend))
        .await
        .expect("send second Session(Suspend)");
    handle
        .cmd_tx
        .send(ServiceCommand::Session(SessionAction::Lock))
        .await
        .expect("send sentinel Lock");
    let sentinel = tokio::time::timeout(Duration::from_secs(2), umbriel_rx.recv())
        .await
        .expect("receive sentinel Lock")
        .expect("umbriel channel open");
    assert_eq!(
        sentinel,
        UmbrielAction::Spawn {
            command: "swaylock -f".to_owned(),
        }
    );

    {
        let guard = logind_state.lock().expect("lock logind state");
        assert_eq!(
            guard.suspend_rejected_count, 3,
            "Suspend without prior Lid-Awake release must not retry BlockedByInhibitorLock"
        );
        assert_eq!(guard.suspend_calls.len(), 1);
    }

    shutdown_tx.send(true).expect("signal shutdown");
    tokio::time::timeout(Duration::from_secs(1), handle.join())
        .await
        .expect("ServicesManager shut down cleanly");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_services_manager_spawn_compiles_send_tasks_and_shuts_down_cleanly() {
    // Exercise the public ServicesManager::spawn entry point inside a multi-threaded Tokio
    // runtime so all spawned service tasks are proven Send + 'static without touching the
    // host desktop's live session bus (shutdown is pre-signaled).
    let (umbriel_tx, _umbriel_rx) = async_channel::bounded(4);
    let (_shutdown_tx, shutdown_rx) = watch::channel(true);
    let handle = ServicesManager::spawn(ServicesConfig::default(), umbriel_tx, shutdown_rx);
    // The pre-signalled shutdown may already have dropped every receiver.
    handle.metrics_active_tx.send_replace(false);
    assert!(!*handle.metrics_active_tx.borrow());
    tokio::time::timeout(Duration::from_millis(500), handle.join())
        .await
        .expect("ServicesManager::spawn must shut down cleanly");
}

#[test]
#[should_panic(expected = "Tokio runtime")]
fn test_services_manager_spawn_panics_outside_tokio_runtime() {
    let (umbriel_tx, _umbriel_rx) = async_channel::bounded(4);
    let (_shutdown_tx, shutdown_rx) = watch::channel(true);
    let _ = ServicesManager::spawn(ServicesConfig::default(), umbriel_tx, shutdown_rx);
}

// Keep unused-import-free sanity assertion on InhibitorState default.
#[test]
fn test_inhibitor_state_default_is_inactive() {
    assert_eq!(
        InhibitorState::default(),
        InhibitorState {
            caffeine_profile_only: false,
            caffeine_until: None,
            caffeine: false,
            lid_awake: false,
        }
    );
}
