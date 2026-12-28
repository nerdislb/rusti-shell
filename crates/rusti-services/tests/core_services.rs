use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::os::fd::OwnedFd;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusti_core::config::ServicesConfig;
use rusti_services::backlight::{
    BacklightDevice, compute_target_raw, discover_backlight_in, read_backlight_state,
    set_backlight_percent_logind,
};
use rusti_services::logind::{
    InhibitBackend, InhibitorManager, ZbusLogindBackend, execute_session_action,
    run_prepare_for_sleep_watcher,
};
use rusti_services::metrics::{
    CpuSample, compute_cpu_percent, metrics_interval_from_config, parse_proc_meminfo_percent,
    parse_proc_stat_cpu, run_metrics_loop,
};
use rusti_services::{
    BacklightState, InhibitorState, ServiceEvent, ServicesState, SessionAction, SystemMetrics,
};
use rusti_umbriel::UmbrielAction;
use tempfile::TempDir;
use tokio::net::unix::pipe;
use tokio::sync::watch;

#[derive(Debug, Clone, PartialEq, Eq)]
struct InhibitCall {
    what: String,
    who: String,
    why: String,
    mode: String,
}

#[derive(Default)]
struct MockInhibitState {
    calls: Vec<InhibitCall>,
    read_ends: Vec<fs::File>,
    fail_next: Option<String>,
}

#[derive(Clone, Default)]
struct MockInhibitBackend {
    state: Arc<Mutex<MockInhibitState>>,
}

impl MockInhibitBackend {
    fn calls(&self) -> Vec<InhibitCall> {
        self.state.lock().expect("lock mock state").calls.clone()
    }

    fn set_fail_next(&self, msg: &str) {
        self.state.lock().expect("lock mock state").fail_next = Some(msg.to_owned());
    }

    fn pipe_is_open(&self, index: usize) -> bool {
        let guard = self.state.lock().expect("lock mock state");
        let mut buf = [0u8; 1];
        match (&guard.read_ends[index]).read(&mut buf) {
            Err(err) if err.kind() == ErrorKind::WouldBlock => true,
            Ok(0) => false,
            other => panic!("unexpected pipe read result at index {index}: {other:?}"),
        }
    }
}

impl InhibitBackend for MockInhibitBackend {
    async fn inhibit(
        &self,
        what: &'static str,
        who: &'static str,
        why: &'static str,
        mode: &'static str,
    ) -> Result<OwnedFd, String> {
        let mut guard = self.state.lock().expect("lock mock state");
        if let Some(err) = guard.fail_next.take() {
            return Err(err);
        }
        let (tx, rx) = pipe::pipe().expect("create test pipe");
        let write_fd = tx.into_nonblocking_fd().expect("extract write pipe fd");
        let read_file = fs::File::from(rx.into_nonblocking_fd().expect("extract read pipe fd"));
        guard.calls.push(InhibitCall {
            what: what.to_owned(),
            who: who.to_owned(),
            why: why.to_owned(),
            mode: mode.to_owned(),
        });
        guard.read_ends.push(read_file);
        Ok(write_fd)
    }
}

// A concurrent spawn copies the pipe writers until exec closes them (CLOEXEC).
// Keep that interval out of the immediate EOF checks, even with parallel tests.
static PIPE_EOF_GUARD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn docking_does_not_replace_a_timer_or_cancel_an_app_hold() {
    let _guard = PIPE_EOF_GUARD.lock().await;
    let backend = MockInhibitBackend::default();
    let mut m = InhibitorManager::new(backend.clone());
    m.laptop_caffeine(true).await.expect("Desk");
    m.set_caffeine(true, Some(Duration::from_secs(900)))
        .await
        .expect("timer");
    let end = m.state().caffeine_until.expect("deadline");
    for desk in [false, true] {
        m.laptop_caffeine(desk).await.expect("transition");
        assert_eq!(m.state().caffeine_until, Some(end));
        assert!(m.state().caffeine);
    }
    assert!(!m.expire_caffeine(end - Duration::from_secs(1)));
    assert!(m.expire_caffeine(end));
    assert!(!m.state().caffeine);
    m.profile_caffeine(true).await.expect("app");
    m.laptop_caffeine(false).await.expect("Travel");
    assert!(m.state().caffeine_profile_only);
    m.profile_caffeine(false).await.expect("app exit");
    assert!(!m.state().caffeine);
}

