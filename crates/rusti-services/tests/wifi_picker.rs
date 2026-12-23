use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};

use rusti_services::network::picker::{Command, run_on};
use zbus::{Connection, OwnedObjectPath as Path, OwnedVariant, Variant};

const ROOT: &str = "/org/freedesktop/NetworkManager";
const SERVICE: &str = "org.freedesktop.NetworkManager";

fn path(s: &str) -> Path {
    s.try_into().expect("test object path")
}

struct Bus(Child, tempfile::TempDir);
impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Default)]
struct State {
    aps: Vec<Path>,
    scans: i64,
    ready: Option<std::time::Instant>,
    profiles: Vec<Path>,
    activated: Vec<(Path, Path, Path)>,
    added: Vec<(Path, Path, String, bool)>,
    reject: bool,
    active: Option<Path>,
    replacement: bool,
    deactivated: Vec<Path>,
}
type Shared = Arc<Mutex<State>>;

struct Manager(Shared);
#[zbus::interface(name = "org.freedesktop.NetworkManager")]
impl Manager {
    fn add_and_activate_connection(
        &self,
        settings: Settings,
        device: Path,
        ap: Path,
    ) -> zbus::fdo::Result<(Path, Path)> {
        let mut state = self.0.lock().expect("state");
        let valid = match settings.get("802-11-wireless-security") {
            None => true,
            Some(sec) => {
                sec.get("psk").and_then(|v| <&str>::try_from(v).ok()) == Some("synthetic-secret")
            }
        };
        let key = settings
            .get("802-11-wireless-security")
            .map(|sec| <&str>::try_from(&sec["key-mgmt"]).expect("key"))
            .unwrap_or("open");
        let ssid = Vec::<u8>::try_from(settings["802-11-wireless"]["ssid"].clone()).expect("bytes");
        state
            .added
            .push((device, ap, key.to_string(), valid && ssid == key.as_bytes()));
        if state.reject {
            return Err(zbus::fdo::Error::Failed("synthetic-secret".into()));
        }
        Ok((path("/NewProfile"), path("/NewActive")))
    }
    fn deactivate_connection(&self, active: Path) {
        self.0.lock().expect("state").deactivated.push(active);
    }
    fn activate_connection(&self, connection: Path, device: Path, specific: Path) -> Path {
        self.0
            .lock()
            .expect("state")
            .activated
            .push((connection, device, specific));
        path("/NewActive")
    }
    fn get_devices(&self) -> Vec<Path> {
        vec![path("/Wifi")]
    }
}
struct Device(Shared);
#[zbus::interface(name = "org.freedesktop.NetworkManager.Device")]
impl Device {
    #[zbus(property)]
    fn device_type(&self) -> u32 {
        2
    }
    #[zbus(property)]
    fn available_connections(&self) -> Vec<Path> {
        self.0.lock().expect("state").profiles.clone()
    }
    #[zbus(property)]
    fn active_connection(&self) -> Path {
        if self.0.lock().expect("state").replacement {
            path("/Replacement")
        } else {
            path("/Current")
        }
    }
}
struct Wireless(Shared);
#[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
impl Wireless {
    fn request_scan(&self, options: HashMap<String, OwnedVariant>) {
        assert!(options.is_empty());
        let mut state = self.0.lock().expect("state");
        state.scans += 1;
        state.profiles.push(path("/AfterScan"));
        state.ready = Some(std::time::Instant::now() + std::time::Duration::from_millis(60));
    }
    #[zbus(property)]
    fn last_scan(&self) -> i64 {
        let state = self.0.lock().expect("state");
        if state.ready.is_some_and(|t| t <= std::time::Instant::now()) {
            state.scans
        } else {
            0
        }
    }
    #[zbus(property)]
    fn access_points(&self) -> Vec<Path> {
        let state = self.0.lock().expect("state");
        if state.ready.is_some_and(|t| t > std::time::Instant::now()) {
            Vec::new()
        } else {
            state.aps.clone()
        }
    }
    #[zbus(property)]
    fn active_access_point(&self) -> Path {
        self.0
            .lock()
            .expect("state")
            .active
            .clone()
            .unwrap_or_else(|| path("/"))
    }
}
struct Ap(Vec<u8>, u8, u32, usize);
#[zbus::interface(name = "org.freedesktop.NetworkManager.AccessPoint")]
impl Ap {
    #[zbus(property)]
    fn ssid(&self) -> Vec<u8> {
        self.0.clone()
    }
    #[zbus(property)]
    fn strength(&self) -> u8 {
        self.1
    }
    #[zbus(property)]
    fn flags(&self) -> u32 {
        u32::from(self.2 != 0)
    }
    #[zbus(property)]
    fn rsn_flags(&self) -> u32 {
        self.2
    }
    #[zbus(property)]
    fn wpa_flags(&self) -> u32 {
        0
    }
    #[zbus(property)]
    fn mode(&self) -> u32 {
        2
    }
    #[zbus(property)]
    fn hw_address(&self) -> String {
        format!("02:00:00:00:00:{:02x}", self.3)
    }
}

