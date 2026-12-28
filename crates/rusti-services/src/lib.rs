//! Async D-Bus and system service backends for `rusti`.

pub mod agents;
pub mod audio;
pub mod backlight;
pub mod bluetooth;
mod charge;
pub mod logind;
pub mod metrics;
pub mod mpris;
pub mod network;
pub mod notifications;
pub mod power;
pub mod power_profiles;
pub mod privacy;
pub mod tray;

use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use rusti_core::config::ServicesConfig;
use rusti_umbriel::UmbrielAction;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinSet;
use zbus::AsyncDrop;
use zbus::export::futures_core::stream::Stream;

/// Default per-call timeout applied to shared session and system D-Bus connections.
pub const DBUS_METHOD_TIMEOUT: Duration = Duration::from_secs(3);

/// Bounded timeout for remote D-Bus snapshot queries inside background watchers so a slow
/// or hung peer cannot stall the watcher or shared D-Bus connection.
pub(crate) const DBUS_CALL_TIMEOUT: Duration = Duration::from_secs(2);

/// Connects to the active D-Bus session bus using `zbus`.
///
/// Configures [`DBUS_METHOD_TIMEOUT`] so slow or hung peers cannot stall shared callers.
/// Must be awaited inside a Tokio runtime context; otherwise returns `zbus::Error::Unsupported`.
pub async fn connect_session_bus() -> zbus::Result<zbus::Connection> {
    zbus::connection::Builder::session()
        .method_timeout(DBUS_METHOD_TIMEOUT)
        .build()
        .await
}

/// Connects to the host D-Bus system bus using `zbus`.
///
/// Configures [`DBUS_METHOD_TIMEOUT`] so slow or hung peers cannot stall shared callers.
/// Must be awaited inside a Tokio runtime context; otherwise returns `zbus::Error::Unsupported`.
pub async fn connect_system_bus() -> zbus::Result<zbus::Connection> {
    zbus::connection::Builder::system()
        .method_timeout(DBUS_METHOD_TIMEOUT)
        .build()
        .await
}

/// Selectable audio output sink reported by PipeWire / PulseAudio.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioSink {
    pub index: u32,
    pub name: String,
    pub description: String,
    pub is_default: bool,
}

/// Individual application playback stream (`sink-input`) reported by PipeWire / PulseAudio.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioStream {
    pub index: u32,
    pub app_name: String,
    pub media_name: Option<String>,
    pub sink_index: Option<u32>,
    pub volume_percent: u16,
    pub muted: bool,
}

/// Current default audio output/input state and active playback streams.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioState {
    pub default_sink: String,
    pub volume_percent: u16,
    pub muted: bool,
    /// Only report a mute state when the default input answered the query.
    pub mic_muted: Option<bool>,
    pub sinks: Vec<AudioSink>,
    pub streams: Vec<AudioStream>,
}

/// Battery charging state mapped from UPower's `State` property.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BatteryStatus {
    #[default]
    Unknown,
    Charging,
    Discharging,
    Empty,
    Full,
    PendingCharge,
    PendingDischarge,
}

/// Battery snapshot from UPower's `DisplayDevice`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BatteryState {
    pub percent: u8,
    pub status: BatteryStatus,
    pub time_to_empty_secs: Option<u64>,
    pub time_to_full_secs: Option<u64>,
    /// Live power draw / charge rate in milliwatts from UPower `EnergyRate`, when reported (> 0 W).
    pub energy_rate_milliwatts: Option<u32>,
}

/// Hardware battery charge threshold discovered from Linux sysfs `/sys/class/power_supply`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChargeLimitState {
    /// Sysfs power supply name (e.g. `"BAT0"`).
    pub device: String,
    /// Current charge end/stop threshold percentage (`1..=100`).
    pub end_threshold_percent: u8,
    /// Optional charge start threshold percentage when exposed by hardware.
    pub start_threshold_percent: Option<u8>,
    /// `true` only when the threshold attribute is writable by this user process.
    pub writable: bool,
}

/// Active primary network link kind reported by NetworkManager.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NetworkKind {
    #[default]
    Disconnected,
    Wifi,
    Ethernet,
}

/// Network connectivity and Wi-Fi radio state from NetworkManager.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkState {
    pub available: bool,
    pub kind: NetworkKind,
    pub wifi_enabled: bool,
    pub ssid: Option<String>,
    pub strength: Option<u8>,
}

/// Coarse Bluetooth device role inferred from BlueZ `Device1.Icon` and `Device1.UUIDs`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BluetoothDeviceKind {
    /// Audio headset or headphones identified by BlueZ icon or audio profile UUIDs.
    Headset,
    /// Explicitly non-audio peripheral (such as mouse, keyboard, phone, or computer).
    Other,
    /// Connected device without an explicit BlueZ icon or recognized profile UUIDs.
    #[default]
    Unknown,
}

/// Connected Bluetooth device snapshot from BlueZ (`org.bluez.Device1` + optional `org.bluez.Battery1`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BluetoothDevice {
    pub name: String,
    /// Validated battery percentage (`0..=100`) from `org.bluez.Battery1`, or `None` when unsupported/unknown.
    pub battery_percent: Option<u8>,
    pub kind: BluetoothDeviceKind,
}

/// Bluetooth adapter power state and connected devices from BlueZ.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BluetoothState {
    pub powered: bool,
    pub adapter_name: Option<String>,
    pub connected_devices: Vec<BluetoothDevice>,
}

/// Standard system power profile exposed by `power-profiles-daemon` / `tuned-ppd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PowerProfile {
    PowerSaver,
    Balanced,
    Performance,
}

impl PowerProfile {
    /// Parses a D-Bus profile name (`"power-saver"`, `"balanced"`, `"performance"`).
    #[must_use]
    pub fn from_dbus_name(raw: &str) -> Option<Self> {
        match raw.trim() {
            "power-saver" => Some(Self::PowerSaver),
            "balanced" => Some(Self::Balanced),
            "performance" => Some(Self::Performance),
            _ => None,
        }
    }

    /// Returns the canonical D-Bus profile identifier.
    #[must_use]
    pub const fn as_dbus_name(self) -> &'static str {
        match self {
            Self::PowerSaver => "power-saver",
            Self::Balanced => "balanced",
            Self::Performance => "performance",
        }
    }

    /// Compact button label for the Control Center segmented toggle.
    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::PowerSaver => "Saver",
            Self::Balanced => "Balanced",
            Self::Performance => "Perf",
        }
    }

    /// Full human-readable profile name for tooltips.
    #[must_use]
    pub const fn full_label(self) -> &'static str {
        match self {
            Self::PowerSaver => "Power Saver",
            Self::Balanced => "Balanced",
            Self::Performance => "Performance",
        }
    }
}