#[tokio::test]
async fn timed_caffeine_reuses_fd_and_cancels_on_override() {
    let _guard = PIPE_EOF_GUARD.lock().await;
    let backend = MockInhibitBackend::default();
    let mut manager = InhibitorManager::new(backend.clone());
    let minutes = Some(Duration::from_secs(900));
    manager.set_caffeine(true, minutes).await.expect("start");
    let first = manager.state().caffeine_until.expect("expiry");
    manager
        .set_caffeine(true, Some(Duration::from_secs(3600)))
        .await
        .expect("extend");
    assert!(!manager.expire_caffeine(first));
    assert_eq!(backend.calls().len(), 1);
    let end = manager.state().caffeine_until.expect("extended expiry");
    manager.set_caffeine(true, None).await.expect("indefinite");
    assert!(!manager.expire_caffeine(end));
    assert!(backend.pipe_is_open(0));
    manager.set_caffeine(true, minutes).await.expect("arm");
    manager.toggle_caffeine().await.expect("off");
    assert!(manager.state().caffeine_until.is_none());
    manager.set_caffeine(true, minutes).await.expect("rearm");
    assert!(manager.expire_caffeine(manager.state().caffeine_until.expect("deadline")));
    assert!(!backend.pipe_is_open(1));
}

#[tokio::test]
async fn test_inhibitor_manager_acquires_and_drops_fds_on_toggle_and_drop() {
    let _guard = PIPE_EOF_GUARD.lock().await;
    let backend = MockInhibitBackend::default();
    let mut manager = InhibitorManager::new(backend.clone());

    assert_eq!(
        manager.state(),
        InhibitorState {
            caffeine_profile_only: false,
            caffeine_until: None,
            caffeine: false,
            lid_awake: false,
        }
    );

    // Backend error leaves state untouched.
    backend.set_fail_next("logind unavailable");
    assert!(manager.toggle_caffeine().await.is_err());
    assert!(!manager.state().caffeine);

    // Toggle Caffeine ON: holds write-end FD open with expected logind args.
    assert!(manager.toggle_caffeine().await.expect("enable caffeine"));
    assert_eq!(
        manager.state(),
        InhibitorState {
            caffeine_profile_only: false,
            caffeine_until: None,
            caffeine: true,
            lid_awake: false,
        }
    );
    assert_eq!(
        backend.calls(),
        vec![InhibitCall {
            what: "idle".to_owned(),
            who: "rusti".to_owned(),
            why: "Caffeine".to_owned(),
            mode: "block".to_owned(),
        }]
    );
    assert!(
        backend.pipe_is_open(0),
        "caffeine FD must stay open while active"
    );

    // Toggle Caffeine OFF: closes FD immediately (read end hits EOF).
    assert!(!manager.toggle_caffeine().await.expect("disable caffeine"));
    assert!(!manager.state().caffeine);
    assert!(
        !backend.pipe_is_open(0),
        "caffeine FD must close immediately on toggle off"
    );

    // Toggle Lid-Awake ON and Caffeine ON simultaneously.
    assert!(manager.toggle_lid_awake().await.expect("enable lid-awake"));
    assert!(manager.toggle_caffeine().await.expect("re-enable caffeine"));
    assert_eq!(
        manager.state(),
        InhibitorState {
            caffeine_profile_only: false,
            caffeine_until: None,
            caffeine: true,
            lid_awake: true,
        }
    );
    let calls = backend.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(
        calls[1],
        InhibitCall {
            what: "handle-lid-switch:sleep".to_owned(),
            who: "rusti".to_owned(),
            why: "Lid awake".to_owned(),
            mode: "block".to_owned(),
        }
    );
    assert!(
        backend.pipe_is_open(1),
        "lid-awake FD must stay open while active"
    );
    assert!(
        backend.pipe_is_open(2),
        "second caffeine FD must stay open while active"
    );

    // Dropping InhibitorManager must close all held FDs cleanly.
    drop(manager);
    assert!(
        !backend.pipe_is_open(1),
        "lid-awake FD must close when InhibitorManager drops"
    );
    assert!(
        !backend.pipe_is_open(2),
        "caffeine FD must close when InhibitorManager drops"
    );
}