struct Fixture {
    _bus: Bus,
    server: Connection,
    client: Connection,
    state: Shared,
}
impl Fixture {
    async fn start() -> Self {
        let dir = tempfile::tempdir().expect("bus directory");
        let config = dir.path().join("bus.conf");
        std::fs::write(
            &config,
            format!(
                r#"<busconfig><type>session</type>
            <listen>unix:path={}/bus</listen><auth>EXTERNAL</auth>
            <policy context="default"><allow send_destination="*"/>
            <allow receive_sender="*"/><allow own="*"/></policy></busconfig>"#,
                dir.path().display()
            ),
        )
        .expect("bus config");
        let child = std::process::Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("private bus");
        let mut bus = Bus(child, dir);
        let mut addr = String::new();
        BufReader::new(bus.0.stdout.take().expect("stdout"))
            .read_line(&mut addr)
            .expect("address");
        assert!(addr.starts_with(&format!("unix:path={}/bus,", bus.1.path().display())));
        let state = Shared::default();
        let server = zbus::connection::Builder::address(addr.trim())
            .serve_at(ROOT, Manager(state.clone()))
            .serve_at("/Wifi", Device(state.clone()))
            .serve_at("/Wifi", Wireless(state.clone()))
            .build()
            .await
            .expect("manager");
        server
            .request_name_with_flags(SERVICE, zbus::fdo::RequestNameFlags::DO_NOT_QUEUE)
            .await
            .expect("own name");
        let client = zbus::connection::Builder::address(addr.trim())
            .build()
            .await
            .expect("client");
        Self {
            _bus: bus,
            server,
            client,
            state,
        }
    }

    async fn ap(&self, name: &[u8], strength: u8, rsn: u32) -> Path {
        let id = self.state.lock().expect("state").aps.len();
        let ap = path(&format!("/Ap{id}"));
        self.server
            .object_server()
            .at(ap.as_str(), Ap(name.into(), strength, rsn, id))
            .await
            .expect("add AP");
        self.state.lock().expect("state").aps.push(ap.clone());
        ap
    }
}

#[tokio::test]
async fn list_keeps_active_and_strongest_per_security_without_normalizing_unsafe_names() {
    let f = Fixture::start().await;
    let active = f.ap(b"Local", 7, 0x100).await;
    f.state.lock().expect("state").active = Some(active);
    f.ap(b"Local", 99, 0x100).await;
    f.ap(b"Local", 255, 0).await;
    f.ap(b"Office", 20, 0x200).await;
    f.ap(b"Office", 80, 0x200).await;
    for ssid in [
        &b""[..],
        b"bad\nname",
        b"abc\x00",
        b"\xff",
        "ab\u{202e}cd".as_bytes(),
        &[b'x'; 33],
    ] {
        f.ap(ssid, 100, 0).await;
    }
    let rows = run_on(&f.client, Command::List).await.expect("list");
    assert_eq!(rows.len(), 3);
    assert_eq!((&*rows[0].name, rows[0].strength), ("Local", 7));
    assert!(rows[0].active && rows[0].secured && rows[0].supported);
    assert_eq!((&*rows[1].name, rows[1].strength), ("Local", 100));
    assert!(!rows[1].active && !rows[1].secured && !rows[1].saved);
    assert_eq!((&*rows[2].name, rows[2].strength), ("Office", 80));
    assert!(rows[2].secured && !rows[2].supported);
}

