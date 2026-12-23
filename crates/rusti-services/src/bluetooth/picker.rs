//! One-shot BlueZ operations for the Bluetooth picker.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use tokio::time::timeout;
use zbus::fdo::{DBusProxy, ObjectManagerProxy};
use zbus::message::Header;
use zbus::names::BusName;
use zbus::{Connection, OwnedObjectPath};

use super::{
    BLUEZ_ADAPTER_INTERFACE, BLUEZ_DEVICE_INTERFACE, BLUEZ_ROOT_PATH, BLUEZ_SERVICE,
    select_primary_adapter_path,
};
use crate::{DBUS_METHOD_TIMEOUT, variant_bool, variant_object_path, variant_str, variant_u8};

const UNAVAILABLE: &str = "Bluetooth is unavailable.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    List,
    Scan,
    Connect(String),
    Disconnect(String),
    /// Only after the user confirms this exact target.
    Pair(String),
    /// Only after the user confirms removal of this exact target.
    Forget(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub path: String,
    pub name: String,
    pub paired: bool,
    pub connected: bool,
    pub battery: Option<u8>,
}

/// Use a fresh bus identity so dropping the task releases any BlueZ session.
pub async fn run(command: Command) -> Result<Vec<Device>, &'static str> {
    let conn = bounded(DBUS_METHOD_TIMEOUT, Connection::system(), UNAVAILABLE).await?;
    run_with_connection(conn, command).await
}

/// The injected connection must be dedicated to this call, with no surviving clones.
#[doc(hidden)]
pub async fn run_with_connection(
    conn: Connection,
    command: Command,
) -> Result<Vec<Device>, &'static str> {
    // Pin the snapshot and every subsequent operation to the same BlueZ process.
    let owner = bounded(
        DBUS_METHOD_TIMEOUT,
        async {
            let dbus = DBusProxy::new(&conn).await?;
            let name = BusName::try_from(BLUEZ_SERVICE)?;
            dbus.get_name_owner(name).await.map_err(zbus::Error::from)
        },
        UNAVAILABLE,
    )
    .await?;
    let owner = owner.as_str();
    let (adapter, devices) = snapshot(&conn, owner).await?;
    let target = |path: &str| {
        devices
            .iter()
            .find(|d| d.path == path)
            .ok_or("Bluetooth device is no longer available.")
    };
    match &command {
        Command::List => return Ok(devices),
        Command::Connect(path) | Command::Disconnect(path) => {
            let device = target(path)?;
            let (method, error) = if matches!(command, Command::Connect(_)) {
                if !device.paired {
                    return Err("Pair this device before connecting.");
                }
                ("Connect", "Could not connect to the Bluetooth device.")
            } else {
                ("Disconnect", "Could not disconnect the Bluetooth device.")
            };
            bounded(
                Duration::from_secs(30),
                conn.call_method(
                    Some(owner),
                    path.as_str(),
                    Some(BLUEZ_DEVICE_INTERFACE),
                    method,
                    &(),
                ),
                error,
            )
            .await?;
        }
        Command::Forget(path) => {
            let device = target(path)?;
            if !device.paired {
                return Err("This device is not paired.");
            }
            let path = zbus::ObjectPath::try_from(device.path.as_str()).map_err(|_| UNAVAILABLE)?;
            bounded(
                DBUS_METHOD_TIMEOUT,
                conn.call_method(
                    Some(owner),
                    adapter.as_str(),
                    Some(BLUEZ_ADAPTER_INTERFACE),
                    "RemoveDevice",
                    &path,
                ),
                "Could not forget the Bluetooth device.",
            )
            .await?;
        }
        Command::Pair(path) => {
            if target(path)?.paired {
                return Err("This device is already paired.");
            }
            pair(&conn, owner, path).await?;
        }
        Command::Scan => {
            let discovery = |method| {
                conn.call_method(
                    Some(owner),
                    adapter.as_str(),
                    Some(BLUEZ_ADAPTER_INTERFACE),
                    method,
                    &(),
                )
            };
            // Discovery is shared; only stop after BlueZ grants our own lease.
            bounded(
                DBUS_METHOD_TIMEOUT,
                discovery("StartDiscovery"),
                "Could not scan for Bluetooth devices.",
            )
            .await?;
            tokio::time::sleep(Duration::from_secs(6)).await;
            bounded(
                DBUS_METHOD_TIMEOUT,
                discovery("StopDiscovery"),
                "Could not stop Bluetooth discovery.",
            )
            .await?;
        }
    }
    Ok(snapshot(&conn, owner).await?.1)
}

async fn bounded<T>(
    duration: Duration,
    call: impl Future<Output = zbus::Result<T>>,
    error: &'static str,
) -> Result<T, &'static str> {
    timeout(duration, call)
        .await
        .map_err(|_| "Bluetooth request timed out.")?
        .map_err(|_| error)
}

fn label(text: &str) -> Option<String> {
    super::sanitize_device_name(text)
}