#[test]
fn test_backlight_discovery_returns_none_when_absent_and_scales_percentages() {
    // Missing directory and empty directory both degrade cleanly to None.
    assert!(discover_backlight_in(Path::new("/nonexistent/rusti/backlight")).is_none());

    let empty = TempDir::new().expect("tempdir");
    assert!(discover_backlight_in(empty.path()).is_none());

    // Intel backlight with actual_brightness + max_brightness -> 50%.
    let intel_root = TempDir::new().expect("tempdir");
    let intel_dir = intel_root.path().join("intel_backlight");
    fs::create_dir(&intel_dir).expect("create intel_backlight");
    fs::write(intel_dir.join("actual_brightness"), "60000\n").expect("write actual");
    fs::write(intel_dir.join("max_brightness"), "120000\n").expect("write max");

    // Add lower-priority devices alongside intel_backlight to verify preference order.
    let acpi_dir = intel_root.path().join("acpi_video0");
    fs::create_dir(&acpi_dir).expect("create acpi_video0");
    fs::write(acpi_dir.join("brightness"), "50\n").expect("write brightness");
    fs::write(acpi_dir.join("max_brightness"), "100\n").expect("write max");

    let amd_dir = intel_root.path().join("amdgpu_bl0");
    fs::create_dir(&amd_dir).expect("create amdgpu_bl0");
    fs::write(amd_dir.join("brightness"), "128\n").expect("write brightness");
    fs::write(amd_dir.join("max_brightness"), "255\n").expect("write max");

    let discovered = discover_backlight_in(intel_root.path()).expect("discover intel_backlight");
    assert_eq!(discovered.name, "intel_backlight");
    let state = read_backlight_state(&discovered).expect("read intel state");
    assert_eq!(
        state,
        BacklightState {
            device: "intel_backlight".to_owned(),
            raw: 60000,
            max: 120000,
            percent: 50,
        }
    );

    // Without intel_backlight, amdgpu_bl* is preferred over generic entries and falls back to `brightness`.
    fs::remove_dir_all(&intel_dir).expect("remove intel_backlight");
    let amd = discover_backlight_in(intel_root.path()).expect("discover amdgpu_bl0");
    assert_eq!(amd.name, "amdgpu_bl0");
    let amd_state = read_backlight_state(&amd).expect("read amd state");
    assert_eq!(amd_state.percent, 50);

    // Symlinked sysfs entries (matching real /sys/class/backlight/*) are followed and discovered.
    let target_root = TempDir::new().expect("tempdir");
    let target_dir = target_root.path().join("real_intel_backlight");
    fs::create_dir(&target_dir).expect("create target dir");
    fs::write(target_dir.join("actual_brightness"), "30000\n").expect("write actual");
    fs::write(target_dir.join("max_brightness"), "100000\n").expect("write max");
    let symlink_root = TempDir::new().expect("tempdir");
    symlink(&target_dir, symlink_root.path().join("intel_backlight")).expect("create symlink");
    let linked = discover_backlight_in(symlink_root.path()).expect("discover symlinked backlight");
    assert_eq!(linked.name, "intel_backlight");
    assert_eq!(
        read_backlight_state(&linked)
            .expect("read symlinked state")
            .percent,
        30
    );

    // max_brightness == 0 must return None without divide-by-zero in both discovery and reading.
    let zero_root = TempDir::new().expect("tempdir");
    let zero_dir = zero_root.path().join("intel_backlight");
    fs::create_dir(&zero_dir).expect("create zero dir");
    fs::write(zero_dir.join("actual_brightness"), "10\n").expect("write actual");
    fs::write(zero_dir.join("max_brightness"), "0\n").expect("write zero max");
    assert!(discover_backlight_in(zero_root.path()).is_none());
    let zero_dev = BacklightDevice {
        name: "intel_backlight".to_owned(),
        path: zero_dir,
    };
    assert!(read_backlight_state(&zero_dev).is_none());

    // Target scaling clamps safely >= 1 so 1% never blanks the panel accidentally.
    assert!(compute_target_raw(120000, 1) >= 1);
    assert_eq!(compute_target_raw(120000, 1), 1200);
    assert_eq!(compute_target_raw(120000, 0), 1200);
    assert_eq!(compute_target_raw(10, 1), 1);
    assert_eq!(compute_target_raw(120000, 50), 60000);
    assert_eq!(compute_target_raw(120000, 100), 120000);
    assert_eq!(compute_target_raw(120000, 200), 120000);
    assert_eq!(compute_target_raw(0, 50), 0);
}

