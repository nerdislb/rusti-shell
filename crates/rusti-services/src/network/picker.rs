//! One-shot Wi-Fi selection. Only NetworkManager handles saved credentials.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use tokio::time::timeout;
use zbus::fdo::DBusProxy;
use zbus::{Connection, OwnedObjectPath as Path, OwnedVariant, Variant};

use super::{
    NM_ACCESS_POINT_INTERFACE, NM_INTERFACE, NM_PATH, NM_SERVICE, NM_WIRELESS_DEVICE_INTERFACE,
};
use crate::{
    connect_system_bus, variant_i64, variant_object_path, variant_object_path_vec, variant_str,
    variant_u8, variant_u32,
};

const CHANGED: &str = "Wi-Fi selection changed. Refresh and try again.";
const FAILED: &str = "Could not connect to Wi-Fi";
const WIFI: &str = "802-11-wireless";
const SECURITY: &str = "802-11-wireless-security";
const PROFILE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const UNAVAILABLE: &str = "Wi-Fi unavailable";
const TIMEOUT: &str = "Wi-Fi request timed out";
const PSK: u32 = 0x100;
const EAP: u32 = 0x200;
const SAE: u32 = 0x400;
const OWE: u32 = 0x800;
const SUITE_B: u32 = 0x2000;

type Properties = HashMap<String, OwnedVariant>;
type Settings<'a> = HashMap<&'static str, HashMap<&'static str, Variant<'a>>>;
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Security {
    Open,
    Psk,
    Sae,
    Transition,
    Enterprise,
    Owe,
    SuiteB,
    Other,
}

#[derive(Clone, Debug, PartialEq)]
struct Profile {
    path: Path,
    uuid: String,
    name: String,
    bssid: Option<Vec<u8>>,
    security: Security,
}

impl Profile {
    fn parse(path: Path, settings: HashMap<String, Properties>) -> Option<Self> {
        let conn = settings.get("connection")?;
        let wifi = settings.get(WIFI)?;
        if variant_str(conn, "type")? != WIFI
            || (wifi.contains_key("mode") && variant_str(wifi, "mode")? != "infrastructure")
        {
            return None;
        }
        let security = match settings.get(SECURITY) {
            None if !settings.contains_key("802-1x") && !wifi.contains_key("security") => {
                Security::Open
            }
            Some(sec) => match variant_str(sec, "key-mgmt")? {
                "wpa-psk" => Security::Psk,
                "sae" => Security::Sae,
                "owe" => Security::Owe,
                "wpa-eap-suite-b-192" if settings.contains_key("802-1x") => Security::SuiteB,
                "wpa-eap" if settings.contains_key("802-1x") => Security::Enterprise,
                _ => return None,
            },
            _ => return None,
        };
        Some(Self {
            path,
            uuid: variant_str(conn, "uuid")?.into(),
            name: ssid(wifi, "ssid")?,
            bssid: wifi
                .get("bssid")
                .map(|v| Vec::<u8>::try_from(v.clone()))
                .transpose()
                .ok()?,
            security,
        })
    }