/// Active and available system power profiles from `power-profiles-daemon` / `tuned-ppd`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PowerProfilesState {
    pub active: Option<PowerProfile>,
    pub available: Vec<PowerProfile>,
    pub performance_degraded: Option<String>,
}

/// MPRIS2 player playback status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PlaybackStatus {
    Playing,
    Paused,
    #[default]
    Stopped,
}

/// Untrusted local URI, not permission to read the referenced file.
#[derive(Clone, PartialEq, Eq)]
pub struct ArtUrl(String);

impl ArtUrl {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ArtUrl {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("ArtUrl(<redacted>)")
    }
}

/// Currently active MPRIS2 media player snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaState {
    pub art_url: Option<ArtUrl>,
    pub player_name: String,
    pub title: String,
    pub artist: String,
    pub status: PlaybackStatus,
    pub can_control: bool,
    pub can_play_pause: bool,
    pub can_go_next: bool,
    pub can_go_previous: bool,
}

impl MediaState {
    /// Returns `true` when this player advertises support for `cmd`.
    #[must_use]
    pub fn supports_command(&self, cmd: &ServiceCommand) -> bool {
        if !self.can_control {
            return false;
        }
        match cmd {
            ServiceCommand::MediaPlayPause => self.can_play_pause,
            ServiceCommand::MediaNext => self.can_go_next,
            ServiceCommand::MediaPrevious => self.can_go_previous,
            _ => false,
        }
    }
}

/// Validated RGBA8 pixel buffer decoded from an SNI `IconPixmap` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayPixmap {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Menu item tree node parsed from `com.canonical.dbusmenu`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrayMenuItem {
    pub id: i32,
    pub label: String,
    pub enabled: bool,
    pub visible: bool,
    pub is_separator: bool,
    pub toggle_type: Option<String>,
    pub toggle_state: Option<i32>,
    pub children: Vec<TrayMenuItem>,
}

/// Registered `StatusNotifierItem` entry shown in the system tray.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrayItem {
    pub id: String,
    pub service: String,
    pub object_path: String,
    pub title: String,
    pub tooltip: String,
    pub icon_name: Option<String>,
    pub icon_theme_path: Option<String>,
    pub pixmap: Option<TrayPixmap>,
    pub menu_path: Option<String>,
    pub item_is_menu: bool,
}

/// Display backlight reading from `/sys/class/backlight`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BacklightState {
    pub device: String,
    pub raw: u32,
    pub max: u32,
    pub percent: u8,
}

/// Point-in-time CPU and RAM utilization percentages read from `/proc`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SystemMetrics {
    pub cpu_percent: u8,
    pub mem_percent: u8,
    /// Distinguish an idle CPU from a missing baseline after resume.
    pub cpu_valid: bool,
    /// Used and total physical memory from the same observation, in KiB.
    pub memory_kib: Option<(u64, u64)>,
}

async fn sleep_until_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => {
            tokio::time::sleep(deadline.saturating_duration_since(Instant::now())).await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// Active `systemd-logind` inhibitor toggles managed by `rusti`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InhibitorState {
    pub caffeine: bool,
    /// Only an application profile is keeping the idle lock alive.
    pub caffeine_profile_only: bool,
    pub caffeine_until: Option<Instant>,
    pub lid_awake: bool,
}

/// UPower root properties; never infer the power source from the charge rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaptopPower {
    pub on_battery: bool,
    pub lid_closed: bool,
}

/// Power source and charge from the same UPower refresh.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BatteryReading {
    #[default]
    Unknown,
    Ac,
    Discharging(u8),
}

/// Aggregated immutable snapshot of all system service states consumed by the UI.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServicesState {
    pub audio: Option<AudioState>,
    pub battery: Option<BatteryState>,
    pub laptop_power: Option<LaptopPower>,
    pub power_profiles: Option<PowerProfilesState>,
    pub charge_limit: Option<ChargeLimitState>,
    pub network: NetworkState,
    pub bluetooth: Option<BluetoothState>,
    pub media: Option<MediaState>,
    pub tray: Vec<TrayItem>,
    pub backlight: Option<BacklightState>,
    pub metrics: SystemMetrics,
    pub privacy: privacy::PrivacyState,
    pub session_unlocked: bool,
    pub inhibitors: InhibitorState,
    pub notifications: Arc<notifications::NotificationSnapshot>,
}

impl ServicesState {
    /// Applies a [`ServiceEvent`] update to this snapshot.
    ///
    /// Returns `true` if any stored field changed, or `false` if the state was unchanged
    /// (including stateless notifications such as [`ServiceEvent::ResumedFromSleep`]).
    pub fn apply_event(&mut self, event: ServiceEvent) -> bool {
        match event {
            ServiceEvent::Audio(next) => replace_if_changed(&mut self.audio, next),
            ServiceEvent::LaptopPower(next) => replace_if_changed(&mut self.laptop_power, next),
            ServiceEvent::Battery(next) => replace_if_changed(&mut self.battery, next),
            ServiceEvent::PowerProfiles(next) => replace_if_changed(&mut self.power_profiles, next),
            ServiceEvent::ChargeLimit(next) => replace_if_changed(&mut self.charge_limit, next),
            ServiceEvent::Network(next) => replace_if_changed(&mut self.network, next),
            ServiceEvent::Bluetooth(next) => replace_if_changed(&mut self.bluetooth, next),
            ServiceEvent::Media(next) => replace_if_changed(&mut self.media, next),
            ServiceEvent::Tray(next) => replace_if_changed(&mut self.tray, next),
            ServiceEvent::Backlight(next) => replace_if_changed(&mut self.backlight, next),
            ServiceEvent::Metrics(next) => replace_if_changed(&mut self.metrics, next),
            ServiceEvent::SessionUnlocked(next) => {
                replace_if_changed(&mut self.session_unlocked, next)
            }
            ServiceEvent::Privacy(next) => replace_if_changed(&mut self.privacy, next),
            ServiceEvent::Inhibitors(next) => replace_if_changed(&mut self.inhibitors, next),
            ServiceEvent::Notifications(next) => replace_if_changed(&mut self.notifications, next),
            ServiceEvent::ResumedFromSleep
            | ServiceEvent::BatteryReading(_)
            | ServiceEvent::ShowAgent(_) => false,
        }
    }
}