#[test]
fn test_backlight_prefers_brightness_over_dpms_zero_actual_brightness() {
    let root = TempDir::new().expect("tempdir");
    let dev_dir = root.path().join("intel_backlight");
    fs::create_dir(&dev_dir).expect("create intel_backlight");
    fs::write(dev_dir.join("brightness"), "88800\n").expect("write brightness");
    fs::write(dev_dir.join("actual_brightness"), "0\n").expect("write actual_brightness");
    fs::write(dev_dir.join("max_brightness"), "120000\n").expect("write max_brightness");

    let dev = discover_backlight_in(root.path()).expect("discover intel_backlight");
    let state = read_backlight_state(&dev).expect("read dpms-off backlight state");
    assert_eq!(
        state,
        BacklightState {
            device: "intel_backlight".to_owned(),
            raw: 88800,
            max: 120000,
            percent: 74,
        }
    );
}

#[test]
fn test_proc_stat_and_meminfo_parsers_handle_deltas_and_malformed_input() {
    let stat_t0 = "\
cpu  1000 100 400 8000 500 0 0 0 0 0
cpu0 500 50 200 4000 250 0 0 0 0 0
";
    let stat_t1 = "\
cpu  1040 100 410 8040 510 0 0 0 0 0
cpu0 520 50 205 4020 255 0 0 0 0 0
";
    let s0 = parse_proc_stat_cpu(stat_t0).expect("parse t0");
    let s1 = parse_proc_stat_cpu(stat_t1).expect("parse t1");
    assert_eq!(
        s0,
        CpuSample {
            total: 10000,
            idle: 8500
        }
    );
    assert_eq!(
        s1,
        CpuSample {
            total: 10100,
            idle: 8550
        }
    );
    assert_eq!(compute_cpu_percent(s0, s1), 50);

    // Zero delta and counter wrap/regressions never panic or divide by zero.
    assert_eq!(compute_cpu_percent(s1, s1), 0);
    assert_eq!(compute_cpu_percent(s1, s0), 0);
    assert_eq!(
        compute_cpu_percent(
            CpuSample {
                total: 1000,
                idle: 900
            },
            CpuSample {
                total: 1050,
                idle: 850
            },
        ),
        100
    );
    assert_eq!(
        compute_cpu_percent(
            CpuSample {
                total: 1000,
                idle: 500
            },
            CpuSample {
                total: 1010,
                idle: 600
            },
        ),
        0
    );

    // Malformed /proc/stat inputs return None.
    assert!(parse_proc_stat_cpu("").is_none());
    assert!(parse_proc_stat_cpu("cpu0 1 2 3 4 5\n").is_none());
    assert!(parse_proc_stat_cpu("cpu 1 2 3\n").is_none());
    assert!(parse_proc_stat_cpu("cpu 10 20 bad 40\n").is_none());

    // /proc/meminfo MemAvailable percentage.
    let meminfo = "\
MemTotal:       16000000 kB
MemFree:         2000000 kB
MemAvailable:    4000000 kB
Buffers:          500000 kB
";
    assert_eq!(parse_proc_meminfo_percent(meminfo), Some(75));

    let meminfo_over_avail = "\
MemTotal:       10000 kB
MemAvailable:   12000 kB
";
    assert_eq!(parse_proc_meminfo_percent(meminfo_over_avail), Some(0));

    // Malformed /proc/meminfo inputs return None.
    assert!(parse_proc_meminfo_percent("").is_none());
    assert!(parse_proc_meminfo_percent("MemTotal: 0 kB\nMemAvailable: 0 kB\n").is_none());
    assert!(parse_proc_meminfo_percent("MemTotal: 1000 kB\n").is_none());
    assert!(parse_proc_meminfo_percent("MemAvailable: 500 kB\n").is_none());
    assert!(parse_proc_meminfo_percent("MemTotal: abc kB\nMemAvailable: 500 kB\n").is_none());
}