async fn snapshot(
    conn: &Connection,
    owner: &str,
) -> Result<(OwnedObjectPath, Vec<Device>), &'static str> {
    let objects = bounded(
        DBUS_METHOD_TIMEOUT,
        async {
            let manager = ObjectManagerProxy::builder(conn)
                .destination(owner)
                .path(BLUEZ_ROOT_PATH)
                .build()
                .await?;
            manager
                .get_managed_objects()
                .await
                .map_err(zbus::Error::from)
        },
        UNAVAILABLE,
    )
    .await?;
    let adapter = select_primary_adapter_path(&objects).ok_or("No Bluetooth adapter found.")?;
    let mut devices = Vec::new();
    for (path, interfaces) in objects {
        if path.as_str().rsplit_once('/').map(|(parent, _)| parent) != Some(adapter.as_str()) {
            continue;
        }
        let props = |iface: &str| {
            interfaces
                .iter()
                .find(|(k, _)| k.as_str() == iface)
                .map(|(_, v)| v)
        };
        let Some(device) = props(BLUEZ_DEVICE_INTERFACE) else {
            continue;
        };
        if device.contains_key("Adapter")
            && variant_object_path(device, "Adapter").as_ref() != Some(&adapter)
        {
            continue;
        }
        let name = ["Alias", "Name", "Address"]
            .into_iter()
            .find_map(|key| label(variant_str(device, key)?))
            .unwrap_or_else(|| "Unknown device".to_owned());
        devices.push(Device {
            path: path.to_string(),
            name,
            paired: variant_bool(device, "Paired").unwrap_or(false),
            connected: variant_bool(device, "Connected").unwrap_or(false),
            battery: props("org.bluez.Battery1")
                .and_then(|b| variant_u8(b, "Percentage"))
                .filter(|p| *p <= 100),
        });
    }
    devices.sort_by(|a, b| (&a.name, &a.path).cmp(&(&b.name, &b.path)));
    Ok((adapter, devices))
}

const AGENT_PATH: &str = "/org/rusti/BluetoothAgent";
const PAIR_ERROR: &str = "Could not pair. Only devices without a PIN or passkey are supported.";

async fn pair(conn: &Connection, owner: &str, path: &str) -> Result<(), &'static str> {
    // Register for this connection only. Never request default-agent status or set Trusted.
    let armed = Arc::new(AtomicBool::new(false));
    let agent = PairAgent {
        owner: owner.to_owned(),
        target: path.to_owned(),
        armed: Arc::downgrade(&armed),
    };
    let object = zbus::ObjectPath::try_from(AGENT_PATH).map_err(|_| PAIR_ERROR)?;
    let manager = bounded(
        DBUS_METHOD_TIMEOUT,
        async {
            if conn.object_server().at(AGENT_PATH, agent).await?.is_some() {
                return Err(zbus::Error::Failure("Agent path already in use".into()));
            }
            let manager = zbus::Proxy::new(
                conn,
                owner,
                super::BLUEZ_PATH_NAMESPACE,
                "org.bluez.AgentManager1",
            )
            .await?;
            manager
                .call::<_, _, ()>("RegisterAgent", &(&object, "NoInputNoOutput"))
                .await?;
            Ok(manager)
        },
        PAIR_ERROR,
    )
    .await?;

    armed.store(true, Ordering::Relaxed);
    let result = bounded(
        Duration::from_secs(60),
        conn.call_method(Some(owner), path, Some(BLUEZ_DEVICE_INTERFACE), "Pair", &()),
        PAIR_ERROR,
    )
    .await;
    drop(armed);
    // Dropping the dedicated connection also unregisters the agent on task abort.
    let _ = bounded(
        DBUS_METHOD_TIMEOUT,
        manager.call::<_, _, ()>("UnregisterAgent", &object),
        PAIR_ERROR,
    )
    .await;
    result.map(|_| ())
}

struct PairAgent {
    owner: String,
    target: String,
    armed: Weak<AtomicBool>,
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
enum AgentError {
    Rejected,
}

#[zbus::interface(name = "org.bluez.Agent1")]
impl PairAgent {
    fn request_authorization(
        &self,
        device: OwnedObjectPath,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<(), AgentError> {
        if header.sender().is_some_and(|s| s.as_str() == self.owner)
            && device.as_str() == self.target
            && self
                .armed
                .upgrade()
                .is_some_and(|armed| armed.swap(false, Ordering::Relaxed))
        {
            Ok(())
        } else {
            Err(AgentError::Rejected)
        }
    }

    fn request_confirmation(
        &self,
        _device: OwnedObjectPath,
        _passkey: u32,
    ) -> Result<(), AgentError> {
        Err(AgentError::Rejected)
    }

    fn request_pin_code(&self, _device: OwnedObjectPath) -> Result<String, AgentError> {
        Err(AgentError::Rejected)
    }

    fn display_pin_code(&self, _device: OwnedObjectPath, _pin: &str) -> Result<(), AgentError> {
        Err(AgentError::Rejected)
    }

    fn request_passkey(&self, _device: OwnedObjectPath) -> Result<u32, AgentError> {
        Err(AgentError::Rejected)
    }

    fn display_passkey(
        &self,
        _device: OwnedObjectPath,
        _passkey: u32,
        _entered: u16,
    ) -> Result<(), AgentError> {
        Err(AgentError::Rejected)
    }

    fn authorize_service(&self, _device: OwnedObjectPath, _uuid: &str) -> Result<(), AgentError> {
        Err(AgentError::Rejected)
    }

    fn cancel(&self, #[zbus(header)] header: Header<'_>) {
        if header.sender().is_some_and(|s| s.as_str() == self.owner)
            && let Some(armed) = self.armed.upgrade()
        {
            armed.store(false, Ordering::Relaxed);
        }
    }

    fn release(&self, #[zbus(header)] header: Header<'_>) {
        self.cancel(header);
    }
}