type Settings = HashMap<String, HashMap<String, OwnedVariant>>;
struct Profile(&'static str, &'static str, Option<Vec<u8>>);
#[zbus::interface(name = "org.freedesktop.NetworkManager.Settings.Connection")]
impl Profile {
    fn get_settings(&self) -> Settings {
        let mut wifi = HashMap::from([(
            "ssid".into(),
            Variant::from(self.0.as_bytes().to_vec())
                .try_into()
                .expect("ssid"),
        )]);
        if let Some(bssid) = &self.2 {
            wifi.insert(
                "bssid".into(),
                Variant::from(bssid.clone()).try_into().expect("bssid"),
            );
        }
        let text = |s: &'static str| OwnedVariant::from(zbus::Str::from(s));
        HashMap::from([
            (
                "connection".into(),
                HashMap::from([
                    ("type".into(), text("802-11-wireless")),
                    ("uuid".into(), text("test-uuid")),
                ]),
            ),
            ("802-11-wireless".into(), wifi),
            (
                "802-11-wireless-security".into(),
                HashMap::from([("key-mgmt".into(), text(self.1))]),
            ),
            ("802-1x".into(), HashMap::new()),
        ])
    }
}

#[tokio::test]
async fn activates_only_device_compatible_saved_profile_matching_security_and_ap() {
    let f = Fixture::start().await;
    f.ap(b"Office", 90, 0).await;
    let target = f.ap(b"Office", 60, 0x200).await;
    for (id, profile) in [
        ("/WrongKey", Profile("Office", "wpa-psk", None)),
        (
            "/WrongAP",
            Profile("Office", "wpa-eap", Some(vec![2, 0, 0, 0, 0, 2])),
        ),
        ("/WrongSSID", Profile("Other", "wpa-eap", None)),
        (
            "/Work",
            Profile("Office", "wpa-eap", Some(vec![2, 0, 0, 0, 0, 1])),
        ),
    ] {
        f.server
            .object_server()
            .at(id, profile)
            .await
            .expect("profile");
        f.state.lock().expect("state").profiles.push(path(id));
    }
    let rows = run_on(&f.client, Command::List).await.expect("list");
    assert!(!rows.iter().find(|r| !r.secured).expect("open").saved);
    let network = rows.into_iter().find(|r| r.secured).expect("enterprise");
    assert!(network.supported && network.saved);
    run_on(
        &f.client,
        Command::Connect {
            network: network.clone(),
            password: None,
        },
    )
    .await
    .expect("activate");
    f.state.lock().expect("state").profiles.pop();
    assert!(
        run_on(
            &f.client,
            Command::Connect {
                network,
                password: None
            }
        )
        .await
        .is_err()
    );
    assert_eq!(
        f.state.lock().expect("state").activated,
        [(path("/Work"), path("/Wifi"), target)]
    );
}

#[tokio::test]
async fn new_profiles_send_exact_ssid_and_only_valid_personal_credentials_to_nm() {
    let f = Fixture::start().await;
    for (name, flags) in [
        ("open", 0),
        ("wpa-psk", 0x100),
        ("sae", 0x400),
        ("enterprise", 0x200),
    ] {
        let target = f.ap(name.as_bytes(), 50, flags).await;
        let rows = run_on(&f.client, Command::List).await.expect("list");
        let network = rows.into_iter().find(|r| r.name == name).expect("new");
        let connect = |pw: Option<&str>| Command::Connect {
            network: network.clone(),
            password: pw.map(String::from),
        };
        if flags != 0 {
            assert!(run_on(&f.client, connect(None)).await.is_err());
            assert!(
                run_on(&f.client, connect(Some("bad\0password")))
                    .await
                    .is_err()
            );
        } else {
            assert!(
                run_on(&f.client, connect(Some("synthetic-secret")))
                    .await
                    .is_err()
            );
        }
        if flags == 0x100 {
            assert!(run_on(&f.client, connect(Some("short"))).await.is_err());
        }
        assert!(f.state.lock().expect("state").added.is_empty());
        let password = (flags != 0).then_some("synthetic-secret");
        let result = run_on(&f.client, connect(password)).await;
        if flags == 0x200 {
            assert!(result.is_err());
            assert!(f.state.lock().expect("state").added.is_empty());
            continue;
        }
        result.expect("new activation");
        assert_eq!(
            std::mem::take(&mut f.state.lock().expect("state").added),
            [(path("/Wifi"), target, name.into(), true)]
        );
        f.state.lock().expect("state").reject = true;
        let err = run_on(&f.client, connect(password))
            .await
            .expect_err("rejected");
        assert!(!err.contains("synthetic-secret"));
        let mut state = f.state.lock().expect("state");
        state.reject = false;
        state.added.clear();
    }
}