fn replace_if_changed<T: PartialEq>(slot: &mut T, next: T) -> bool {
    if *slot == next {
        return false;
    }
    *slot = next;
    true
}

/// Session power and lifecycle actions triggered from the Control Center.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionAction {
    Lock,
    Logout,
    Suspend,
    Reboot,
    PowerOff,
}

/// Asynchronous state updates and lifecycle signals published by `rusti-services`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceEvent {
    Audio(Option<AudioState>),
    Battery(Option<BatteryState>),
    BatteryReading(BatteryReading),
    LaptopPower(Option<LaptopPower>),
    PowerProfiles(Option<PowerProfilesState>),
    ChargeLimit(Option<ChargeLimitState>),
    Network(NetworkState),
    Bluetooth(Option<BluetoothState>),
    Media(Option<MediaState>),
    Tray(Vec<TrayItem>),
    Backlight(Option<BacklightState>),
    Metrics(SystemMetrics),
    Privacy(privacy::PrivacyState),
    SessionUnlocked(bool),
    Inhibitors(InhibitorState),
    Notifications(Arc<notifications::NotificationSnapshot>),
    ResumedFromSleep,
    /// The user chose Show on an agent notification. Carries the terminal address.
    ShowAgent(String),
}

/// Commands dispatched from the UI or control socket to `rusti-services`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceCommand {
    SetVolume(u16),
    AdjustVolume(i16),
    ToggleMute,
    ToggleMicMute,
    SetDefaultSink(String),
    SetStreamVolume {
        index: u32,
        percent: u16,
    },
    ToggleStreamMute(u32),
    SetBrightness(u8),
    AdjustBrightness(i16),
    SetPowerProfile(PowerProfile),
    SetChargeLimit {
        expected: ChargeLimitState,
        percent: u8,
    },
    RefreshChargeLimit,
    SetWifiEnabled(bool),
    SetBluetoothPowered(bool),
    MediaPlayPause,
    MediaNext,
    MediaPrevious,
    TrayActivate {
        item_id: String,
        x: i32,
        y: i32,
    },
    TrayClickMenuItem {
        item_id: String,
        menu_item_id: i32,
    },
    ToggleCaffeine,
    SetCaffeine(bool),
    LaptopCaffeine(bool),
    CaffeineFor(Duration),
    ToggleLidAwake,
    SetLidAwake(bool),
    Session(SessionAction),
    UpdateConfig(ServicesConfig),
}

const EVENT_CHANNEL_CAPACITY: usize = 128;
const COMMAND_CHANNEL_CAPACITY: usize = 64;
const TRAY_MENU_CHANNEL_CAPACITY: usize = 16;
const NOTIFICATION_INBOX_CAPACITY: usize = notifications::server::NOTIFICATION_INBOX_CAPACITY;
const SUSPEND_INHIBITOR_RETRY_MAX: usize = 5;
const SUSPEND_INHIBITOR_RETRY_BACKOFF: Duration = Duration::from_millis(50);

struct TrayMenuRequest {
    item_id: String,
    reply: oneshot::Sender<Result<Vec<TrayMenuItem>, String>>,
}

/// Cloneable async client for fetching `com.canonical.dbusmenu` trees on demand.
///
/// Safe to await from any async executor (including GTK's `glib::MainContext`);
/// D-Bus I/O executes on [`ServicesManager`]'s Tokio runtime with bounded timeouts.
#[derive(Debug, Clone)]
pub struct TrayMenuClient {
    tx: async_channel::Sender<TrayMenuRequest>,
}

impl TrayMenuClient {
    /// Fetches the current `com.canonical.dbusmenu` layout for `item_id`.
    pub async fn fetch_menu(&self, item_id: &str) -> Result<Vec<TrayMenuItem>, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(TrayMenuRequest {
                item_id: item_id.to_owned(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| "services manager tray menu channel is closed".to_owned())?;
        reply_rx
            .await
            .map_err(|_| "services manager dropped tray menu reply".to_owned())?
    }
}

/// Runtime control, event stream, and metrics-gating handle returned by [`ServicesManager::spawn`].
#[derive(Debug)]
pub struct ServicesHandle {
    pub event_rx: async_channel::Receiver<ServiceEvent>,
    pub cmd_tx: async_channel::Sender<ServiceCommand>,
    pub metrics_active_tx: watch::Sender<bool>,
    pub profile_awake: watch::Sender<bool>,
    tray_menu: TrayMenuClient,
    notification: notifications::NotificationClient,
    supervisor: Option<tokio::task::JoinHandle<()>>,
}

impl ServicesHandle {
    /// Returns a cloneable [`TrayMenuClient`] for fetching DBusMenu layouts on demand.
    #[must_use]
    pub fn tray_menu_client(&self) -> TrayMenuClient {
        self.tray_menu.clone()
    }

    /// Returns a cloneable notification command client. Safe to await from GTK or Tokio.
    #[must_use]
    pub fn notification_client(&self) -> notifications::NotificationClient {
        self.notification.clone()
    }

    /// Fetches the current `com.canonical.dbusmenu` layout for `item_id`.
    ///
    /// Safe to await from GTK's `glib::MainContext` or a Tokio task.
    pub async fn fetch_tray_menu(&self, item_id: &str) -> Result<Vec<TrayMenuItem>, String> {
        self.tray_menu.fetch_menu(item_id).await
    }