    fn matches(&self, name: &str, security: Security, ap: &Properties) -> bool {
        self.name == name
            && (self.security == security
                || (security == Security::Transition
                    && matches!(self.security, Security::Psk | Security::Sae)))
            && self.bssid.as_ref().is_none_or(|bytes| {
                if bytes.len() != 6 {
                    return false;
                }
                let expected = bytes
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<Vec<_>>()
                    .join(":");
                variant_str(ap, "HwAddress").is_some_and(|s| s.eq_ignore_ascii_case(&expected))
            })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Network {
    pub name: String,
    pub strength: u8,
    pub active: bool,
    pub secured: bool,
    pub saved: bool,
    pub supported: bool,
    target: Box<Target>,
}

#[derive(Clone, Debug, PartialEq)]
struct Target {
    owner: String,
    device: Path,
    ap: Path,
    bssid: String,
    security: Security,
    profile: Option<(Path, String)>,
    current: Option<Path>,
    active_ap: Option<Path>,
}

pub enum Command {
    List,
    Scan,
    Connect {
        network: Network,
        password: Option<String>,
    },
    Disconnect(Network),
}

/// The deadline covers opening a fresh connection as well as the entire operation.
pub async fn run(command: Command) -> Result<Vec<Network>> {
    timeout(Duration::from_secs(10), async {
        let conn = connect_system_bus().await.map_err(|_| UNAVAILABLE)?;
        run_on(&conn, command).await
    })
    .await
    .map_err(|_| TIMEOUT)?
}

/// Explicit connection for private-bus integration tests.
#[doc(hidden)]
pub async fn run_on(conn: &Connection, command: Command) -> Result<Vec<Network>> {
    timeout(Duration::from_secs(8), async {
        let bus = DBusProxy::new(conn).await.map_err(|_| UNAVAILABLE)?;
        let owner = bus
            .get_name_owner(NM_SERVICE.try_into().map_err(|_| UNAVAILABLE)?)
            .await
            .map_err(|_| UNAVAILABLE)?
            .to_string();
        let nm = Manager { conn, owner };
        let scan = matches!(command, Command::Scan);
        match command {
            Command::List | Command::Scan => {}
            Command::Connect { network, password } => {
                let row = nm.verify(network).await?;
                nm.connect(row, password.as_deref()).await?;
                drop(password);
            }
            Command::Disconnect(network) => {
                if !network.active {
                    return Err(CHANGED);
                }
                let row = nm.verify(network).await?;
                let current = row
                    .target
                    .current
                    .filter(|p| p.as_str() != "/")
                    .ok_or(CHANGED)?;
                // A device-wide Disconnect could tear down a replacement link.
                nm.conn
                    .call_method(
                        Some(nm.owner.as_str()),
                        NM_PATH,
                        Some(NM_INTERFACE),
                        "DeactivateConnection",
                        &current,
                    )
                    .await
                    .map_err(|_| "Could not disconnect Wi-Fi")?;
            }
        }
        nm.list(scan).await
    })
    .await
    .map_err(|_| TIMEOUT)?
}

// Pin every call to the same daemon, including the method carrying a password.
struct Manager<'a> {
    conn: &'a Connection,
    owner: String,
}

impl Manager<'_> {
    async fn props(&self, path: &Path, interface: &str) -> Result<Properties> {
        self.conn
            .call_method(
                Some(self.owner.as_str()),
                path.as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &interface,
            )
            .await
            .map_err(|_| UNAVAILABLE)?
            .body()
            .deserialize()
            .map_err(|_| UNAVAILABLE)
    }

    async fn connect(&self, row: Network, password: Option<&str>) -> Result<()> {
        if row.active || !row.supported {
            return Err(CHANGED);
        }
        if let Some((profile, _)) = row.target.profile {
            if password.is_some() {
                return Err(CHANGED);
            }
            self.conn
                .call_method(
                    Some(self.owner.as_str()),
                    NM_PATH,
                    Some(NM_INTERFACE),
                    "ActivateConnection",
                    &(profile, row.target.device, row.target.ap),
                )
                .await
                .map_err(|_| FAILED)?;
        } else {
            let settings = new_settings(&row, password)?;
            self.conn
                .call_method(
                    Some(self.owner.as_str()),
                    NM_PATH,
                    Some(NM_INTERFACE),
                    "AddAndActivateConnection",
                    &(settings, row.target.device, row.target.ap),
                )
                .await
                .map_err(|_| FAILED)?;
        }
        Ok(())
    }

    // AvailableConnections is already filtered by NetworkManager for this device.
    // GetSettings omits secrets; never request GetSecrets or copy a saved profile.
    async fn profiles(&self, props: &Properties) -> Vec<Profile> {
        let mut profiles = Vec::new();
        for path in variant_object_path_vec(props, "AvailableConnections")
            .into_iter()
            .take(64)
        {
            if let Ok(msg) = self
                .conn
                .call_method(
                    Some(self.owner.as_str()),
                    path.as_str(),
                    Some(PROFILE),
                    "GetSettings",
                    &(),
                )
                .await
                && let Ok(settings) = msg.body().deserialize()
                && let Some(profile) = Profile::parse(path, settings)
            {
                profiles.push(profile);
            }
        }
        profiles
    }