#[tokio::test]
async fn only_deactivates_the_same_live_link_and_never_switches_after_replacement() {
    let f = Fixture::start().await;
    let original = f.ap(b"Current", 30, 0).await;
    let other = f.ap(b"open", 60, 0).await;
    f.state.lock().expect("state").active = Some(original.clone());
    let rows = run_on(&f.client, Command::List).await.expect("list");
    let disconnect = || Command::Disconnect(rows[0].clone());
    assert!(
        run_on(&f.client, Command::Disconnect(rows[1].clone()))
            .await
            .is_err()
    );
    f.state.lock().expect("state").active = Some(other);
    assert!(run_on(&f.client, disconnect()).await.is_err());
    let roaming = f.ap(b"Roamed", 20, 0).await;
    f.state.lock().expect("state").active = Some(roaming);
    assert!(
        run_on(
            &f.client,
            Command::Connect {
                network: rows[1].clone(),
                password: None
            }
        )
        .await
        .is_err()
    );
    f.state.lock().expect("state").active = Some(original);
    f.state.lock().expect("state").replacement = true;
    assert!(run_on(&f.client, disconnect()).await.is_err());
    assert!(
        run_on(
            &f.client,
            Command::Connect {
                network: rows[1].clone(),
                password: None
            }
        )
        .await
        .is_err()
    );
    assert!(f.state.lock().expect("state").added.is_empty());
    f.state.lock().expect("state").replacement = false;
    run_on(&f.client, disconnect()).await.expect("disconnect");
    assert_eq!(
        f.state.lock().expect("state").deactivated,
        [path("/Current")]
    );
}

#[tokio::test]
async fn only_scan_requests_refresh_and_waits_for_new_results() {
    let f = Fixture::start().await;
    f.server
        .object_server()
        .at("/AfterScan", Profile("AP35", "wpa-psk", None))
        .await
        .expect("newly available profile");
    for i in 1..=35 {
        f.ap(format!("AP{i}").as_bytes(), i, 0x100).await;
    }
    let list = run_on(&f.client, Command::List).await.expect("list");
    assert_eq!(list.len(), 32);
    assert_eq!(list[0].strength, 35);
    assert_eq!(f.state.lock().expect("state").scans, 0);
    let scan = run_on(&f.client, Command::Scan).await.expect("rescan");
    assert_eq!(f.state.lock().expect("state").scans, 1);
    assert_eq!(scan.len(), list.len());
    assert!(!list[0].saved && scan[0].saved);
}

#[tokio::test]
async fn stronger_lookalike_cannot_hide_a_bssid_pinned_saved_profile() {
    let f = Fixture::start().await;
    f.ap(b"Local", 99, 0x100).await;
    let target = f.ap(b"Local", 45, 0x100).await;
    f.server
        .object_server()
        .at(
            "/Local",
            Profile("Local", "wpa-psk", Some(vec![2, 0, 0, 0, 0, 1])),
        )
        .await
        .expect("profile");
    f.state.lock().expect("state").profiles.push(path("/Local"));
    let mut rows = run_on(&f.client, Command::List).await.expect("list");
    assert_eq!(rows.len(), 1);
    let network = rows.remove(0);
    assert!(network.saved);
    run_on(
        &f.client,
        Command::Connect {
            network,
            password: None,
        },
    )
    .await
    .expect("activate");
    assert_eq!(
        f.state.lock().expect("state").activated,
        [(path("/Local"), path("/Wifi"), target)]
    );
}

#[tokio::test]
async fn enhanced_open_and_suite_b_require_matching_saved_profiles_not_a_password() {
    let f = Fixture::start().await;
    for (name, flags, key, id) in [
        ("Enhanced", 0x800, "owe", "/Enhanced"),
        ("Campus", 0x2000, "wpa-eap-suite-b-192", "/Campus"),
    ] {
        f.ap(name.as_bytes(), 70, flags).await;
        let get = |rows: Vec<rusti_services::network::picker::Network>| {
            rows.into_iter().find(|r| r.name == name).expect("AP")
        };
        let row = get(run_on(&f.client, Command::List).await.expect("list"));
        assert!(row.secured && !row.supported && !row.saved);
        f.server
            .object_server()
            .at(id, Profile(name, key, None))
            .await
            .expect("profile");
        f.state.lock().expect("state").profiles.push(path(id));
        let row = get(run_on(&f.client, Command::List).await.expect("list"));
        assert!(row.secured && row.supported && row.saved);
    }
}