    /// Waits for all background service tasks owned by [`ServicesManager`] to finish
    /// after `shutdown` has been signaled.
    pub async fn join(mut self) {
        if let Some(handle) = self.supervisor.take() {
            let _ = handle.await;
        }
    }
}

enum BusSource {
    ConnectLive,
    Provided {
        session: Option<zbus::Connection>,
        system: Option<zbus::Connection>,
    },
}

struct SupervisorChannels {
    umbriel_action_tx: async_channel::Sender<UmbrielAction>,
    cmd_rx: async_channel::Receiver<ServiceCommand>,
    profile_rx: watch::Receiver<bool>,
    tray_menu_rx: async_channel::Receiver<TrayMenuRequest>,
    metrics_active_rx: watch::Receiver<bool>,
    event_tx: async_channel::Sender<ServiceEvent>,
    notification_tx: async_channel::Sender<notifications::server::NotificationWork>,
    notification_rx: async_channel::Receiver<notifications::server::NotificationWork>,
    policy: watch::Receiver<notifications::server::Policy>,
}

struct CommandLoopContext {
    config: ServicesConfig,
    audio_sync: audio::AudioSync,
    session_conn: Option<zbus::Connection>,
    system_conn: Option<zbus::Connection>,
    active_media: Arc<StdMutex<Option<MediaState>>>,
    charge_tx: tokio::sync::mpsc::Sender<charge::Request>,
    power_profile_tx: Option<tokio::sync::mpsc::Sender<PowerProfile>>,
    interval_tx: watch::Sender<Duration>,
    cmd_rx: async_channel::Receiver<ServiceCommand>,
    profile_rx: watch::Receiver<bool>,
    tray_menu_rx: async_channel::Receiver<TrayMenuRequest>,
    event_tx: async_channel::Sender<ServiceEvent>,
    umbriel_action_tx: async_channel::Sender<UmbrielAction>,
}

/// Coordinator that spawns all background system service watchers and dispatches
/// [`ServiceCommand`] actions centrally on a Tokio runtime.
pub struct ServicesManager;

impl ServicesManager {
    /// Spawns all background service watchers (`audio`, `power`, `network`, `bluetooth`,
    /// `mpris`, `tray`, `logind`, `metrics`) and the central command loop on the current
    /// Tokio runtime, connecting lazily to the host session and system D-Bus daemons.
    ///
    /// # Panics
    ///
    /// Panics if called outside a Tokio runtime context.
    #[must_use]
    pub fn spawn(
        config: ServicesConfig,
        umbriel_action_tx: async_channel::Sender<UmbrielAction>,
        shutdown: watch::Receiver<bool>,
    ) -> ServicesHandle {
        Self::spawn_with_muted_apps(config, umbriel_action_tx, shutdown, Default::default())
    }

    /// Seed the app rules before the bus name becomes available.
    #[must_use]
    pub fn spawn_with_muted_apps(
        config: ServicesConfig,
        umbriel_action_tx: async_channel::Sender<UmbrielAction>,
        shutdown: watch::Receiver<bool>,
        muted_apps: std::collections::BTreeSet<String>,
    ) -> ServicesHandle {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            panic!("ServicesManager::spawn must be called inside a Tokio runtime");
        };
        Self::spawn_inner(
            &rt,
            config,
            BusSource::ConnectLive,
            muted_apps,
            umbriel_action_tx,
            shutdown,
        )
    }

    /// Spawns all background service watchers and the central command loop using explicit
    /// session and system D-Bus connections (for isolated integration tests or custom buses).
    ///
    /// # Panics
    ///
    /// Panics if called outside a Tokio runtime context.
    #[must_use]
    pub fn spawn_with_connections(
        config: ServicesConfig,
        session_conn: Option<zbus::Connection>,
        system_conn: Option<zbus::Connection>,
        umbriel_action_tx: async_channel::Sender<UmbrielAction>,
        shutdown: watch::Receiver<bool>,
    ) -> ServicesHandle {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            panic!("ServicesManager::spawn_with_connections must be called inside a Tokio runtime");
        };
        Self::spawn_inner(
            &rt,
            config,
            BusSource::Provided {
                session: session_conn,
                system: system_conn,
            },
            Default::default(),
            umbriel_action_tx,
            shutdown,
        )
    }

    fn spawn_inner(
        rt: &tokio::runtime::Handle,
        config: ServicesConfig,
        buses: BusSource,
        muted_apps: std::collections::BTreeSet<String>,
        umbriel_action_tx: async_channel::Sender<UmbrielAction>,
        shutdown: watch::Receiver<bool>,
    ) -> ServicesHandle {
        let (event_tx, event_rx) = async_channel::bounded(EVENT_CHANNEL_CAPACITY);
        let (cmd_tx, cmd_rx) = async_channel::bounded(COMMAND_CHANNEL_CAPACITY);
        let (profile_awake, profile_rx) = watch::channel(false);
        let (metrics_active_tx, metrics_active_rx) = watch::channel(false);
        let (tray_menu_tx, tray_menu_rx) = async_channel::bounded(TRAY_MENU_CHANNEL_CAPACITY);
        let (notification_tx, notification_rx) =
            async_channel::bounded(NOTIFICATION_INBOX_CAPACITY);

        let (policy_tx, policy) = watch::channel(notifications::server::Policy::default());
        let notification =
            notifications::NotificationClient::new(notification_tx.clone(), policy_tx);
        notification.set_muted_apps(muted_apps);
        let channels = SupervisorChannels {
            policy,
            umbriel_action_tx,
            cmd_rx,
            profile_rx,
            tray_menu_rx,
            metrics_active_rx,
            event_tx,
            notification_tx,
            notification_rx,
        };
        let supervisor = rt.spawn(run_services_supervisor(config, buses, channels, shutdown));

        ServicesHandle {
            event_rx,
            cmd_tx,
            metrics_active_tx,
            profile_awake,
            tray_menu: TrayMenuClient { tx: tray_menu_tx },
            notification,
            supervisor: Some(supervisor),
        }
    }
}