#[tokio::test]
async fn test_metrics_loop_pauses_when_inactive_and_emits_when_active() {
    let (active_tx, active_rx) = watch::channel(false);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (event_tx, event_rx) = async_channel::bounded(16);

    let handle = tokio::spawn(run_metrics_loop(
        Duration::from_millis(50),
        active_rx,
        event_tx,
        shutdown_rx,
    ));

    // Inactive for 200 ms -> zero events emitted.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        event_rx.try_recv().is_err(),
        "metrics loop must emit zero events while inactive"
    );

    // Flip active -> ServiceEvent::Metrics arrives promptly.
    active_tx.send(true).expect("activate metrics");
    let first = tokio::time::timeout(Duration::from_millis(300), event_rx.recv())
        .await
        .expect("timed out waiting for metrics event")
        .expect("metrics channel closed");
    match first {
        ServiceEvent::Metrics(metrics) => {
            assert!(metrics.cpu_percent <= 100);
            assert!(metrics.mem_percent <= 100);
        }
        other => panic!("expected ServiceEvent::Metrics, got {other:?}"),
    }

    // Flip back to inactive -> emissions stop cleanly.
    active_tx.send(false).expect("pause metrics");
    tokio::time::sleep(Duration::from_millis(30)).await;
    while event_rx.try_recv().is_ok() {}

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        event_rx.try_recv().is_err(),
        "metrics loop must stop emitting after flipping inactive"
    );

    // Shutdown exits promptly.
    shutdown_tx.send(true).expect("signal shutdown");
    tokio::time::timeout(Duration::from_millis(300), handle)
        .await
        .expect("metrics loop did not exit promptly on shutdown")
        .expect("metrics task panicked");
}

#[tokio::test]
async fn test_metrics_loop_zero_interval_guard_and_config_helper() {
    let cfg = ServicesConfig {
        metrics_interval_secs: 0,
        ..ServicesConfig::default()
    };
    assert_eq!(
        metrics_interval_from_config(&cfg),
        Duration::from_millis(50)
    );

    let (_active_tx, active_rx) = watch::channel(true);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (event_tx, event_rx) = async_channel::bounded(8);

    // Zero duration must not panic tokio::time::interval.
    let handle = tokio::spawn(run_metrics_loop(
        Duration::ZERO,
        active_rx,
        event_tx,
        shutdown_rx,
    ));

    let evt = tokio::time::timeout(Duration::from_millis(300), event_rx.recv())
        .await
        .expect("expected metrics event with clamped zero interval")
        .expect("metrics channel open");
    assert!(matches!(evt, ServiceEvent::Metrics(_)));

    shutdown_tx.send(true).expect("shutdown");
    tokio::time::timeout(Duration::from_millis(300), handle)
        .await
        .expect("prompt shutdown")
        .expect("task join");
}

#[tokio::test]
async fn test_metrics_loop_delays_first_cpu_sample_for_non_degenerate_window() {
    let (active_tx, active_rx) = watch::channel(false);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (event_tx, event_rx) = async_channel::bounded(8);

    let handle = tokio::spawn(run_metrics_loop(
        Duration::from_secs(4),
        active_rx,
        event_tx,
        shutdown_rx,
    ));

    tokio::time::sleep(Duration::from_millis(20)).await;
    let activated_at = Instant::now();
    active_tx.send(true).expect("activate metrics");

    let evt = tokio::time::timeout(Duration::from_millis(800), event_rx.recv())
        .await
        .expect("timed out waiting for first metrics sample")
        .expect("metrics channel open");
    let elapsed = activated_at.elapsed();

    assert!(matches!(evt, ServiceEvent::Metrics(_)));
    assert!(
        elapsed >= Duration::from_millis(200) && elapsed <= Duration::from_millis(800),
        "first metrics sample must span a non-degenerate sampling window (200..=800 ms), got {elapsed:?}"
    );

    shutdown_tx.send(true).expect("shutdown");
    tokio::time::timeout(Duration::from_millis(300), handle)
        .await
        .expect("prompt shutdown")
        .expect("task join");
}