    async fn row(
        &self,
        device: &Path,
        ap: &Path,
        current: Option<Path>,
        active_ap: Option<&Path>,
        profiles: &[Profile],
    ) -> Option<Network> {
        let props = self.props(ap, NM_ACCESS_POINT_INTERFACE).await.ok()?;
        let name = ssid(&props, "Ssid")?;
        let security = security(&props)?;
        let profile = profiles.iter().find(|p| p.matches(&name, security, &props));
        Some(Network {
            name,
            strength: variant_u8(&props, "Strength").unwrap_or_default().min(100),
            active: active_ap == Some(ap),
            secured: security != Security::Open,
            saved: profile.is_some(),
            supported: profile.is_some()
                || matches!(
                    security,
                    Security::Open | Security::Psk | Security::Sae | Security::Transition
                ),
            target: Box::new(Target {
                owner: self.owner.clone(),
                device: device.clone(),
                ap: ap.clone(),
                bssid: variant_str(&props, "HwAddress")?.into(),
                security,
                profile: profile.map(|p| (p.path.clone(), p.uuid.clone())),
                current,
                active_ap: active_ap.cloned(),
            }),
        })
    }

    // Rebuild the selected row, including its private identity and current link.
    // Never trust a stale profile, a recycled path, or caller-edited public fields.
    async fn verify(&self, mut selected: Network) -> Result<Network> {
        if selected.target.owner != self.owner {
            return Err(CHANGED);
        }
        let props = self.props(&selected.target.device, DEVICE).await?;
        if variant_u32(&props, "DeviceType") != Some(2) {
            return Err(CHANGED);
        }
        let profiles = self.profiles(&props).await;
        let wifi = self
            .props(&selected.target.device, NM_WIRELESS_DEVICE_INTERFACE)
            .await?;
        let active = variant_object_path(&wifi, "ActiveAccessPoint").filter(|p| p.as_str() != "/");
        if active.as_ref() != Some(&selected.target.ap)
            && !variant_object_path_vec(&wifi, "AccessPoints").contains(&selected.target.ap)
        {
            return Err(CHANGED);
        }
        let row = self
            .row(
                &selected.target.device,
                &selected.target.ap,
                variant_object_path(&props, "ActiveConnection"),
                active.as_ref(),
                &profiles,
            )
            .await
            .ok_or(CHANGED)?;
        selected.strength = row.strength;
        let latest = self.props(&selected.target.device, DEVICE).await?;
        if selected != row
            || row.target.current.is_none()
            || variant_object_path(&latest, "ActiveConnection") != row.target.current
        {
            return Err(CHANGED);
        }
        Ok(row)
    }