async fn run_services_supervisor(
    config: ServicesConfig,
    buses: BusSource,
    channels: SupervisorChannels,
    mut shutdown: watch::Receiver<bool>,
) {
    let SupervisorChannels {
        umbriel_action_tx,
        cmd_rx,
        profile_rx,
        tray_menu_rx,
        metrics_active_rx,
        event_tx,
        notification_tx,
        notification_rx,
        policy,
    } = channels;

    if *shutdown.borrow_and_update() || event_tx.is_closed() {
        return;
    }

    let live = matches!(&buses, BusSource::ConnectLive);
    let (session_conn, system_conn) = match buses {
        BusSource::ConnectLive => {
            let Some((session_res, system_res)) = run_cancellable(&mut shutdown, async {
                tokio::join!(connect_session_bus(), connect_system_bus())
            })
            .await
            else {
                return;
            };
            let session = match session_res {
                Ok(conn) => Some(conn),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "failed to connect to session D-Bus; MPRIS and system tray disabled"
                    );
                    None
                }
            };
            let system = match system_res {
                Ok(conn) => Some(conn),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "failed to connect to system D-Bus; power, network, bluetooth, and logind disabled"
                    );
                    None
                }
            };
            (session, system)
        }
        BusSource::Provided { session, system } => (session, system),
    };

    let active_media: Arc<StdMutex<Option<MediaState>>> = Arc::new(StdMutex::new(None));
    let audio_sync = audio::AudioSync::new();
    let (interval_tx, interval_rx) = watch::channel(metrics::metrics_interval_from_config(&config));

    let mut tasks = JoinSet::new();

    if live {
        tasks.spawn(privacy::watch(event_tx.clone(), shutdown.clone()));
        if let Some(sys) = system_conn.clone() {
            tasks.spawn(logind::watch_session(
                sys,
                event_tx.clone(),
                shutdown.clone(),
            ));
        }
    }

    // Audio watcher (pactl subscribe) coordinated with command execution via shared AudioSync
    tasks.spawn(audio::run_audio_watcher_with_sync(
        event_tx.clone(),
        shutdown.clone(),
        audio_sync.clone(),
    ));

    // Pausable /proc metrics loop with live-reloadable polling interval
    tasks.spawn(run_metrics_supervisor(
        interval_rx,
        metrics_active_rx,
        event_tx.clone(),
        shutdown.clone(),
    ));

    // System bus watchers (UPower, PowerProfiles, NetworkManager, BlueZ, logind PrepareForSleep)
    let power_profile_tx = if let Some(sys) = system_conn.clone() {
        let (pp_tx, pp_rx) = tokio::sync::mpsc::channel(16);
        tasks.spawn(power::run_power_watcher(
            sys.clone(),
            event_tx.clone(),
            shutdown.clone(),
        ));
        tasks.spawn(power_profiles::run_power_profiles_watcher_with_commands(
            sys.clone(),
            event_tx.clone(),
            pp_rx,
            shutdown.clone(),
        ));
        tasks.spawn(network::run_network_watcher(
            sys.clone(),
            event_tx.clone(),
            shutdown.clone(),
        ));
        tasks.spawn(bluetooth::run_bluetooth_watcher(
            sys.clone(),
            event_tx.clone(),
            shutdown.clone(),
        ));
        tasks.spawn(logind::run_prepare_for_sleep_watcher(
            sys,
            event_tx.clone(),
            shutdown.clone(),
        ));
        Some(pp_tx)
    } else {
        let _ = send_cancellable(&event_tx, ServiceEvent::Battery(None), &mut shutdown).await;
        let _ = send_cancellable(&event_tx, ServiceEvent::PowerProfiles(None), &mut shutdown).await;
        let _ = send_cancellable(
            &event_tx,
            ServiceEvent::Network(NetworkState::default()),
            &mut shutdown,
        )
        .await;
        let _ = send_cancellable(&event_tx, ServiceEvent::Bluetooth(None), &mut shutdown).await;
        None
    };

    // Session bus watchers (MPRIS2 + StatusNotifierWatcher system tray)
    if let Some(sess) = session_conn.clone() {
        let (mpris_tx, mpris_rx) = async_channel::bounded(16);
        tasks.spawn(mpris::run_mpris_watcher(
            sess.clone(),
            mpris_tx,
            shutdown.clone(),
        ));
        tasks.spawn(run_mpris_event_relay(
            mpris_rx,
            Arc::clone(&active_media),
            event_tx.clone(),
            shutdown.clone(),
        ));
        tasks.spawn(tray::run_tray_watcher(
            sess,
            event_tx.clone(),
            shutdown.clone(),
        ));
    } else {
        let _ = send_cancellable(&event_tx, ServiceEvent::Media(None), &mut shutdown).await;
        let _ = send_cancellable(&event_tx, ServiceEvent::Tray(Vec::new()), &mut shutdown).await;
    }

    tasks.spawn(notifications::server::run_notification_service(
        session_conn.clone(),
        notification_tx,
        notification_rx,
        policy,
        event_tx.clone(),
        shutdown.clone(),
    ));

    let (charge_tx, charge_rx) = tokio::sync::mpsc::channel(4);
    tasks.spawn(charge::run(
        power::DEFAULT_POWER_SUPPLY_ROOT.into(),
        charge_rx,
        event_tx.clone(),
        shutdown.clone(),
    ));

    // Central command and on-demand tray menu dispatcher
    tasks.spawn(run_command_loop(
        CommandLoopContext {
            config,
            audio_sync,
            session_conn,
            system_conn,
            active_media,
            power_profile_tx,
            charge_tx,
            interval_tx,
            cmd_rx,
            profile_rx,
            tray_menu_rx,
            event_tx,
            umbriel_action_tx,
        },
        shutdown,
    ));

    while tasks.join_next().await.is_some() {}
}

async fn run_metrics_supervisor(
    mut interval_rx: watch::Receiver<Duration>,
    active_rx: watch::Receiver<bool>,
    event_tx: async_channel::Sender<ServiceEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        if *shutdown.borrow_and_update() || event_tx.is_closed() {
            return;
        }
        let interval = *interval_rx.borrow_and_update();
        let (inner_shutdown_tx, inner_shutdown_rx) = watch::channel(false);
        let mut metrics_task = tokio::spawn(metrics::run_metrics_loop(
            interval,
            active_rx.clone(),
            event_tx.clone(),
            inner_shutdown_rx,
        ));

        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    let _ = inner_shutdown_tx.send(true);
                    let _ = metrics_task.await;
                    return;
                }
                let _ = inner_shutdown_tx.send(true);
                let _ = metrics_task.await;
            }
            changed = interval_rx.changed() => {
                if changed.is_ok() {
                    let _ = inner_shutdown_tx.send(true);
                    let _ = metrics_task.await;
                } else {
                    let _ = inner_shutdown_tx.send(true);
                    let _ = metrics_task.await;
                    return;
                }
            }
            _ = &mut metrics_task => {
                return;
            }
        }
    }
}

async fn run_mpris_event_relay(
    mpris_rx: async_channel::Receiver<ServiceEvent>,
    active_media: Arc<StdMutex<Option<MediaState>>>,
    event_tx: async_channel::Sender<ServiceEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        if *shutdown.borrow_and_update() || event_tx.is_closed() {
            return;
        }
        let Some(received) = run_cancellable(&mut shutdown, mpris_rx.recv()).await else {
            return;
        };
        let Ok(event) = received else {
            return;
        };
        if let ServiceEvent::Media(ref media) = event
            && let Ok(mut guard) = active_media.lock()
        {
            *guard = media.clone();
        }
        if !send_cancellable(&event_tx, event, &mut shutdown).await {
            return;
        }
    }
}