#[tokio::test]
async fn test_execute_session_action_routes_lock_logout_and_guards_empty_or_missing_bus() {
    let (umbriel_tx, umbriel_rx) = async_channel::bounded(8);

    execute_session_action(SessionAction::Lock, None, &umbriel_tx, "  swaylock -f  ")
        .await
        .expect("lock dispatches spawn");
    assert_eq!(
        umbriel_rx.try_recv().expect("spawn action"),
        UmbrielAction::Spawn {
            command: "swaylock -f".to_owned(),
        }
    );

    assert!(
        execute_session_action(SessionAction::Lock, None, &umbriel_tx, "   ")
            .await
            .is_err(),
        "empty lock command must be rejected"
    );

    execute_session_action(SessionAction::Logout, None, &umbriel_tx, "swaylock -f")
        .await
        .expect("logout dispatches session-quit");
    assert_eq!(
        umbriel_rx.try_recv().expect("session quit action"),
        UmbrielAction::SessionQuit
    );

    for power_action in [
        SessionAction::Suspend,
        SessionAction::Reboot,
        SessionAction::PowerOff,
    ] {
        assert!(
            execute_session_action(power_action, None, &umbriel_tx, "swaylock -f")
                .await
                .is_err(),
            "{power_action:?} without system D-Bus connection must return Err"
        );
    }
}

#[test]
fn test_services_state_apply_event_tracks_changes() {
    let mut state = ServicesState::default();
    let metrics = SystemMetrics {
        cpu_percent: 24,
        mem_percent: 61,
        ..Default::default()
    };
    assert!(state.apply_event(ServiceEvent::Metrics(metrics)));
    assert!(!state.apply_event(ServiceEvent::Metrics(metrics)));
    assert_eq!(state.metrics, metrics);

    let inhibitors = InhibitorState {
        caffeine_profile_only: false,
        caffeine_until: None,
        caffeine: true,
        lid_awake: false,
    };
    assert!(state.apply_event(ServiceEvent::Inhibitors(inhibitors)));
    assert_eq!(state.inhibitors, inhibitors);

    // ResumedFromSleep is a stateless notification and does not mutate snapshot fields.
    assert!(!state.apply_event(ServiceEvent::ResumedFromSleep));
}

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

#[derive(Default)]
struct MockLogindRecorder {
    inhibit_calls: Vec<InhibitCall>,
    inhibit_read_ends: Vec<fs::File>,
    power_calls: Vec<(String, bool)>,
    brightness_calls: Vec<(String, String, u32)>,
}