    // RequestScan only acknowledges the request. Give LastScan a bounded
    // opportunity to advance before returning the latest available snapshot.
    async fn scan(&self, device: &Path, mut wifi: Properties) -> Result<Properties> {
        let before = variant_i64(&wifi, "LastScan");
        self.conn
            .call_method(
                Some(self.owner.as_str()),
                device.as_str(),
                Some(NM_WIRELESS_DEVICE_INTERFACE),
                "RequestScan",
                &Properties::new(),
            )
            .await
            .map_err(|_| "Could not scan for Wi-Fi networks")?;
        for _ in 0..15 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            wifi = self.props(device, NM_WIRELESS_DEVICE_INTERFACE).await?;
            if before.is_none() || variant_i64(&wifi, "LastScan") != before {
                break;
            }
        }
        Ok(wifi)
    }

    async fn list(&self, scan: bool) -> Result<Vec<Network>> {
        let devices: Vec<Path> = self
            .conn
            .call_method(
                Some(self.owner.as_str()),
                NM_PATH,
                Some(NM_INTERFACE),
                "GetDevices",
                &(),
            )
            .await
            .map_err(|_| UNAVAILABLE)?
            .body()
            .deserialize()
            .map_err(|_| UNAVAILABLE)?;
        let mut rows = Vec::new();
        for device in devices.into_iter().take(32) {
            let Ok(props) = self.props(&device, DEVICE).await else {
                continue;
            };
            if variant_u32(&props, "DeviceType") != Some(2) {
                continue;
            }
            let wifi = self.props(&device, NM_WIRELESS_DEVICE_INTERFACE).await?;
            let (wifi, props) = if scan {
                let refreshed = self.scan(&device, wifi).await?;
                // The scan can make a previously absent profile available.
                (refreshed, self.props(&device, DEVICE).await?)
            } else {
                (wifi, props)
            };
            let profiles = self.profiles(&props).await;
            let current = variant_object_path(&props, "ActiveConnection");
            let active =
                variant_object_path(&wifi, "ActiveAccessPoint").filter(|p| p.as_str() != "/");
            let mut aps = variant_object_path_vec(&wifi, "AccessPoints");
            aps.retain(|p| Some(p) != active.as_ref());
            for ap in active.iter().chain(&aps).take(128) {
                if let Some(row) = self
                    .row(&device, ap, current.clone(), active.as_ref(), &profiles)
                    .await
                {
                    rows.push(row);
                }
            }
        }
        rows.sort_by_key(|row| Reverse((row.active, row.saved, row.strength)));
        let mut seen = HashSet::new();
        rows.retain(|row| seen.insert((row.name.clone(), row.target.security)));
        rows.truncate(32);
        Ok(rows)
    }
}

// Never use a lossy or trimmed label as the identity of a different network.
fn ssid(props: &Properties, key: &str) -> Option<String> {
    let bytes = Vec::<u8>::try_from(props.get(key)?.clone()).ok()?;
    if !(1..=32).contains(&bytes.len()) {
        return None;
    }
    let name = String::from_utf8(bytes).ok()?;
    if name.trim() != name || name.chars().any(|c| c.is_control() || matches!(c,
        '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')) {
        return None;
    }
    Some(name)
}

fn security(props: &Properties) -> Option<Security> {
    // Infrastructure only.
    if variant_u32(props, "Mode")? != 2 {
        return None;
    }
    let flags = variant_u32(props, "Flags")?;
    // Low 8 bits advertise ciphers, not the key management scheme.
    let keys = variant_u32(props, "WpaFlags")? | variant_u32(props, "RsnFlags")?;
    Some(match keys & !0xff {
        0 if keys == 0 && flags & 1 == 0 => Security::Open,
        PSK => Security::Psk,
        SAE => Security::Sae,
        k if k == (PSK | SAE) => Security::Transition,
        EAP => Security::Enterprise,
        OWE => Security::Owe,
        SUITE_B => Security::SuiteB,
        _ => Security::Other,
    })
}

// Borrow the password only for this method payload. NM completes the profile
// and controls its storage; no credentials are part of the returned snapshot.
fn new_settings<'a>(row: &Network, password: Option<&'a str>) -> Result<Settings<'a>> {
    let mut settings = HashMap::from([
        ("connection", HashMap::from([("type", Variant::from(WIFI))])),
        (
            WIFI,
            HashMap::from([
                ("ssid", Variant::from(row.name.as_bytes().to_vec())),
                ("mode", Variant::from("infrastructure")),
            ]),
        ),
    ]);
    if row.target.security == Security::Open && password.is_none() {
        return Ok(settings);
    }
    let invalid = "Invalid Wi-Fi password";
    let password = password.filter(|s| !s.contains('\0')).ok_or(invalid)?;
    let key = match row.target.security {
        Security::Psk | Security::Transition
            if (8..=63).contains(&password.len())
                || (password.len() == 64 && password.bytes().all(|b| b.is_ascii_hexdigit())) =>
        {
            "wpa-psk"
        }
        Security::Sae if (1..=63).contains(&password.len()) => "sae",
        _ => return Err(invalid),
    };
    settings.insert(
        SECURITY,
        HashMap::from([
            ("key-mgmt", Variant::from(key)),
            ("psk", Variant::from(password)),
        ]),
    );
    Ok(settings)
}