async fn run_command_loop(ctx: CommandLoopContext, mut shutdown: watch::Receiver<bool>) {
    let CommandLoopContext {
        config: mut current_config,
        audio_sync,
        session_conn,
        system_conn,
        active_media,
        power_profile_tx,
        charge_tx,
        interval_tx,
        cmd_rx,
        mut profile_rx,
        tray_menu_rx,
        event_tx,
        umbriel_action_tx,
    } = ctx;
    let backlight_device = backlight::discover_backlight();
    let initial_backlight = backlight_device
        .as_ref()
        .and_then(backlight::read_backlight_state);
    if !send_cancellable(
        &event_tx,
        ServiceEvent::Backlight(initial_backlight),
        &mut shutdown,
    )
    .await
    {
        return;
    }

    let mut inhibitors = system_conn
        .clone()
        .map(|conn| logind::InhibitorManager::new(logind::ZbusLogindBackend::new(conn)));
    if !send_cancellable(
        &event_tx,
        ServiceEvent::Inhibitors(InhibitorState::default()),
        &mut shutdown,
    )
    .await
    {
        return;
    }

    let mut ad_hoc_tasks: JoinSet<()> = JoinSet::new();
    let mut cmd_open = true;
    let mut tray_menu_open = true;

    loop {
        if *shutdown.borrow_and_update() || (!cmd_open && !tray_menu_open) {
            break;
        }

        let has_ad_hoc = !ad_hoc_tasks.is_empty();
        if let Some(mgr) = inhibitors.as_mut()
            && mgr.expire_caffeine(Instant::now())
            && !send_cancellable(
                &event_tx,
                ServiceEvent::Inhibitors(mgr.state()),
                &mut shutdown,
            )
            .await
        {
            break;
        }
        let caffeine_until = inhibitors
            .as_ref()
            .and_then(|mgr| mgr.state().caffeine_until);

        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = sleep_until_deadline(caffeine_until) => continue,
            // A watch channel keeps the final release even under command queue pressure.
            Ok(()) = profile_rx.changed() => {
                let active = *profile_rx.borrow_and_update();
                if let Some(mgr) = inhibitors.as_mut() {
                    match run_cancellable_timeout(&mut shutdown, DBUS_METHOD_TIMEOUT,
                        mgr.profile_caffeine(active)).await {
                        Some(Ok(Ok(()))) => {
                            if !send_cancellable(&event_tx, ServiceEvent::Inhibitors(mgr.state()),
                                &mut shutdown).await { break; }
                        }
                        Some(_) => tracing::warn!("profile idle inhibitor unavailable"),
                        None => break,
                    }
                }
            }
            _ = ad_hoc_tasks.join_next(), if has_ad_hoc => {}
            maybe_req = tray_menu_rx.recv(), if tray_menu_open => {
                match maybe_req {
                    Ok(req) => {
                        if let Some(conn) = session_conn.clone() {
                            ad_hoc_tasks.spawn(async move {
                                let res = tray::fetch_tray_menu(&conn, &req.item_id).await;
                                let _ = req.reply.send(res);
                            });
                        } else {
                            let _ = req.reply.send(Err(
                                "session D-Bus connection is unavailable".to_owned(),
                            ));
                        }
                    }
                    Err(_) => {
                        tray_menu_open = false;
                    }
                }
            }
            maybe_cmd = cmd_rx.recv(), if cmd_open => {
                let Ok(cmd) = maybe_cmd else {
                    cmd_open = false;
                    continue;
                };
                match cmd {
                    ServiceCommand::SetVolume(_)
                    | ServiceCommand::AdjustVolume(_)
                    | ServiceCommand::ToggleMute
                    | ServiceCommand::ToggleMicMute
                    | ServiceCommand::SetDefaultSink(_)
                    | ServiceCommand::SetStreamVolume { .. }
                    | ServiceCommand::ToggleStreamMute(_) => {
                        match audio::execute_audio_command_with_sync(
                            cmd,
                            current_config.max_volume_percent,
                            &audio_sync,
                            &event_tx,
                            &mut shutdown,
                        )
                        .await
                        {
                            Ok(true) => {}
                            Ok(false) => break,
                            Err(err) => {
                                tracing::warn!(error = %err, "audio command failed");
                            }
                        }
                    }
                    ServiceCommand::SetBrightness(_) | ServiceCommand::AdjustBrightness(_) => {
                        if let (Some(conn), Some(dev)) =
                            (system_conn.as_ref(), backlight_device.as_ref())
                        {
                            match run_cancellable_timeout(
                                &mut shutdown,
                                DBUS_METHOD_TIMEOUT,
                                backlight::apply_brightness_command(conn, dev, cmd),
                            )
                            .await
                            {
                                Some(Ok(Ok(updated))) => {
                                    if !send_cancellable(
                                        &event_tx,
                                        ServiceEvent::Backlight(updated),
                                        &mut shutdown,
                                    )
                                    .await
                                    {
                                        break;
                                    }
                                }
                                Some(Ok(Err(err))) => {
                                    tracing::warn!(error = %err, "backlight command failed");
                                }
                                Some(Err(_)) => {
                                    tracing::warn!("backlight command timed out");
                                }
                                None => break,
                            }
                        } else {
                            tracing::debug!(
                                "ignoring backlight command; backlight device or system bus unavailable"
                            );
                        }
                    }
                    ServiceCommand::SetPowerProfile(profile) => {
                        if let Some(tx) = power_profile_tx.as_ref() {
                            if let Err(err) = tx.try_send(profile) {
                                tracing::warn!(
                                    profile = profile.as_dbus_name(),
                                    error = %err,
                                    "dropping SetPowerProfile; watcher command queue unavailable"
                                );
                            }
                        } else {
                            tracing::debug!(
                                profile = profile.as_dbus_name(),
                                "ignoring SetPowerProfile; system bus unavailable"
                            );
                        }
                    }
                    ServiceCommand::SetChargeLimit { expected, percent } => {
                        if charge_tx.try_send(charge::Request::Set(expected, percent)).is_err() {
                            tracing::warn!("charge limit worker busy or unavailable");
                        }
                    }
                    ServiceCommand::RefreshChargeLimit => {
                        let _ = charge_tx.try_send(charge::Request::Refresh);
                    }
                    ServiceCommand::SetWifiEnabled(enabled) => {
                        if let Some(conn) = system_conn.as_ref() {
                            match run_cancellable(
                                &mut shutdown,
                                network::set_wifi_enabled(conn, enabled),
                            )
                            .await
                            {
                                Some(Ok(())) => {}
                                Some(Err(err)) => {
                                    tracing::warn!(enabled, error = %err, "SetWifiEnabled failed");
                                }
                                None => break,
                            }
                        } else {
                            tracing::debug!(enabled, "ignoring SetWifiEnabled; system bus unavailable");
                        }
                    }
                    ServiceCommand::SetBluetoothPowered(powered) => {
                        if let Some(conn) = system_conn.as_ref() {
                            match run_cancellable(
                                &mut shutdown,
                                bluetooth::set_bluetooth_powered(conn, powered),
                            )
                            .await
                            {
                                Some(Ok(())) => {}
                                Some(Err(err)) => {
                                    tracing::warn!(
                                        powered,
                                        error = %err,
                                        "SetBluetoothPowered failed"
                                    );
                                }
                                None => break,
                            }
                        } else {
                            tracing::debug!(
                                powered,
                                "ignoring SetBluetoothPowered; system bus unavailable"
                            );
                        }
                    }
                    ServiceCommand::MediaPlayPause
                    | ServiceCommand::MediaNext
                    | ServiceCommand::MediaPrevious => {
                        if let Some(conn) = session_conn.clone() {
                            let media = active_media.lock().ok().and_then(|guard| guard.clone());
                            if let Some(state) = media {
                                if !state.supports_command(&cmd) {
                                    tracing::debug!(
                                        player = %state.player_name,
                                        "ignoring unsupported MPRIS media command"
                                    );
                                } else {
                                    let player_name = state.player_name;
                                    ad_hoc_tasks.spawn(async move {
                                        if let Err(err) =
                                            mpris::send_mpris_command(&conn, &player_name, cmd)
                                                .await
                                        {
                                            tracing::warn!(
                                                player = %player_name,
                                                error = %err,
                                                "MPRIS command failed"
                                            );
                                        }
                                    });
                                }
                            } else {
                                tracing::debug!("ignoring media command; no active MPRIS player");
                            }
                        } else {
                            tracing::debug!("ignoring media command; session bus unavailable");
                        }
                    }
                    ServiceCommand::TrayActivate { item_id, x, y } => {
                        if let Some(conn) = session_conn.clone() {
                            ad_hoc_tasks.spawn(async move {
                                if let Err(err) =
                                    tray::activate_tray_item(&conn, &item_id, x, y).await
                                {
                                    tracing::warn!(
                                        item_id = %item_id,
                                        error = %err,
                                        "TrayActivate command failed"
                                    );
                                }
                            });
                        } else {
                            tracing::debug!(
                                item_id = %item_id,
                                "ignoring TrayActivate; session bus unavailable"
                            );
                        }
                    }
                    ServiceCommand::TrayClickMenuItem {
                        item_id,
                        menu_item_id,
                    } => {
                        if let Some(conn) = session_conn.clone() {
                            ad_hoc_tasks.spawn(async move {
                                if let Err(err) =
                                    tray::click_tray_menu_item(&conn, &item_id, menu_item_id).await
                                {
                                    tracing::warn!(
                                        item_id = %item_id,
                                        menu_item_id,
                                        error = %err,
                                        "TrayClickMenuItem command failed"
                                    );
                                }
                            });
                        } else {
                            tracing::debug!(
                                item_id = %item_id,
                                menu_item_id,
                                "ignoring TrayClickMenuItem; session bus unavailable"
                            );
                        }
                    }
                    ServiceCommand::ToggleCaffeine | ServiceCommand::LaptopCaffeine(_) | ServiceCommand::SetCaffeine(_) | ServiceCommand::CaffeineFor(_) => {
                        if let Some(mgr) = inhibitors.as_mut() {
                            let apply = async {
                                match cmd {
                                    ServiceCommand::LaptopCaffeine(desk) => mgr.laptop_caffeine(desk).await,
                                    ServiceCommand::SetCaffeine(value) => mgr.set_caffeine(value, None).await,
                                    ServiceCommand::CaffeineFor(duration) => mgr.set_caffeine(true, Some(duration)).await,
                                    _ => mgr.toggle_caffeine().await,
                                }
                            };
                            match run_cancellable_timeout(
                                &mut shutdown,
                                DBUS_METHOD_TIMEOUT,
                                apply,
                            )
                            .await
                            {
                                Some(Ok(Ok(_))) => {
                                    if !send_cancellable(
                                        &event_tx,
                                        ServiceEvent::Inhibitors(mgr.state()),
                                        &mut shutdown,
                                    )
                                    .await
                                    {
                                        break;
                                    }
                                }
                                Some(Ok(Err(err))) => {
                                    tracing::warn!(error = %err, "ToggleCaffeine failed");
                                }
                                Some(Err(_)) => {
                                    tracing::warn!("ToggleCaffeine timed out");
                                }
                                None => break,
                            }
                        } else {
                            tracing::warn!("ignoring ToggleCaffeine; system bus unavailable");
                        }
                    }
                    ServiceCommand::ToggleLidAwake | ServiceCommand::SetLidAwake(_) => {
                        if let Some(mgr) = inhibitors.as_mut() {
                            if matches!(cmd, ServiceCommand::SetLidAwake(value) if mgr.state().lid_awake == value) { continue; }
                            match run_cancellable_timeout(
                                &mut shutdown,
                                DBUS_METHOD_TIMEOUT,
                                mgr.toggle_lid_awake(),
                            )
                            .await
                            {
                                Some(Ok(Ok(_))) => {
                                    if !send_cancellable(
                                        &event_tx,
                                        ServiceEvent::Inhibitors(mgr.state()),
                                        &mut shutdown,
                                    )
                                    .await
                                    {
                                        break;
                                    }
                                }
                                Some(Ok(Err(err))) => {
                                    tracing::warn!(error = %err, "ToggleLidAwake failed");
                                }
                                Some(Err(_)) => {
                                    tracing::warn!("ToggleLidAwake timed out");
                                }
                                None => break,
                            }
                        } else {
                            tracing::warn!("ignoring ToggleLidAwake; system bus unavailable");
                        }
                    }
                    ServiceCommand::Session(action) => {
                        // Release Lid-Awake inhibitor before an explicit user Suspend request
                        // so systemd-logind does not reject manual suspend due to our own sleep lock.
                        let mut released_lid_awake = false;
                        if action == SessionAction::Suspend
                            && let Some(mgr) = inhibitors.as_mut()
                            && mgr.state().lid_awake
                        {
                            tracing::info!(
                                "releasing lid-awake inhibitor before explicit Suspend action"
                            );
                            let _ = mgr.toggle_lid_awake().await;
                            released_lid_awake = true;
                            if !send_cancellable(
                                &event_tx,
                                ServiceEvent::Inhibitors(mgr.state()),
                                &mut shutdown,
                            )
                            .await
                            {
                                break;
                            }
                        }

                        // systemd-logind processes inhibitor FIFO hangups at lower event-loop
                        // priority than D-Bus Suspend calls, so retry transiently if we just
                        // closed our own Lid-Awake FD and hit BlockedByInhibitorLock.
                        let max_retries = if action == SessionAction::Suspend && released_lid_awake
                        {
                            SUSPEND_INHIBITOR_RETRY_MAX
                        } else {
                            0
                        };
                        let mut attempt = 0usize;
                        let mut cancelled = false;
                        loop {
                            match run_cancellable_timeout(
                                &mut shutdown,
                                DBUS_METHOD_TIMEOUT,
                                logind::execute_session_action(
                                    action,
                                    system_conn.as_ref(),
                                    &umbriel_action_tx,
                                    &current_config.lock_command,
                                ),
                            )
                            .await
                            {
                                Some(Ok(Ok(()))) => break,
                                Some(Ok(Err(err)))
                                    if attempt < max_retries
                                        && err.contains("BlockedByInhibitorLock") =>
                                {
                                    attempt += 1;
                                    tracing::debug!(
                                        attempt,
                                        max_retries,
                                        error = %err,
                                        "logind Suspend blocked right after releasing lid-awake; retrying"
                                    );
                                    if run_cancellable(
                                        &mut shutdown,
                                        tokio::time::sleep(SUSPEND_INHIBITOR_RETRY_BACKOFF),
                                    )
                                    .await
                                    .is_none()
                                    {
                                        cancelled = true;
                                        break;
                                    }
                                }
                                Some(Ok(Err(err))) => {
                                    tracing::warn!(
                                        action = ?action,
                                        error = %err,
                                        "session action failed"
                                    );
                                    break;
                                }
                                Some(Err(_)) => {
                                    tracing::warn!(action = ?action, "session action timed out");
                                    break;
                                }
                                None => {
                                    cancelled = true;
                                    break;
                                }
                            }
                        }
                        if cancelled {
                            break;
                        }
                    }
                    ServiceCommand::UpdateConfig(next_config) => {
                        let next_interval = metrics::metrics_interval_from_config(&next_config);
                        if *interval_tx.borrow() != next_interval {
                            let _ = interval_tx.send(next_interval);
                        }
                        current_config = next_config;
                    }
                }
            }
        }
    }

    ad_hoc_tasks.abort_all();
    drop(inhibitors);
}