struct MockLogindManager {
    recorder: Arc<Mutex<MockLogindRecorder>>,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl MockLogindManager {
    #[zbus(name = "Inhibit")]
    fn inhibit(
        &self,
        what: &str,
        who: &str,
        why: &str,
        mode: &str,
    ) -> zbus::fdo::Result<zbus::OwnedFd> {
        let (tx, rx) =
            pipe::pipe().map_err(|err| zbus::fdo::Error::Failed(format!("pipe failed: {err}")))?;
        let write_fd = tx
            .into_nonblocking_fd()
            .map_err(|err| zbus::fdo::Error::Failed(format!("write fd failed: {err}")))?;
        let read_file = fs::File::from(
            rx.into_nonblocking_fd()
                .map_err(|err| zbus::fdo::Error::Failed(format!("read fd failed: {err}")))?,
        );
        let mut guard = self.recorder.lock().expect("lock recorder");
        guard.inhibit_calls.push(InhibitCall {
            what: what.to_owned(),
            who: who.to_owned(),
            why: why.to_owned(),
            mode: mode.to_owned(),
        });
        guard.inhibit_read_ends.push(read_file);
        Ok(zbus::OwnedFd::from(write_fd))
    }

    #[zbus(name = "Suspend")]
    fn suspend(&self, interactive: bool) -> zbus::fdo::Result<()> {
        self.recorder
            .lock()
            .expect("lock recorder")
            .power_calls
            .push(("Suspend".to_owned(), interactive));
        Ok(())
    }

    #[zbus(name = "Reboot")]
    fn reboot(&self, interactive: bool) -> zbus::fdo::Result<()> {
        self.recorder
            .lock()
            .expect("lock recorder")
            .power_calls
            .push(("Reboot".to_owned(), interactive));
        Ok(())
    }

    #[zbus(name = "PowerOff")]
    fn power_off(&self, interactive: bool) -> zbus::fdo::Result<()> {
        self.recorder
            .lock()
            .expect("lock recorder")
            .power_calls
            .push(("PowerOff".to_owned(), interactive));
        Ok(())
    }

    #[zbus(signal, name = "PrepareForSleep")]
    async fn prepare_for_sleep(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        start: bool,
    ) -> zbus::Result<()>;
}

struct MockLogindSession {
    recorder: Arc<Mutex<MockLogindRecorder>>,
}

#[zbus::interface(name = "org.freedesktop.login1.Session")]
impl MockLogindSession {
    #[zbus(name = "SetBrightness")]
    fn set_brightness(
        &self,
        subsystem: &str,
        name: &str,
        brightness: u32,
    ) -> zbus::fdo::Result<()> {
        self.recorder
            .lock()
            .expect("lock recorder")
            .brightness_calls
            .push((subsystem.to_owned(), name.to_owned(), brightness));
        Ok(())
    }
}

#[tokio::test]
async fn test_logind_zbus_inhibit_prepare_for_sleep_session_and_backlight_on_private_bus() {
    let bus = {
        let _guard = PIPE_EOF_GUARD.lock().await;
        PrivateDbus::start()
    };
    let recorder = Arc::new(Mutex::new(MockLogindRecorder::default()));

    let server_conn = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.freedesktop.login1")
        .serve_at(
            "/org/freedesktop/login1",
            MockLogindManager {
                recorder: Arc::clone(&recorder),
            },
        )
        .serve_at(
            "/org/freedesktop/login1/session/auto",
            MockLogindSession {
                recorder: Arc::clone(&recorder),
            },
        )
        .build()
        .await
        .expect("connect mock logind server");

    let client_conn = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("connect test client");

    // 1. ZbusLogindBackend transfers a real Unix FD over D-Bus and closes it on toggle off.
    let mut inhibitors = InhibitorManager::new(ZbusLogindBackend::new(client_conn.clone()));
    assert!(
        inhibitors
            .toggle_caffeine()
            .await
            .expect("dbus caffeine on")
    );
    {
        let guard = recorder.lock().expect("lock recorder");
        assert_eq!(guard.inhibit_calls.len(), 1);
        assert_eq!(guard.inhibit_calls[0].what, "idle");
        let mut buf = [0u8; 1];
        assert_eq!(
            (&guard.inhibit_read_ends[0])
                .read(&mut buf)
                .expect_err("pipe write end must remain open")
                .kind(),
            ErrorKind::WouldBlock
        );
    }
    assert!(
        !inhibitors
            .toggle_caffeine()
            .await
            .expect("dbus caffeine off")
    );
    {
        let guard = recorder.lock().expect("lock recorder");
        let mut buf = [0u8; 1];
        assert_eq!(
            (&guard.inhibit_read_ends[0])
                .read(&mut buf)
                .expect("pipe should hit EOF after fd drop"),
            0
        );
    }

    // 2. PrepareForSleep(true) is ignored; PrepareForSleep(false) emits ResumedFromSleep.
    let (event_tx, event_rx) = async_channel::bounded(8);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let watcher_handle = tokio::spawn(run_prepare_for_sleep_watcher(
        client_conn.clone(),
        event_tx,
        shutdown_rx,
    ));

    // Give the watcher a brief moment to register its D-Bus match rule before emitting signals.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let iface_ref = server_conn
        .object_server()
        .interface::<_, MockLogindManager>("/org/freedesktop/login1")
        .await
        .expect("resolve mock logind interface");

    MockLogindManager::prepare_for_sleep(iface_ref.signal_emitter(), true)
        .await
        .expect("emit PrepareForSleep(true)");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        event_rx.try_recv().is_err(),
        "PrepareForSleep(true) must not emit ResumedFromSleep"
    );

    MockLogindManager::prepare_for_sleep(iface_ref.signal_emitter(), false)
        .await
        .expect("emit PrepareForSleep(false)");
    let resumed = tokio::time::timeout(Duration::from_millis(500), event_rx.recv())
        .await
        .expect("timed out waiting for ResumedFromSleep")
        .expect("event channel open");
    assert_eq!(resumed, ServiceEvent::ResumedFromSleep);

    shutdown_tx.send(true).expect("shutdown sleep watcher");
    tokio::time::timeout(Duration::from_millis(500), watcher_handle)
        .await
        .expect("sleep watcher did not shut down promptly")
        .expect("sleep watcher task panicked");

    // 3. Session power actions invoke logind non-interactively.
    let (umbriel_tx, _umbriel_rx) = async_channel::bounded(4);
    for action in [
        SessionAction::Suspend,
        SessionAction::Reboot,
        SessionAction::PowerOff,
    ] {
        execute_session_action(action, Some(&client_conn), &umbriel_tx, "swaylock -f")
            .await
            .expect("session power action over mock logind");
    }
    assert_eq!(
        recorder.lock().expect("lock recorder").power_calls,
        vec![
            ("Suspend".to_owned(), false),
            ("Reboot".to_owned(), false),
            ("PowerOff".to_owned(), false),
        ]
    );

    // 4. Backlight SetBrightness scales percentage and calls logind Session interface.
    let bl_dir = TempDir::new().expect("create backlight tempdir");
    let dev_dir = bl_dir.path().join("intel_backlight");
    fs::create_dir(&dev_dir).expect("create intel_backlight");
    fs::write(dev_dir.join("max_brightness"), "120000\n").expect("write max_brightness");
    let dev = BacklightDevice {
        name: "intel_backlight".to_owned(),
        path: dev_dir,
    };
    set_backlight_percent_logind(&client_conn, &dev, 50)
        .await
        .expect("set brightness over mock logind");
    assert_eq!(
        recorder.lock().expect("lock recorder").brightness_calls,
        vec![("backlight".to_owned(), "intel_backlight".to_owned(), 60000)]
    );
}

#[tokio::test]
async fn profile_idle_hold_keeps_manual_locks_and_timer_ownership() {
    let _guard = PIPE_EOF_GUARD.lock().await;
    let backend = MockInhibitBackend::default();
    let mut m = InhibitorManager::new(backend.clone());
    m.set_caffeine(true, Some(Duration::from_secs(60)))
        .await
        .expect("timer");
    let end = m.state().caffeine_until.expect("deadline");
    m.profile_caffeine(true).await.expect("start");
    assert_eq!(m.state().caffeine_until, Some(end));
    assert!(!m.state().caffeine_profile_only);
    assert!(m.expire_caffeine(end));
    assert!(m.state().caffeine && backend.pipe_is_open(0));
    assert!(m.state().caffeine_profile_only);
    m.profile_caffeine(false).await.expect("end");
    assert!(!m.state().caffeine);
    m.profile_caffeine(true).await.expect("start");
    assert!(m.state().caffeine_profile_only);
    assert!(!m.toggle_caffeine().await.expect("manual off"));
    assert!(!m.state().caffeine_profile_only);
    m.profile_caffeine(false).await.expect("end");
    assert!(!m.state().caffeine);
    m.set_caffeine(true, None).await.expect("manual on");
    m.profile_caffeine(true).await.expect("start");
    assert!(!m.state().caffeine_profile_only);
    m.profile_caffeine(false).await.expect("end");
    assert!(m.state().caffeine);
    m.toggle_caffeine().await.expect("stop");
    backend.set_fail_next("unavailable");
    assert!(m.profile_caffeine(true).await.is_err());
    assert!(!m.state().caffeine);
}