const DBUS_STREAM_DROP_TIMEOUT: Duration = Duration::from_millis(100);

pub(crate) async fn run_cancellable<F, T>(shutdown: &mut watch::Receiver<bool>, fut: F) -> Option<T>
where
    F: Future<Output = T>,
{
    tokio::pin!(fut);
    loop {
        if *shutdown.borrow_and_update() {
            return None;
        }
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return None;
                }
            }
            output = &mut fut => return Some(output),
        }
    }
}

pub(crate) async fn run_cancellable_timeout<F, T>(
    shutdown: &mut watch::Receiver<bool>,
    timeout: Duration,
    fut: F,
) -> Option<Result<T, tokio::time::error::Elapsed>>
where
    F: Future<Output = T>,
{
    run_cancellable(shutdown, tokio::time::timeout(timeout, fut)).await
}

pub(crate) async fn send_cancellable(
    tx: &async_channel::Sender<ServiceEvent>,
    event: ServiceEvent,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    matches!(
        run_cancellable(shutdown, tx.send(event)).await,
        Some(Ok(()))
    )
}

pub(crate) async fn sleep_cancellable(
    duration: Duration,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    run_cancellable(shutdown, tokio::time::sleep(duration))
        .await
        .is_some()
}

pub(crate) async fn next_stream_item<S>(stream: &mut S) -> Option<S::Item>
where
    S: Stream + Unpin,
{
    poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)).await
}

pub(crate) async fn drop_stream_bounded<S: AsyncDrop>(stream: S) {
    let _ = tokio::time::timeout(DBUS_STREAM_DROP_TIMEOUT, stream.async_drop()).await;
}

pub(crate) async fn subscribe_name_owner_changed(
    conn: &zbus::Connection,
    bus_name: &str,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<zbus::Result<zbus::MessageStream>> {
    let rule = match zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .add_arg(bus_name)
        .build()
    {
        Ok(rule) => rule,
        Err(err) => return Some(Err(err)),
    };
    run_cancellable(
        shutdown,
        zbus::MessageStream::for_match_rule(rule, conn, None),
    )
    .await
}

pub(crate) fn decode_name_owner_changed(msg: &zbus::Message) -> Option<(String, String, String)> {
    msg.body().deserialize::<(String, String, String)>().ok()
}

pub(crate) fn variant_bool(map: &HashMap<String, zbus::OwnedVariant>, key: &str) -> Option<bool> {
    bool::try_from(map.get(key)?).ok()
}

pub(crate) fn variant_u8(map: &HashMap<String, zbus::OwnedVariant>, key: &str) -> Option<u8> {
    u8::try_from(map.get(key)?).ok()
}

pub(crate) fn variant_u32(map: &HashMap<String, zbus::OwnedVariant>, key: &str) -> Option<u32> {
    u32::try_from(map.get(key)?).ok()
}

pub(crate) fn variant_i64(map: &HashMap<String, zbus::OwnedVariant>, key: &str) -> Option<i64> {
    i64::try_from(map.get(key)?).ok()
}

pub(crate) fn variant_f64(map: &HashMap<String, zbus::OwnedVariant>, key: &str) -> Option<f64> {
    f64::try_from(map.get(key)?).ok()
}

pub(crate) fn variant_str<'a>(
    map: &'a HashMap<String, zbus::OwnedVariant>,
    key: &str,
) -> Option<&'a str> {
    <&str>::try_from(map.get(key)?).ok()
}

pub(crate) fn variant_non_empty_string(
    map: &HashMap<String, zbus::OwnedVariant>,
    key: &str,
) -> Option<String> {
    let trimmed = variant_str(map, key)?.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub(crate) fn variant_object_path(
    map: &HashMap<String, zbus::OwnedVariant>,
    key: &str,
) -> Option<zbus::OwnedObjectPath> {
    let path = <&zbus::ObjectPath<'_>>::try_from(map.get(key)?).ok()?;
    Some(zbus::OwnedObjectPath::from(path.to_owned()))
}

pub(crate) fn variant_object_path_vec(
    map: &HashMap<String, zbus::OwnedVariant>,
    key: &str,
) -> Vec<zbus::OwnedObjectPath> {
    let Some(val) = map.get(key) else {
        return Vec::new();
    };
    let Ok(arr) = <&zbus::Array<'_>>::try_from(val) else {
        return Vec::new();
    };
    arr.inner()
        .iter()
        .filter_map(|elem| <&zbus::ObjectPath<'_>>::try_from(elem).ok())
        .map(|path| zbus::OwnedObjectPath::from(path.to_owned()))
        .collect()
}
