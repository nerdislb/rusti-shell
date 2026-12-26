use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusti_services::audio::{
    AudioSync, apply_audio_command, clamp_adjusted_volume, execute_audio_command_with_program,
    parse_pactl_mute_output, parse_pactl_sink_inputs_json, parse_pactl_sinks_json,
    parse_pactl_subscribe_event, run_audio_watcher, run_audio_watcher_with_program_and_sync,
    run_child_event_watcher,
};
use rusti_services::backlight::{
    BacklightDevice, apply_brightness_command, apply_brightness_delta, discover_backlight_from_env,
    read_backlight_state,
};
use rusti_services::bluetooth::{run_bluetooth_watcher, set_bluetooth_powered};
use rusti_services::mpris::{
    apply_mpris_capabilities, extract_mpris_media, run_mpris_watcher, send_mpris_command,
};
use rusti_services::network::{run_network_watcher, set_wifi_enabled};
use rusti_services::power::{classify_upower_state, project_upower_battery, run_power_watcher};
use rusti_services::power_profiles::{
    project_power_profiles, run_power_profiles_watcher, set_power_profile,
};
use rusti_services::{
    AudioSink, AudioState, AudioStream, BacklightState, BatteryState, BatteryStatus,
    BluetoothDevice, BluetoothDeviceKind, BluetoothState, MediaState, NetworkKind, NetworkState,
    PlaybackStatus, PowerProfile, PowerProfilesState, ServiceCommand, ServiceEvent,
};
use tempfile::TempDir;
use tokio::sync::{mpsc, watch};
use zbus::fdo::ManagedObjects;
use zbus::names::OwnedInterfaceName;
use zbus::{OwnedObjectPath, OwnedVariant, Str, Variant};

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

#[test]
fn test_parse_pactl_sinks_json_extracts_default_sink_volume_mute_and_sink_list() {
    let fixture = r#"[
        {
            "index": 54,
            "state": "SUSPENDED",
            "name": "alsa_output.pci-0000_00_1f.3.analog-stereo",
            "description": "Built-in Audio Analog Stereo",
            "mute": false,
            "volume": {
                "front-left": {"value": 22282, "value_percent": "34%", "db": "-28.11 dB"},
                "front-right": {"value": 23593, "value_percent": "36%", "db": "-26.62 dB"}
            }
        },
        {
            "index": 61,
            "state": "IDLE",
            "name": "bluez_output.AA_BB_CC_DD_EE_FF.1",
            "description": "Studio Headphones",
            "mute": true,
            "volume": {
                "front-left": {"value": 45875, "value_percent": "70%", "db": "-9.29 dB"},
                "front-right": {"value": 45875, "value_percent": "70%", "db": "-9.29 dB"}
            }
        }
    ]"#;

    let state = parse_pactl_sinks_json(fixture, "alsa_output.pci-0000_00_1f.3.analog-stereo\n")
        .expect("parse fixture with first sink as default");
    assert_eq!(
        state,
        AudioState {
            default_sink: "alsa_output.pci-0000_00_1f.3.analog-stereo".to_owned(),
            volume_percent: 35,
            muted: false,
            mic_muted: None,
            sinks: vec![
                AudioSink {
                    index: 54,
                    name: "alsa_output.pci-0000_00_1f.3.analog-stereo".to_owned(),
                    description: "Built-in Audio Analog Stereo".to_owned(),
                    is_default: true,
                },
                AudioSink {
                    index: 61,
                    name: "bluez_output.AA_BB_CC_DD_EE_FF.1".to_owned(),
                    description: "Studio Headphones".to_owned(),
                    is_default: false,
                },
            ],
            streams: Vec::new(),
        }
    );

    // Selecting the second (muted) sink flips volume, muted flag, and default marker.
    let bt_state = parse_pactl_sinks_json(fixture, "bluez_output.AA_BB_CC_DD_EE_FF.1")
        .expect("parse fixture with second sink as default");
    assert_eq!(bt_state.default_sink, "bluez_output.AA_BB_CC_DD_EE_FF.1");
    assert_eq!(bt_state.volume_percent, 70);
    assert!(bt_state.muted);
    assert!(!bt_state.sinks[0].is_default);
    assert!(bt_state.sinks[1].is_default);

    // Unknown/empty default sink falls back to the first sink cleanly.
    let fallback = parse_pactl_sinks_json(fixture, "nonexistent_sink").expect("fallback to first");
    assert_eq!(
        fallback.default_sink,
        "alsa_output.pci-0000_00_1f.3.analog-stereo"
    );
    assert!(fallback.sinks[0].is_default);

    // Empty volume map and JSON null fields degrade cleanly to 0% without panicking.
    let empty_vol =
        r#"[{"index": 1, "name": "null", "description": null, "mute": null, "volume": {}}]"#;
    let parsed_empty_vol = parse_pactl_sinks_json(empty_vol, "null").expect("empty volume map");
    assert_eq!(parsed_empty_vol.volume_percent, 0);
    assert!(!parsed_empty_vol.muted);
    assert_eq!(parsed_empty_vol.sinks[0].description, "null");

    // Malformed JSON returns Err.
    assert!(parse_pactl_sinks_json("{not json", "").is_err());

    // Source mute parsing under LC_ALL=C.
    assert_eq!(parse_pactl_mute_output("Mute: yes\n"), Some(true));
    assert_eq!(parse_pactl_mute_output("Mute: no\n"), Some(false));
    assert_eq!(parse_pactl_mute_output("unexpected"), None);

    // Volume adjustment clamping enforces 0..=max_volume_percent strictly.
    assert_eq!(clamp_adjusted_volume(95, 10, 100), 100);
    assert_eq!(clamp_adjusted_volume(95, 10, 150), 105);
    assert_eq!(clamp_adjusted_volume(5, -20, 100), 0);
    assert_eq!(clamp_adjusted_volume(140, 25, 150), 150);
    assert_eq!(clamp_adjusted_volume(120, -5, 100), 100);
}

#[test]
fn test_parse_pactl_sink_inputs_json_sanitizes_filters_and_sorts_streams() {
    let fixture = r#"[
        {
            "index": 82,
            "sink": 61,
            "mute": false,
            "has_volume": true,
            "volume_writable": true,
            "volume": {
                "front-left": {"value": 45875, "value_percent": "70%"},
                "front-right": {"value": 45875, "value_percent": "72%"}
            },
            "properties": {
                "application.name": "  Spot\u202eify\n ",
                "media.name": "spotify",
                "application.process.id": 4321
            }
        },
        {
            "index": 77,
            "sink": 54,
            "mute": true,
            "volume": {
                "front-left": {"value": 32768, "value_percent": "50%"}
            },
            "properties": {
                "application.name": "Firefox",
                "media.name": "Podcast\tEpisode"
            }
        },
        {
            "index": 91,
            "sink": 54,
            "mute": false,
            "has_volume": false,
            "volume": {},
            "properties": {"application.name": "Passthrough"}
        },
        {
            "index": 92,
            "sink": 54,
            "mute": false,
            "volume_writable": false,
            "volume": {},
            "properties": {"application.name": "LockedStream"}
        },
        {
            "index": 99,
            "sink": null,
            "mute": null,
            "volume": {},
            "properties": {}
        }
    ]"#;

    let streams = parse_pactl_sink_inputs_json(fixture).expect("parse sink-inputs");
    assert_eq!(
        streams,
        vec![
            AudioStream {
                index: 77,
                app_name: "Firefox".to_owned(),
                media_name: Some("Podcast Episode".to_owned()),
                sink_index: Some(54),
                volume_percent: 50,
                muted: true,
            },
            AudioStream {
                index: 82,
                app_name: "Spotify".to_owned(),
                media_name: None, // identical case-insensitively to app_name
                sink_index: Some(61),
                volume_percent: 71,
                muted: false,
            },
            AudioStream {
                index: 99,
                app_name: "Stream #99".to_owned(),
                media_name: None,
                sink_index: None,
                volume_percent: 0,
                muted: false,
            },
        ]
    );
    assert!(parse_pactl_sink_inputs_json("{bad").is_err());
}

#[test]
fn test_parse_pactl_subscribe_event_filters_relevant_audio_events() {
    assert!(parse_pactl_subscribe_event("Event 'change' on sink #54"));
    assert!(parse_pactl_subscribe_event("Event 'new' on sink #55"));
    assert!(parse_pactl_subscribe_event("Event 'remove' on sink #55"));
    assert!(parse_pactl_subscribe_event(
        "Event 'change' on sink-input #77"
    ));
    assert!(parse_pactl_subscribe_event("Event 'new' on sink-input #78"));
    assert!(parse_pactl_subscribe_event(
        "Event 'remove' on sink-input #78"
    ));
    assert!(parse_pactl_subscribe_event("Event 'change' on server #0"));
    assert!(parse_pactl_subscribe_event("Event 'change' on source #12"));
    assert!(parse_pactl_subscribe_event("Event 'new' on source #13"));

    assert!(!parse_pactl_subscribe_event(
        "Event 'change' on source-output #9"
    ));
    assert!(!parse_pactl_subscribe_event("Event 'new' on client #42"));
    assert!(!parse_pactl_subscribe_event("Event 'remove' on module #3"));
    assert!(!parse_pactl_subscribe_event(""));
    assert!(!parse_pactl_subscribe_event("random noise"));
}

#[tokio::test]
async fn audio_per_app_controls_handle_disappearing_streams_unplugged_outputs_and_never_auto_reroute()
 {
    const FIXTURE: &str = "RUSTI_AUDIO_PER_APP_TEST";
    if std::env::var_os(FIXTURE).is_none() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().expect("audio per-app fixture");
        let pactl = dir.path().join("pactl");
        let log_file = dir.path().join("pactl.log");
        let mode_file = dir.path().join("mode");
        fs::write(&mode_file, "initial").expect("write mode");
        fs::write(
            &pactl,
            format!(
                r#"#!/bin/sh
echo "$*" >> "{log}"
read -r mode < "{mode}"
case "$1" in
    subscribe)
        echo "unplugged" > "{mode}"
        : > "{ready}"
        echo "Event 'remove' on sink-input #88"
        echo "Event 'remove' on sink #61"
        exec /usr/bin/sleep 10
        ;;
    --format=json)
        if [ "$3" = "sinks" ]; then
            if [ "$mode" = "unplugged" ]; then
                echo '[{{"index":54,"name":"alsa_output.main","description":"Speakers","mute":false,"volume":{{"front-left":{{"value_percent":"40%"}}}}}}]'
            else
                echo '[{{"index":54,"name":"alsa_output.main","description":"Speakers","mute":false,"volume":{{"front-left":{{"value_percent":"40%"}}}}}},{{"index":61,"name":"bluez_output.headset","description":"Studio Headset","mute":false,"volume":{{"front-left":{{"value_percent":"60%"}}}}}}]'
            fi
        elif [ "$3" = "sink-inputs" ]; then
            if [ "$mode" = "stream_gone" ] || [ "$mode" = "unplugged" ]; then
                echo '[{{"index":77,"sink":54,"mute":false,"volume":{{"front-left":{{"value_percent":"120%"}}}},"properties":{{"application.name":"Firefox"}}}}]'
            else
                echo '[{{"index":77,"sink":54,"mute":false,"volume":{{"front-left":{{"value_percent":"65%"}}}},"properties":{{"application.name":"Firefox"}}}},{{"index":88,"sink":61,"mute":false,"volume":{{"front-left":{{"value_percent":"50%"}}}},"properties":{{"application.name":"Music"}}}}]'
            fi
        else
            exit 1
        fi
        ;;
    get-default-sink)
        echo "alsa_output.main"
        ;;
    get-source-mute)
        echo "Mute: no"
        ;;
    set-sink-input-volume)
        if [ "$mode" = "fail_live" ]; then
            echo "Failure: Access denied" >&2
            exit 1
        fi
        if [ "$2" = "88" ]; then
            echo "stream_gone" > "{mode}"
            echo "Failure: No such entity" >&2
            exit 1
        fi
        echo "stream_gone" > "{mode}"
        exit 0
        ;;
    set-sink-input-mute)
        if [ "$mode" = "fail_live" ]; then
            echo "Failure: Access denied" >&2
            exit 1
        fi
        if [ "$2" = "88" ]; then
            echo "stream_gone" > "{mode}"
            echo "Failure: No such entity" >&2
            exit 1
        fi
        exit 0
        ;;
    set-default-sink)
        if [ "$mode" = "fail_live" ]; then
            echo "Failure: Access denied" >&2
            exit 1
        fi
        if [ "$2" = "bluez_output.gone" ]; then
            echo "unplugged" > "{mode}"
            echo "Failure: No such entity" >&2
            exit 1
        fi
        exit 0
        ;;
    *)
        exit 1
        ;;
esac
"#,
                log = log_file.display(),
                mode = mode_file.display(),
                ready = dir.path().join("ready").display()
            ),
        )
        .expect("write stub pactl");
        let mut perms = fs::metadata(&pactl).expect("meta").permissions();
        perms.set_mode(0o700);
        fs::set_permissions(&pactl, perms).expect("chmod");

        let status = Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "audio_per_app_controls_handle_disappearing_streams_unplugged_outputs_and_never_auto_reroute",
                "--nocapture",
            ])
            .env(FIXTURE, dir.path())
            .env("PATH", dir.path())
            .status()
            .expect("spawn isolated audio fixture");
        assert!(status.success(), "isolated per-app audio test failed");
        return;
    }

    let fixture_dir = Path::new(&std::env::var_os(FIXTURE).expect("fixture dir")).to_path_buf();
    let log_file = fixture_dir.join("pactl.log");
    let mode_file = fixture_dir.join("mode");
    let ready_file = fixture_dir.join("ready");

    // Exercise the synchronized command path before direct calls can populate the log.
    let pactl = fixture_dir.join("pactl");
    let sync = AudioSync::new();
    let (event_tx, event_rx) = async_channel::bounded(2);
    let (_stop, mut shutdown) = watch::channel(false);
    for cmd in [
        ServiceCommand::ToggleStreamMute(77),
        ServiceCommand::SetStreamVolume {
            index: 77,
            percent: 180,
        },
    ] {
        assert!(
            execute_audio_command_with_program(
                pactl.to_str().expect("stub path"),
                cmd,
                120,
                &sync,
                &event_tx,
                &mut shutdown,
            )
            .await
            .expect("execute stream command")
        );
    }
    let log = fs::read_to_string(&log_file).unwrap_or_default();
    assert_eq!(
        log.lines()
            .filter(|line| line.starts_with("set-sink-input-"))
            .collect::<Vec<_>>(),
        [
            "set-sink-input-mute 77 toggle",
            "set-sink-input-volume 77 120%"
        ]
    );
    assert_eq!(event_rx.len(), 2);
    fs::write(&mode_file, "initial").expect("reset mode after synchronized commands");

    // 1. Clamped SetStreamVolume on live stream #77 succeeds and emits clamped 120%.
    let updated = apply_audio_command(
        ServiceCommand::SetStreamVolume {
            index: 77,
            percent: 180,
        },
        120,
    )
    .await
    .expect("set live stream volume")
    .expect("audio state");
    assert_eq!(updated.streams.len(), 1);
    assert_eq!(updated.streams[0].index, 77);
    assert_eq!(updated.streams[0].volume_percent, 120);

    // 2. Disappearing stream #88 reconciles cleanly to refreshed snapshot without failing.
    let reconciled_stream = apply_audio_command(
        ServiceCommand::SetStreamVolume {
            index: 88,
            percent: 40,
        },
        100,
    )
    .await
    .expect("disappearing stream volume should reconcile")
    .expect("refreshed state");
    assert!(reconciled_stream.streams.iter().all(|s| s.index != 88));

    let reconciled_mute = apply_audio_command(ServiceCommand::ToggleStreamMute(88), 100)
        .await
        .expect("disappearing stream mute should reconcile")
        .expect("refreshed state");
    assert!(reconciled_mute.streams.iter().all(|s| s.index != 88));

    // 3. Unplugged output sink reconciles cleanly to remaining sinks without auto-rerouting.
    let after_unplug = apply_audio_command(
        ServiceCommand::SetDefaultSink("bluez_output.gone".to_owned()),
        100,
    )
    .await
    .expect("unplugged output should reconcile")
    .expect("refreshed state");
    assert_eq!(after_unplug.sinks.len(), 1);
    assert_eq!(after_unplug.sinks[0].name, "alsa_output.main");

    // 4. Genuine command errors on still-live targets must still propagate Err.
    fs::write(&mode_file, "fail_live").expect("set fail_live");
    assert!(
        apply_audio_command(
            ServiceCommand::SetStreamVolume {
                index: 77,
                percent: 50,
            },
            100,
        )
        .await
        .is_err()
    );
    assert!(
        apply_audio_command(ServiceCommand::ToggleStreamMute(77), 100)
            .await
            .is_err()
    );
    assert!(
        apply_audio_command(
            ServiceCommand::SetDefaultSink("alsa_output.main".to_owned()),
            100,
        )
        .await
        .is_err()
    );

    // 5. Reject option-like sink names before invoking pactl.
    fs::write(&mode_file, "initial").expect("reset mode");
    assert!(
        apply_audio_command(ServiceCommand::SetDefaultSink("--help".to_owned()), 100)
            .await
            .is_err()
    );

    // 6. Explicit user SetDefaultSink only calls set-default-sink (NEVER move-sink-input).
    let _ = apply_audio_command(
        ServiceCommand::SetDefaultSink("alsa_output.main".to_owned()),
        100,
    )
    .await
    .expect("explicit sink switch");

    // 7. Watcher observes initial (2 sinks, 2 streams) and post-subscribe remove (1 sink, 1 stream)
    //    events cleanly, without ever auto-rerouting outputs or streams.
    fs::write(&mode_file, "initial").expect("reset initial mode for watcher");
    let before_watcher_log = fs::read_to_string(&log_file).unwrap_or_default();
    let (tx, rx) = async_channel::bounded(8);
    let (stop, shutdown) = watch::channel(false);
    let watcher = tokio::spawn(run_audio_watcher(tx, shutdown));

    let initial = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Audio(Some(state)) = rx.recv().await.expect("audio event") {
                return state;
            }
        }
    })
    .await
    .expect("initial watcher snapshot");
    assert_eq!(initial.sinks.len(), 2);
    assert_eq!(initial.streams.len(), 2);

    let after_subscribe_remove = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Audio(Some(state)) = rx.recv().await.expect("audio event")
                && state.sinks.len() == 1
                && state.streams.len() == 1
            {
                return state;
            }
        }
    })
    .await
    .expect("post-subscribe watcher snapshot after sink & stream removal");
    assert!(
        ready_file.exists(),
        "pactl subscribe should have started and written ready marker"
    );
    assert_eq!(after_subscribe_remove.sinks[0].name, "alsa_output.main");
    assert_eq!(after_subscribe_remove.streams[0].index, 77);

    stop.send(true).expect("shutdown watcher");
    tokio::time::timeout(Duration::from_secs(1), watcher)
        .await
        .expect("watcher stop")
        .expect("watcher join");

    let full_log = fs::read_to_string(&log_file).expect("read pactl log");
    let watcher_only_log = &full_log[before_watcher_log.len()..];
    assert!(
        full_log.contains("set-sink-input-volume 77 120%"),
        "expected clamped stream volume command, got:\n{full_log}"
    );
    assert!(
        !full_log.contains("move-sink-input"),
        "must never auto-move streams:\n{full_log}"
    );
    assert!(
        !watcher_only_log.contains("set-default-sink"),
        "watcher must never auto-change default sink:\n{watcher_only_log}"
    );
}

#[tokio::test]
async fn test_audio_watcher_reaps_child_process_on_shutdown() {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (pid_tx, mut pid_rx) = watch::channel(None);
    let (burst_tx, _burst_rx) = mpsc::channel(8);

    let handle = tokio::spawn(run_child_event_watcher(
        "sleep",
        &["30"],
        Duration::from_millis(50),
        shutdown_rx,
        Some(pid_tx),
        parse_pactl_subscribe_event,
        burst_tx,
    ));

    let pid = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            if let Some(pid) = *pid_rx.borrow_and_update() {
                return pid;
            }
            pid_rx.changed().await.expect("pid channel closed early");
        }
    })
    .await
    .expect("timed out waiting for child process PID");

    let proc_path = format!("/proc/{pid}");
    assert!(
        Path::new(&proc_path).exists(),
        "spawned child process {pid} should be alive before shutdown"
    );

    let started_shutdown = Instant::now();
    shutdown_tx.send(true).expect("signal shutdown");
    let res = tokio::time::timeout(Duration::from_millis(500), handle)
        .await
        .expect("child watcher did not exit within 500 ms of shutdown")
        .expect("child watcher task panicked");
    assert!(res.is_ok(), "shutdown exit should be clean Ok, got {res:?}");
    assert!(
        started_shutdown.elapsed() < Duration::from_millis(500),
        "shutdown took too long: {:?}",
        started_shutdown.elapsed()
    );
    assert!(
        !Path::new(&proc_path).exists(),
        "child PID {pid} must be killed and reaped (still exists in /proc)"
    );
}

#[tokio::test]
async fn test_audio_child_watcher_coalesces_subscribe_burst_with_debounce() {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (pid_tx, mut pid_rx) = watch::channel(None);
    let (burst_tx, mut burst_rx) = mpsc::channel(16);

    // Emit a burst of 4 relevant sink lines plus unrelated noise, then sleep until reaped.
    // `exec sleep 30` replaces `sh` with the same PID so reaping kills and reaps cleanly.
    const SCRIPT: &str = concat!(
        "printf 'Event '\\''change'\\'' on sink #54\\n",
        "Event '\\''change'\\'' on client #1\\n",
        "Event '\\''change'\\'' on sink #54\\n",
        "Event '\\''change'\\'' on sink-input #7\\n",
        "Event '\\''change'\\'' on source #12\\n",
        "Event '\\''change'\\'' on server #0\\n'; ",
        "exec sleep 30"
    );
    const ARGS: &[&str] = &["-c", SCRIPT];

    let handle = tokio::spawn(run_child_event_watcher(
        "sh",
        ARGS,
        Duration::from_millis(50),
        shutdown_rx,
        Some(pid_tx),
        parse_pactl_subscribe_event,
        burst_tx,
    ));

    let pid = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            if let Some(pid) = *pid_rx.borrow_and_update() {
                return pid;
            }
            pid_rx.changed().await.expect("pid channel open");
        }
    })
    .await
    .expect("timed out waiting for debounce child PID");

    tokio::time::sleep(Duration::from_millis(160)).await;
    let mut burst_count = 0usize;
    while burst_rx.try_recv().is_ok() {
        burst_count += 1;
    }
    assert_eq!(
        burst_count, 1,
        "burst of 4 relevant subscribe lines must coalesce into a single refresh callback"
    );

    shutdown_tx.send(true).expect("signal shutdown");
    tokio::time::timeout(Duration::from_millis(500), handle)
        .await
        .expect("debounce watcher did not exit promptly")
        .expect("debounce watcher panicked")
        .expect("clean shutdown result");
    assert!(
        !Path::new(&format!("/proc/{pid}")).exists(),
        "debounce child PID {pid} must be killed and reaped"
    );
}

#[test]
fn bluetooth_toggle_keeps_primary_adapter_and_its_own_devices() {
    use rusti_services::bluetooth::project_bluez_objects;
    let mut objects = ManagedObjects::new();
    for id in ["hci0", "hci01"] {
        let adapter = format!("/org/bluez/{id}");
        objects.insert(
            OwnedObjectPath::try_from(adapter.clone()).expect("adapter"),
            HashMap::from([(
                OwnedInterfaceName::try_from("org.bluez.Adapter1").expect("adapter interface"),
                HashMap::from([
                    ("Alias".into(), OwnedVariant::from(Str::from(id))),
                    ("Powered".into(), OwnedVariant::from(id != "hci0")),
                ]),
            )]),
        );
        objects.insert(
            OwnedObjectPath::try_from(format!("{adapter}/dev_01")).expect("device"),
            HashMap::from([(
                OwnedInterfaceName::try_from("org.bluez.Device1").expect("device interface"),
                HashMap::from([
                    ("Alias".into(), OwnedVariant::from(Str::from(id))),
                    ("Connected".into(), OwnedVariant::from(true)),
                ]),
            )]),
        );
    }
    let state = project_bluez_objects(&objects).expect("adapter");
    assert_eq!(state.adapter_name.as_deref(), Some("hci0"));
    assert!(!state.powered);
    assert_eq!(
        state.connected_devices,
        [BluetoothDevice {
            name: "hci0".to_owned(),
            battery_percent: None,
            kind: BluetoothDeviceKind::Unknown,
        }]
    );
}

#[test]
fn bluetooth_projects_headset_battery_roles_and_rejects_invalid_percentages() {
    use rusti_services::bluetooth::project_bluez_objects;

    let mut objects = ManagedObjects::new();
    let mut add = |p: &str, iface: &str, props: Vec<(&str, OwnedVariant)>| {
        objects
            .entry(OwnedObjectPath::try_from(p).expect("path"))
            .or_default()
            .insert(
                OwnedInterfaceName::try_from(iface).expect("iface"),
                props.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
            );
    };

    add(
        "/org/bluez/hci0",
        "org.bluez.Adapter1",
        vec![
            ("Powered", true.into()),
            ("Alias", Str::from("hci0").into()),
        ],
    );

    // 1. Connected headset with icon + valid Battery1 percentage + control/Bidi chars in alias.
    add(
        "/org/bluez/hci0/dev_01",
        "org.bluez.Device1",
        vec![
            ("Alias", Str::from("  WH-\u{202e}1000\nXM5  ").into()),
            ("Connected", true.into()),
            ("Icon", Str::from("audio-headset").into()),
        ],
    );
    add(
        "/org/bluez/hci0/dev_01",
        "org.bluez.Battery1",
        vec![("Percentage", 84u8.into())],
    );

    // 2. Connected headset identified via HFP UUID with NO Battery1 interface -> None (not 0!).
    add(
        "/org/bluez/hci0/dev_02",
        "org.bluez.Device1",
        vec![
            ("Alias", Str::from("Plain Headset").into()),
            ("Connected", true.into()),
            (
                "UUIDs",
                OwnedVariant::try_from(Variant::from(vec![
                    "0000111E-0000-1000-8000-00805F9B34FB".to_owned(),
                ]))
                .expect("uuids"),
            ),
        ],
    );

    // 3. Connected headset reporting genuinely 0% charge -> Some(0), distinct from unknown.
    add(
        "/org/bluez/hci0/dev_03",
        "org.bluez.Device1",
        vec![
            ("Alias", Str::from("Drained Buds").into()),
            ("Connected", true.into()),
            ("Icon", Str::from("audio-headphones").into()),
        ],
    );
    add(
        "/org/bluez/hci0/dev_03",
        "org.bluez.Battery1",
        vec![("Percentage", 0u8.into())],
    );

    // 4. Connected headset with invalid out-of-range Battery1 Percentage = 255 -> None.
    add(
        "/org/bluez/hci0/dev_04",
        "org.bluez.Device1",
        vec![
            ("Alias", Str::from("Glitchy Headset").into()),
            ("Connected", true.into()),
            ("Icon", Str::from("audio-headset").into()),
        ],
    );
    add(
        "/org/bluez/hci0/dev_04",
        "org.bluez.Battery1",
        vec![("Percentage", 255u8.into())],
    );

    // 5. Connected non-audio mouse with Battery1 -> Other, sorted after headsets.
    add(
        "/org/bluez/hci0/dev_05",
        "org.bluez.Device1",
        vec![
            ("Alias", Str::from("AAA Mouse").into()),
            ("Connected", true.into()),
            ("Icon", Str::from("input-mouse").into()),
        ],
    );
    add(
        "/org/bluez/hci0/dev_05",
        "org.bluez.Battery1",
        vec![("Percentage", 90u8.into())],
    );

    // 6. Disconnected headset with lingering Battery1 must be omitted completely.
    add(
        "/org/bluez/hci0/dev_06",
        "org.bluez.Device1",
        vec![
            ("Alias", Str::from("Offline Headset").into()),
            ("Connected", false.into()),
            ("Icon", Str::from("audio-headset").into()),
        ],
    );
    add(
        "/org/bluez/hci0/dev_06",
        "org.bluez.Battery1",
        vec![("Percentage", 45u8.into())],
    );

    // 7. Device claiming Adapter = /org/bluez/hci1 must be ignored.
    add(
        "/org/bluez/hci0/dev_07",
        "org.bluez.Device1",
        vec![
            ("Alias", Str::from("Wrong Adapter").into()),
            ("Connected", true.into()),
            (
                "Adapter",
                OwnedVariant::try_from(Variant::from(
                    OwnedObjectPath::try_from("/org/bluez/hci1").expect("other adapter"),
                ))
                .expect("adapter variant"),
            ),
        ],
    );

    // 8. Connected phone advertising HFP/A2DP UUIDs + Battery1 must remain Other (not Headset).
    add(
        "/org/bluez/hci0/dev_08",
        "org.bluez.Device1",
        vec![
            ("Alias", Str::from("Pixel Phone").into()),
            ("Connected", true.into()),
            ("Icon", Str::from("phone").into()),
            (
                "UUIDs",
                OwnedVariant::try_from(Variant::from(vec![
                    "0000110b-0000-1000-8000-00805f9b34fb".to_owned(),
                    "0000111e-0000-1000-8000-00805f9b34fb".to_owned(),
                ]))
                .expect("phone uuids"),
            ),
        ],
    );
    add(
        "/org/bluez/hci0/dev_08",
        "org.bluez.Battery1",
        vec![("Percentage", 77u8.into())],
    );

    // 9. Generic audio-card with headset UUID -> Headset; without UUID -> Unknown.
    add(
        "/org/bluez/hci0/dev_09",
        "org.bluez.Device1",
        vec![
            ("Alias", Str::from("Audio Card Headset").into()),
            ("Connected", true.into()),
            ("Icon", Str::from("audio-card").into()),
            (
                "UUIDs",
                OwnedVariant::try_from(Variant::from(vec![
                    "0000110b-0000-1000-8000-00805f9b34fb".to_owned(),
                ]))
                .expect("audio card uuids"),
            ),
        ],
    );
    add(
        "/org/bluez/hci0/dev_10",
        "org.bluez.Device1",
        vec![
            ("Alias", Str::from("Generic Audio Card").into()),
            ("Connected", true.into()),
            ("Icon", Str::from("audio-card").into()),
        ],
    );

    // 10. Mixed-case audio-headset icon -> Headset.
    add(
        "/org/bluez/hci0/dev_11",
        "org.bluez.Device1",
        vec![
            ("Alias", Str::from("Mixed Case Cans").into()),
            ("Connected", true.into()),
            ("Icon", Str::from("AUDIO-HEADSET").into()),
        ],
    );

    let state = project_bluez_objects(&objects).expect("adapter");
    assert!(state.powered);
    assert_eq!(
        state.connected_devices,
        vec![
            BluetoothDevice {
                name: "Audio Card Headset".to_owned(),
                battery_percent: None,
                kind: BluetoothDeviceKind::Headset,
            },
            BluetoothDevice {
                name: "Drained Buds".to_owned(),
                battery_percent: Some(0),
                kind: BluetoothDeviceKind::Headset,
            },
            BluetoothDevice {
                name: "Glitchy Headset".to_owned(),
                battery_percent: None,
                kind: BluetoothDeviceKind::Headset,
            },
            BluetoothDevice {
                name: "Mixed Case Cans".to_owned(),
                battery_percent: None,
                kind: BluetoothDeviceKind::Headset,
            },
            BluetoothDevice {
                name: "Plain Headset".to_owned(),
                battery_percent: None,
                kind: BluetoothDeviceKind::Headset,
            },
            BluetoothDevice {
                name: "WH-1000XM5".to_owned(),
                battery_percent: Some(84),
                kind: BluetoothDeviceKind::Headset,
            },
            BluetoothDevice {
                name: "Generic Audio Card".to_owned(),
                battery_percent: None,
                kind: BluetoothDeviceKind::Unknown,
            },
            BluetoothDevice {
                name: "AAA Mouse".to_owned(),
                battery_percent: Some(90),
                kind: BluetoothDeviceKind::Other,
            },
            BluetoothDevice {
                name: "Pixel Phone".to_owned(),
                battery_percent: Some(77),
                kind: BluetoothDeviceKind::Other,
            },
        ]
    );
}

#[tokio::test]
async fn audio_resyncs_after_subscriber_start_without_an_event() {
    // Run in a child test process: never change the parallel test runner's PATH.
    const FIXTURE: &str = "RUSTI_AUDIO_RESYNC_TEST";
    if std::env::var_os(FIXTURE).is_none() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().expect("audio fixture");
        let pactl = dir.path().join("pactl");
        fs::write(
            &pactl,
            r#"#!/bin/sh
case "$1" in
    subscribe) : > ready; exec /usr/bin/sleep 10 ;;
    --format=json) if test -f ready; then echo '[{"name":"new"}]'; else echo '[]'; fi ;;
    get-default-sink) echo new ;;
    get-source-mute) echo 'Mute: no' ;;
    *) exit 1 ;;
esac
"#,
        )
        .expect("write pactl");
        fs::set_permissions(&pactl, fs::Permissions::from_mode(0o700)).expect("chmod pactl");
        let child = Command::new(std::env::current_exe().expect("test exe"))
            .args([
                "--exact",
                "audio_resyncs_after_subscriber_start_without_an_event",
            ])
            .env("PATH", dir.path())
            .env(FIXTURE, "1")
            .current_dir(dir.path())
            .output()
            .expect("child test");
        assert!(
            child.status.success(),
            "{}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
        return;
    }
    let fixture = std::env::current_dir().expect("fixture dir");
    assert_eq!(
        std::env::var_os("PATH").as_deref(),
        Some(fixture.as_os_str())
    );
    assert!(fixture.join("pactl").is_file());
    let (tx, rx) = async_channel::bounded(8);
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run_audio_watcher(tx, shutdown));
    let ready = tokio::time::timeout(Duration::from_secs(2), async {
        while let Ok(event) = rx.recv().await {
            if matches!(event, ServiceEvent::Audio(Some(s)) if s.default_sink == "new") {
                return true;
            }
        }
        false
    })
    .await;
    stop.send(true).expect("shutdown");
    task.await.expect("audio task");
    assert!(
        matches!(ready, Ok(true)),
        "missed new sink at subscriber startup"
    );
}

#[tokio::test]
async fn test_run_audio_watcher_future_is_send_and_shuts_down_cleanly() {
    let (event_tx, _event_rx) = async_channel::bounded(16);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Compile-time & runtime proof that `run_audio_watcher` is `Send + 'static` on a
    // multi-threaded Tokio runtime (`tokio::spawn` requires `Future + Send + 'static`).
    let handle = tokio::spawn(run_audio_watcher(event_tx, shutdown_rx));

    tokio::time::sleep(Duration::from_millis(50)).await;
    shutdown_tx.send(true).expect("signal audio shutdown");

    tokio::time::timeout(Duration::from_millis(500), handle)
        .await
        .expect("run_audio_watcher did not exit within 500 ms of shutdown")
        .expect("run_audio_watcher task panicked");
}

#[tokio::test]
async fn test_audio_child_watcher_sustained_stream_refreshes_without_starvation() {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (pid_tx, mut pid_rx) = watch::channel(None);
    let (burst_tx, mut burst_rx) = mpsc::channel(32);

    // Measure from the first input line, not from spawn: the interpreter may start slowly.
    let (first_tx, first_rx) = tokio::sync::oneshot::channel();
    let mut first_tx = Some(first_tx);
    // Keep emitting until shutdown so a trailing debounce never gets a quiet window.
    const PY_SCRIPT: &str = "\
import time
while True:
    print(\"Event 'change' on sink #54\", flush=True)
    time.sleep(0.025)
";
    const ARGS: &[&str] = &["-u", "-c", PY_SCRIPT];

    let handle = tokio::spawn(run_child_event_watcher(
        "python3",
        ARGS,
        Duration::from_millis(50),
        shutdown_rx,
        Some(pid_tx),
        move |line| {
            if let Some(tx) = first_tx.take() {
                let _ = tx.send(());
            }
            parse_pactl_subscribe_event(line)
        },
        burst_tx,
    ));

    let pid = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            if let Some(pid) = *pid_rx.borrow_and_update() {
                return pid;
            }
            pid_rx.changed().await.expect("pid channel open");
        }
    })
    .await
    .expect("timed out waiting for sustained-stream child PID");

    tokio::time::timeout(Duration::from_secs(2), first_rx)
        .await
        .expect("event generator did not start")
        .expect("watcher stopped before its first event");
    tokio::time::timeout(Duration::from_millis(210), async {
        for _ in 0..2 {
            burst_rx.recv().await.expect("watcher stopped mid-stream");
        }
    })
    .await
    .expect("expected two refreshes during the continuous 25 ms event stream");

    shutdown_tx.send(true).expect("signal shutdown");
    tokio::time::timeout(Duration::from_millis(500), handle)
        .await
        .expect("sustained-stream watcher did not exit promptly")
        .expect("sustained-stream watcher panicked")
        .expect("clean shutdown result");
    assert!(
        !Path::new(&format!("/proc/{pid}")).exists(),
        "sustained-stream child PID {pid} must be killed and reaped"
    );
}

#[tokio::test]
async fn test_hardware_watchers_degrade_gracefully_when_services_absent() {
    let bus = PrivateDbus::start();
    let conn = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("connect to empty private bus");

    let (event_tx, event_rx) = async_channel::bounded(32);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let power_handle = tokio::spawn(run_power_watcher(
        conn.clone(),
        event_tx.clone(),
        shutdown_rx.clone(),
    ));
    let network_handle = tokio::spawn(run_network_watcher(
        conn.clone(),
        event_tx.clone(),
        shutdown_rx.clone(),
    ));
    let bluetooth_handle = tokio::spawn(run_bluetooth_watcher(
        conn.clone(),
        event_tx.clone(),
        shutdown_rx.clone(),
    ));
    let power_profiles_handle = tokio::spawn(run_power_profiles_watcher(
        conn.clone(),
        event_tx.clone(),
        shutdown_rx.clone(),
    ));
    let mpris_handle = tokio::spawn(run_mpris_watcher(conn.clone(), event_tx, shutdown_rx));

    let mut saw_battery_none = false;
    let mut saw_network_unavailable = false;
    let mut saw_bluetooth_none = false;
    let mut saw_power_profiles_none = false;
    let mut saw_media_none = false;

    tokio::time::timeout(Duration::from_secs(2), async {
        while !(saw_battery_none
            && saw_network_unavailable
            && saw_bluetooth_none
            && saw_power_profiles_none
            && saw_media_none)
        {
            let evt = event_rx.recv().await.expect("event channel open");
            match evt {
                ServiceEvent::Battery(None) => saw_battery_none = true,
                ServiceEvent::Network(state)
                    if !state.available && state == NetworkState::default() =>
                {
                    saw_network_unavailable = true;
                }
                ServiceEvent::Bluetooth(None) => saw_bluetooth_none = true,
                ServiceEvent::PowerProfiles(None) => saw_power_profiles_none = true,
                ServiceEvent::Media(None) => saw_media_none = true,
                other => panic!("unexpected event on empty private bus: {other:?}"),
            }
        }
    })
    .await
    .expect("timed out waiting for initial degraded defaults from all 5 watchers");

    // Watchers should stay quiet and not spam repeated events while services remain absent.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        event_rx.try_recv().is_err(),
        "watchers must not busy-loop or spam events while services are absent"
    );

    shutdown_tx.send(true).expect("signal shutdown");
    for (name, handle) in [
        ("power", power_handle),
        ("network", network_handle),
        ("bluetooth", bluetooth_handle),
        ("power_profiles", power_profiles_handle),
        ("mpris", mpris_handle),
    ] {
        tokio::time::timeout(Duration::from_millis(500), handle)
            .await
            .unwrap_or_else(|_| panic!("{name} watcher did not exit promptly on shutdown"))
            .unwrap_or_else(|err| panic!("{name} watcher panicked: {err}"));
    }
}

#[test]
fn test_upower_and_mpris_projection_helpers() {
    assert_eq!(classify_upower_state(0), BatteryStatus::Unknown);
    assert_eq!(classify_upower_state(1), BatteryStatus::Charging);
    assert_eq!(classify_upower_state(2), BatteryStatus::Discharging);
    assert_eq!(classify_upower_state(3), BatteryStatus::Empty);
    assert_eq!(classify_upower_state(4), BatteryStatus::Full);
    assert_eq!(classify_upower_state(5), BatteryStatus::PendingCharge);
    assert_eq!(classify_upower_state(6), BatteryStatus::PendingDischarge);
    assert_eq!(classify_upower_state(99), BatteryStatus::Unknown);

    // Desktop without battery: is_present=false -> None.
    assert_eq!(project_upower_battery(false, 100.0, 4, 0, 0), None);
    // Present battery with charging state and time_to_full.
    assert_eq!(
        project_upower_battery(true, 83.6, 1, 0, 1800),
        Some(BatteryState {
            percent: 84,
            status: BatteryStatus::Charging,
            time_to_empty_secs: None,
            time_to_full_secs: Some(1800),
            energy_rate_milliwatts: None,
        })
    );
    // Present battery discharging with negative/out-of-range values handled safely.
    assert_eq!(
        project_upower_battery(true, 105.0, 2, 3600, -10),
        Some(BatteryState {
            percent: 100,
            status: BatteryStatus::Discharging,
            time_to_empty_secs: Some(3600),
            time_to_full_secs: None,
            energy_rate_milliwatts: None,
        })
    );
    assert_eq!(
        project_upower_battery(true, f64::NAN, 4, 0, 0),
        Some(BatteryState {
            percent: 0,
            status: BatteryStatus::Full,
            time_to_empty_secs: None,
            time_to_full_secs: None,
            energy_rate_milliwatts: None,
        })
    );
    // EnergyRate filtering: valid wattage >= 0.05 W converts to milliwatts; invalid/zero/trickle maps to None.
    assert_eq!(
        rusti_services::power::project_upower_battery_with_rate(
            true,
            65.0,
            2,
            7200,
            0,
            Some(12.345),
        )
        .expect("battery present")
        .energy_rate_milliwatts,
        Some(12_345)
    );
    assert_eq!(
        rusti_services::power::project_upower_battery_with_rate(true, 65.0, 2, 0, 0, Some(0.05))
            .expect("battery present")
            .energy_rate_milliwatts,
        Some(50)
    );
    for invalid_rate in [
        None,
        Some(0.0),
        Some(0.02),
        Some(0.049),
        Some(-5.0),
        Some(f64::NAN),
        Some(f64::INFINITY),
        Some(999.0),
    ] {
        assert_eq!(
            rusti_services::power::project_upower_battery_with_rate(
                true,
                65.0,
                2,
                0,
                0,
                invalid_rate,
            )
            .expect("battery present")
            .energy_rate_milliwatts,
            None,
            "invalid rate must map honestly to None: {invalid_rate:?}"
        );
    }

    // MPRIS metadata parsing: title + Vec<String> artist join.
    let mut full_meta = HashMap::new();
    full_meta.insert(
        "xesam:title".to_owned(),
        OwnedVariant::from(Str::from("Instant Crush")),
    );
    full_meta.insert(
        "xesam:artist".to_owned(),
        OwnedVariant::try_from(Variant::from(vec![
            "Daft Punk".to_owned(),
            "Julian Casablancas".to_owned(),
        ]))
        .expect("artist array variant"),
    );

    let playing = extract_mpris_media("org.mpris.MediaPlayer2.spotify", "Playing", &full_meta);
    assert_eq!(
        playing,
        MediaState {
            art_url: None,
            player_name: "org.mpris.MediaPlayer2.spotify".to_owned(),
            title: "Instant Crush".to_owned(),
            artist: "Daft Punk, Julian Casablancas".to_owned(),
            status: PlaybackStatus::Playing,
            can_control: true,
            can_play_pause: true,
            can_go_next: true,
            can_go_previous: true,
        }
    );

    // Missing artist falls back cleanly to empty string.
    let mut no_artist_meta = HashMap::new();
    no_artist_meta.insert(
        "xesam:title".to_owned(),
        OwnedVariant::from(Str::from("Ambient Stream")),
    );
    let paused = extract_mpris_media("org.mpris.MediaPlayer2.mpv", "Paused", &no_artist_meta);
    assert_eq!(paused.title, "Ambient Stream");
    assert_eq!(paused.artist, "");
    assert_eq!(paused.status, PlaybackStatus::Paused);

    let stopped = extract_mpris_media("org.mpris.MediaPlayer2.vlc", "Stopped", &HashMap::new());
    assert_eq!(stopped.title, "");
    assert_eq!(stopped.artist, "");
    assert_eq!(stopped.status, PlaybackStatus::Stopped);
}

// --- Mock D-Bus services for end-to-end private-bus verification ---

struct MockPowerRoot(bool);

#[zbus::interface(name = "org.freedesktop.UPower")]
impl MockPowerRoot {
    #[zbus(property)]
    fn on_battery(&self) -> bool {
        self.0
    }
    #[zbus(property)]
    fn set_on_battery(&mut self, value: bool) {
        self.0 = value;
    }
    #[zbus(property)]
    fn lid_is_closed(&self) -> bool {
        false
    }
}

#[tokio::test]
async fn invalid_charge_is_not_reported_as_an_empty_battery() {
    let bus = PrivateDbus::start();
    let _service = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.freedesktop.UPower")
        .serve_at("/org/freedesktop/UPower", MockPowerRoot(true))
        .serve_at(
            "/org/freedesktop/UPower/devices/DisplayDevice",
            MockUPowerDevice {
                is_present: true,
                percentage: f64::NAN,
                state: 2,
                time_to_empty: 0,
                time_to_full: 0,
                energy_rate: 0.0,
            },
        )
        .build()
        .await
        .expect("private UPower");
    let client = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("client");
    let (tx, rx) = async_channel::bounded(8);
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run_power_watcher(client.clone(), tx, shutdown));
    let battery = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Battery(b) = rx.recv().await.expect("event") {
                return b;
            }
        }
    })
    .await
    .expect("power event");
    assert_eq!(battery, None);
    use rusti_services::BatteryReading::{Ac, Discharging, Unknown};
    let next = || async {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let ServiceEvent::BatteryReading(v) = rx.recv().await.expect("event") {
                    return v;
                }
            }
        })
        .await
        .expect("reading")
    };
    let root = zbus::Proxy::new(
        &client,
        "org.freedesktop.UPower",
        "/org/freedesktop/UPower",
        "org.freedesktop.UPower",
    )
    .await
    .expect("root");
    let device = zbus::Proxy::new(
        &client,
        "org.freedesktop.UPower",
        "/org/freedesktop/UPower/devices/DisplayDevice",
        "org.freedesktop.UPower.Device",
    )
    .await
    .expect("device");
    device.set_property("Percentage", 17.0).await.expect("low");
    assert_eq!(next().await, Discharging(17));
    device
        .set_property("Percentage", -1.0)
        .await
        .expect("unknown");
    assert_eq!(next().await, Unknown);
    root.set_property("OnBattery", false)
        .await
        .expect("plug in");
    assert_eq!(next().await, Ac);
    device.set_property("Percentage", 0.0).await.expect("empty");
    root.set_property("OnBattery", true).await.expect("unplug");
    assert_eq!(next().await, Discharging(0));
    stop.send(true).expect("stop");
    task.await.expect("watcher");
}

#[tokio::test]
async fn laptop_power_tracks_source_even_when_charge_state_does_not_change() {
    let bus = PrivateDbus::start();
    let service = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.freedesktop.UPower")
        .serve_at("/org/freedesktop/UPower", MockPowerRoot(false))
        .serve_at(
            "/org/freedesktop/UPower/devices/DisplayDevice",
            MockUPowerDevice {
                is_present: true,
                percentage: 80.0,
                state: 5,
                time_to_empty: 0,
                time_to_full: 0,
                energy_rate: 0.0,
            },
        )
        .build()
        .await
        .expect("private UPower");
    let client = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("private client");
    let (tx, rx) = async_channel::bounded(8);
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run_power_watcher(client.clone(), tx, shutdown));
    let next = || async {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let ServiceEvent::LaptopPower(v) = rx.recv().await.expect("event") {
                    return v;
                }
            }
        })
        .await
        .expect("power event")
    };
    assert_eq!(
        next().await,
        Some(rusti_services::LaptopPower {
            on_battery: false,
            lid_closed: false
        })
    );
    let proxy = zbus::Proxy::new(
        &client,
        "org.freedesktop.UPower",
        "/org/freedesktop/UPower",
        "org.freedesktop.UPower",
    )
    .await
    .expect("proxy");
    proxy.set_property("OnBattery", true).await.expect("unplug");
    assert_eq!(
        next().await,
        Some(rusti_services::LaptopPower {
            on_battery: true,
            lid_closed: false
        })
    );
    service
        .release_name("org.freedesktop.UPower")
        .await
        .expect("release name");
    assert_eq!(next().await, None);
    stop.send(true).expect("stop");
    task.await.expect("watcher");
}

struct MockUPowerDevice {
    is_present: bool,
    percentage: f64,
    state: u32,
    time_to_empty: i64,
    time_to_full: i64,
    energy_rate: f64,
}

#[zbus::interface(name = "org.freedesktop.UPower.Device")]
impl MockUPowerDevice {
    #[zbus(property)]
    fn is_present(&self) -> bool {
        self.is_present
    }

    #[zbus(property)]
    fn percentage(&self) -> f64 {
        self.percentage
    }

    #[zbus(property)]
    fn set_percentage(&mut self, value: f64) {
        self.percentage = value;
    }

    #[zbus(property)]
    fn state(&self) -> u32 {
        self.state
    }

    #[zbus(property)]
    fn time_to_empty(&self) -> i64 {
        self.time_to_empty
    }

    #[zbus(property)]
    fn time_to_full(&self) -> i64 {
        self.time_to_full
    }

    #[zbus(property)]
    fn energy_rate(&self) -> f64 {
        self.energy_rate
    }
}

struct MockNetworkManager {
    state: u32,
    wireless_enabled: bool,
    primary_connection: OwnedObjectPath,
    primary_connection_type: String,
    active: Vec<OwnedObjectPath>,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager")]
impl MockNetworkManager {
    #[zbus(property)]
    fn state(&self) -> u32 {
        self.state
    }

    #[zbus(property)]
    fn wireless_enabled(&self) -> bool {
        self.wireless_enabled
    }

    #[zbus(property)]
    fn set_wireless_enabled(&mut self, value: bool) {
        self.wireless_enabled = value;
    }

    #[zbus(property)]
    fn primary_connection(&self) -> OwnedObjectPath {
        self.primary_connection.clone()
    }

    #[zbus(property)]
    fn primary_connection_type(&self) -> String {
        self.primary_connection_type.clone()
    }

    #[zbus(property)]
    fn active_connections(&self) -> Vec<OwnedObjectPath> {
        self.active.clone()
    }
}

struct MockActiveConnection {
    conn_type: String,
    id: String,
    specific_object: OwnedObjectPath,
    devices: Vec<OwnedObjectPath>,
    state: u32,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Connection.Active")]
impl MockActiveConnection {
    #[zbus(property, name = "Type")]
    fn conn_type(&self) -> String {
        self.conn_type.clone()
    }

    #[zbus(property)]
    fn id(&self) -> String {
        self.id.clone()
    }

    #[zbus(property)]
    fn specific_object(&self) -> OwnedObjectPath {
        self.specific_object.clone()
    }

    #[zbus(property)]
    fn devices(&self) -> Vec<OwnedObjectPath> {
        self.devices.clone()
    }

    #[zbus(property)]
    fn state(&self) -> u32 {
        self.state
    }
}

struct RoamingWifi;
#[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
impl RoamingWifi {
    #[zbus(property)]
    fn active_access_point(&self) -> OwnedObjectPath {
        "/CurrentAP".try_into().expect("AP")
    }
}

#[tokio::test]
async fn local_wifi_without_default_route_uses_live_access_point() {
    let bus = PrivateDbus::start();
    let link = |kind: &str, state| MockActiveConnection {
        conn_type: kind.into(),
        id: "Profile".into(),
        state,
        specific_object: "/OldAP".try_into().expect("old AP"),
        devices: vec!["/WifiDevice".try_into().expect("wifi")],
    };
    let server = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.freedesktop.NetworkManager")
        .serve_at(
            "/org/freedesktop/NetworkManager",
            MockNetworkManager {
                state: 50,
                wireless_enabled: true,
                primary_connection: "/".try_into().expect("root"),
                primary_connection_type: String::new(),
                active: ["/Deactivating", "/ContainerBridge", "/Wifi"]
                    .into_iter()
                    .map(|p| p.try_into().expect("path"))
                    .collect(),
            },
        )
        .serve_at("/Deactivating", link("802-3-ethernet", 3))
        .serve_at("/ContainerBridge", link("bridge", 2))
        .serve_at("/Wifi", link("802-11-wireless", 2))
        .serve_at("/WifiDevice", RoamingWifi)
        .serve_at(
            "/CurrentAP",
            MockAccessPoint {
                ssid: b"Local".to_vec(),
                strength: 67,
            },
        )
        .build()
        .await
        .expect("private NM");
    let client = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("client");
    let (tx, rx) = async_channel::bounded(4);
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run_network_watcher(client, tx, shutdown));
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("snapshot")
        .expect("event");
    stop.send(true).expect("shutdown");
    task.await.expect("watcher");
    drop(server);
    assert_eq!(
        event,
        ServiceEvent::Network(NetworkState {
            available: true,
            kind: NetworkKind::Wifi,
            wifi_enabled: true,
            ssid: Some("Local".into()),
            strength: Some(67)
        })
    );
}

struct MockAccessPoint {
    ssid: Vec<u8>,
    strength: u8,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.AccessPoint")]
impl MockAccessPoint {
    #[zbus(property)]
    fn ssid(&self) -> Vec<u8> {
        self.ssid.clone()
    }

    #[zbus(property)]
    fn strength(&self) -> u8 {
        self.strength
    }
}

struct MockBluezState {
    powered: bool,
    alias: String,
    device_connected: bool,
    device_alias: String,
}

struct MockBluezObjectManager {
    state: Arc<Mutex<MockBluezState>>,
}

#[zbus::interface(name = "org.freedesktop.DBus.ObjectManager")]
impl MockBluezObjectManager {
    fn get_managed_objects(&self) -> zbus::fdo::Result<ManagedObjects> {
        let guard = self.state.lock().expect("lock mock bluez state");
        let mut objects = ManagedObjects::new();

        let mut adapter_props = HashMap::new();
        adapter_props.insert("Powered".to_owned(), OwnedVariant::from(guard.powered));
        adapter_props.insert(
            "Alias".to_owned(),
            OwnedVariant::from(Str::from(guard.alias.clone())),
        );
        let mut adapter_ifaces = HashMap::new();
        adapter_ifaces.insert(
            OwnedInterfaceName::try_from("org.bluez.Adapter1").expect("adapter iface"),
            adapter_props,
        );
        objects.insert(
            OwnedObjectPath::try_from("/org/bluez/hci0").expect("adapter path"),
            adapter_ifaces,
        );

        let mut dev_props = HashMap::new();
        dev_props.insert(
            "Connected".to_owned(),
            OwnedVariant::from(guard.device_connected),
        );
        dev_props.insert(
            "Alias".to_owned(),
            OwnedVariant::from(Str::from(guard.device_alias.clone())),
        );
        let mut dev_ifaces = HashMap::new();
        dev_ifaces.insert(
            OwnedInterfaceName::try_from("org.bluez.Device1").expect("device iface"),
            dev_props,
        );
        objects.insert(
            OwnedObjectPath::try_from("/org/bluez/hci0/dev_11_22_33_44_55_66")
                .expect("device path"),
            dev_ifaces,
        );

        Ok(objects)
    }
}

struct MockBluezAdapter {
    state: Arc<Mutex<MockBluezState>>,
}

#[zbus::interface(name = "org.bluez.Adapter1")]
impl MockBluezAdapter {
    #[zbus(property)]
    fn powered(&self) -> bool {
        self.state.lock().expect("lock mock bluez state").powered
    }

    #[zbus(property)]
    fn set_powered(&mut self, value: bool) {
        self.state.lock().expect("lock mock bluez state").powered = value;
    }

    #[zbus(property)]
    fn alias(&self) -> String {
        self.state
            .lock()
            .expect("lock mock bluez state")
            .alias
            .clone()
    }
}

struct MockMprisPlayer {
    can_control: bool,
    can_play: bool,
    pausable: bool,
    can_go_next: bool,
    can_go_previous: bool,
    playback_status: String,
    title: String,
    artists: Vec<String>,
    commands: Arc<Mutex<Vec<String>>>,
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl MockMprisPlayer {
    #[zbus(property)]
    fn playback_status(&self) -> String {
        self.playback_status.clone()
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedVariant> {
        let mut map = HashMap::new();
        map.insert(
            "xesam:title".to_owned(),
            OwnedVariant::from(Str::from(self.title.clone())),
        );
        if !self.artists.is_empty() {
            map.insert(
                "xesam:artist".to_owned(),
                OwnedVariant::try_from(Variant::from(self.artists.clone()))
                    .expect("encode artist array"),
            );
        }
        map
    }

    #[zbus(property)]
    fn can_control(&self) -> bool {
        self.can_control
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        self.can_play
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        self.pausable
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        self.can_go_next
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.can_go_previous
    }

    #[zbus(name = "Play")]
    fn play(&self) {
        self.commands
            .lock()
            .expect("lock commands")
            .push("Play".to_owned());
    }

    #[zbus(name = "PlayPause")]
    fn play_pause(&self) {
        self.commands
            .lock()
            .expect("lock commands")
            .push("PlayPause".to_owned());
    }

    #[zbus(name = "Next")]
    fn next(&self) {
        self.commands
            .lock()
            .expect("lock commands")
            .push("Next".to_owned());
    }

    #[zbus(name = "Previous")]
    fn previous(&self) {
        self.commands
            .lock()
            .expect("lock commands")
            .push("Previous".to_owned());
    }
}

#[tokio::test]
async fn test_dbus_watchers_and_commands_with_mock_services_on_private_bus() {
    let bus = PrivateDbus::start();

    // 1. Mock UPower
    let upower_conn = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.freedesktop.UPower")
        .serve_at(
            "/org/freedesktop/UPower/devices/DisplayDevice",
            MockUPowerDevice {
                is_present: true,
                percentage: 72.4,
                state: 2,
                time_to_empty: 5400,
                time_to_full: 0,
                energy_rate: 14.25,
            },
        )
        .build()
        .await
        .expect("start mock upower");

    // 2. Mock NetworkManager
    let active_path: OwnedObjectPath = "/org/freedesktop/NetworkManager/ActiveConnection/1"
        .try_into()
        .expect("active path");
    let ap_path: OwnedObjectPath = "/org/freedesktop/NetworkManager/AccessPoint/1"
        .try_into()
        .expect("ap path");
    let _nm_conn = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.freedesktop.NetworkManager")
        .serve_at(
            "/org/freedesktop/NetworkManager",
            MockNetworkManager {
                state: 70,
                wireless_enabled: true,
                active: vec![active_path.clone()],
                primary_connection: active_path,
                primary_connection_type: "802-11-wireless".to_owned(),
            },
        )
        .serve_at(
            "/org/freedesktop/NetworkManager/ActiveConnection/1",
            MockActiveConnection {
                conn_type: "802-11-wireless".to_owned(),
                id: "StudioNet".to_owned(),
                specific_object: ap_path,
                devices: vec![],
                state: 2,
            },
        )
        .serve_at(
            "/org/freedesktop/NetworkManager/AccessPoint/1",
            MockAccessPoint {
                ssid: b"StudioNet-5G".to_vec(),
                strength: 82,
            },
        )
        .build()
        .await
        .expect("start mock nm");

    // 3. Mock BlueZ with ObjectManager
    let bluez_state = Arc::new(Mutex::new(MockBluezState {
        powered: true,
        alias: "Test adapter".to_owned(),
        device_connected: true,
        device_alias: "WH-1000XM5".to_owned(),
    }));
    let _bluez_conn = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.bluez")
        .serve_at(
            "/",
            MockBluezObjectManager {
                state: Arc::clone(&bluez_state),
            },
        )
        .serve_at(
            "/org/bluez/hci0",
            MockBluezAdapter {
                state: Arc::clone(&bluez_state),
            },
        )
        .build()
        .await
        .expect("start mock bluez");

    // 4. Two mock MPRIS players (Paused + Playing) -> watcher must prefer Playing!
    let paused_cmds = Arc::new(Mutex::new(Vec::new()));
    let playing_cmds = Arc::new(Mutex::new(Vec::new()));
    let mpris_paused = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.mpris.MediaPlayer2.aaa_paused")
        .serve_at(
            "/org/mpris/MediaPlayer2",
            MockMprisPlayer {
                can_control: true,
                can_play: true,
                pausable: true,
                can_go_next: true,
                can_go_previous: false,
                playback_status: "Paused".to_owned(),
                title: "Paused Track".to_owned(),
                artists: vec!["Artist A".to_owned()],
                commands: Arc::clone(&paused_cmds),
            },
        )
        .build()
        .await
        .expect("start paused mpris");

    let mpris_playing = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.mpris.MediaPlayer2.zzz_playing")
        .serve_at(
            "/org/mpris/MediaPlayer2",
            MockMprisPlayer {
                can_control: true,
                can_play: true,
                pausable: true,
                can_go_next: true,
                can_go_previous: false,
                playback_status: "Playing".to_owned(),
                title: "Live Track".to_owned(),
                artists: vec!["Artist B".to_owned(), "Guest".to_owned()],
                commands: Arc::clone(&playing_cmds),
            },
        )
        .build()
        .await
        .expect("start playing mpris");

    let client = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("connect test client");

    let (event_tx, event_rx) = async_channel::bounded(32);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let power_h = tokio::spawn(run_power_watcher(
        client.clone(),
        event_tx.clone(),
        shutdown_rx.clone(),
    ));
    let net_h = tokio::spawn(run_network_watcher(
        client.clone(),
        event_tx.clone(),
        shutdown_rx.clone(),
    ));
    let bt_h = tokio::spawn(run_bluetooth_watcher(
        client.clone(),
        event_tx.clone(),
        shutdown_rx.clone(),
    ));
    let mpris_h = tokio::spawn(run_mpris_watcher(client.clone(), event_tx, shutdown_rx));

    let mut got_battery = None;
    let mut got_network = None;
    let mut got_bt = None;
    let mut got_media = None;

    tokio::time::timeout(Duration::from_secs(2), async {
        while got_battery.is_none()
            || got_network.is_none()
            || got_bt.is_none()
            || got_media.is_none()
        {
            match event_rx.recv().await.expect("event channel open") {
                ServiceEvent::Battery(Some(b)) => got_battery = Some(b),
                ServiceEvent::Network(n) if n.available => got_network = Some(n),
                ServiceEvent::Bluetooth(Some(bt)) => got_bt = Some(bt),
                ServiceEvent::Media(Some(m)) => got_media = Some(m),
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for initial mock service snapshots");

    assert_eq!(
        got_battery,
        Some(BatteryState {
            percent: 72,
            status: BatteryStatus::Discharging,
            time_to_empty_secs: Some(5400),
            time_to_full_secs: None,
            energy_rate_milliwatts: Some(14_250),
        })
    );
    assert_eq!(
        got_network,
        Some(NetworkState {
            available: true,
            kind: NetworkKind::Wifi,
            wifi_enabled: true,
            ssid: Some("StudioNet-5G".to_owned()),
            strength: Some(82),
        })
    );
    assert_eq!(
        got_bt,
        Some(BluetoothState {
            powered: true,
            adapter_name: Some("Test adapter".to_owned()),
            connected_devices: vec![BluetoothDevice {
                name: "WH-1000XM5".to_owned(),
                battery_percent: None,
                kind: BluetoothDeviceKind::Unknown,
            }],
        })
    );
    assert_eq!(
        got_media,
        Some(MediaState {
            art_url: None,
            player_name: "org.mpris.MediaPlayer2.zzz_playing".to_owned(),
            title: "Live Track".to_owned(),
            artist: "Artist B, Guest".to_owned(),
            status: PlaybackStatus::Playing,
            can_control: true,
            can_play_pause: true,
            can_go_next: true,
            can_go_previous: false,
        })
    );

    // Toggle Wi-Fi & Bluetooth via service commands and verify live property-change events arrive.
    set_wifi_enabled(&client, false)
        .await
        .expect("disable wifi");
    set_bluetooth_powered(&client, false)
        .await
        .expect("disable bluetooth");

    let mut saw_wifi_off = false;
    let mut saw_bt_off = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !(saw_wifi_off && saw_bt_off) {
            match event_rx.recv().await.expect("event channel open") {
                ServiceEvent::Network(n) if n.available && !n.wifi_enabled => saw_wifi_off = true,
                ServiceEvent::Bluetooth(Some(bt)) if !bt.powered => saw_bt_off = true,
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for Wi-Fi/Bluetooth toggle updates");

    // Trigger live UPower PropertiesChanged update and verify watcher publishes it.
    let upower_iface = upower_conn
        .object_server()
        .interface::<_, MockUPowerDevice>("/org/freedesktop/UPower/devices/DisplayDevice")
        .await
        .expect("resolve mock upower interface");
    {
        let mut dev = upower_iface.get_mut().await;
        dev.percentage = 99.6;
        dev.state = 4;
        dev.time_to_empty = 0;
        dev.energy_rate = 0.0;
        dev.percentage_changed(upower_iface.signal_emitter())
            .await
            .expect("emit percentage changed");
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Battery(Some(b)) = event_rx.recv().await.expect("event channel")
                && b.status == BatteryStatus::Full
            {
                assert_eq!(b.percent, 100);
                assert_eq!(b.energy_rate_milliwatts, None);
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for UPower live property update");

    // Send supported MPRIS commands to the active player, and verify unsupported capabilities
    // (CanGoPrevious == false) and non-MPRIS commands are refused cleanly.
    send_mpris_command(
        &client,
        "org.mpris.MediaPlayer2.zzz_playing",
        ServiceCommand::MediaPlayPause,
    )
    .await
    .expect("mpris play_pause");
    send_mpris_command(&client, "zzz_playing", ServiceCommand::MediaNext)
        .await
        .expect("mpris next with short player name");
    assert!(
        send_mpris_command(&client, "zzz_playing", ServiceCommand::MediaPrevious)
            .await
            .is_err(),
        "MediaPrevious must be rejected when CanGoPrevious == false"
    );
    assert!(
        send_mpris_command(&client, "zzz_playing", ServiceCommand::ToggleMute)
            .await
            .is_err(),
        "unsupported command must return Err"
    );
    assert_eq!(
        *playing_cmds.lock().expect("lock playing cmds"),
        vec!["PlayPause".to_owned(), "Next".to_owned()]
    );

    // Dropping the Playing player must fall back to the Paused player via NameOwnerChanged.
    drop(mpris_playing);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Media(Some(m)) = event_rx.recv().await.expect("event channel open")
                && m.player_name == "org.mpris.MediaPlayer2.aaa_paused"
            {
                assert_eq!(m.status, PlaybackStatus::Paused);
                assert_eq!(m.title, "Paused Track");
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for fallback to paused MPRIS player");

    // Dropping the remaining player must transition media back to None cleanly.
    drop(mpris_paused);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Media(None) = event_rx.recv().await.expect("event channel open") {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for Media(None) after last MPRIS player disconnected");

    shutdown_tx.send(true).expect("shutdown all watchers");
    for handle in [power_h, net_h, bt_h, mpris_h] {
        tokio::time::timeout(Duration::from_millis(500), handle)
            .await
            .expect("watcher prompt shutdown")
            .expect("watcher task panicked");
    }
}

struct HungMprisPlayer;

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl HungMprisPlayer {
    #[zbus(property)]
    async fn playback_status(&self) -> String {
        std::future::pending().await
    }
}

#[tokio::test]
async fn test_mpris_watcher_skips_hung_player_and_does_not_stall_bus() {
    let bus = PrivateDbus::start();

    // Unresponsive player named alphabetically first so sequential unguarded queries hit it first.
    let _hung_conn = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.mpris.MediaPlayer2.aaa_hung")
        .serve_at("/org/mpris/MediaPlayer2", HungMprisPlayer)
        .build()
        .await
        .expect("start hung mpris player");

    let healthy_conn = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.mpris.MediaPlayer2.zzz_healthy")
        .serve_at(
            "/org/mpris/MediaPlayer2",
            MockMprisPlayer {
                can_control: true,
                can_play: true,
                pausable: false,
                can_go_next: true,
                can_go_previous: false,
                playback_status: "Playing".to_owned(),
                title: "Responsive Track".to_owned(),
                artists: vec!["Healthy Artist".to_owned()],
                commands: Arc::new(Mutex::new(Vec::new())),
            },
        )
        .build()
        .await
        .expect("start healthy mpris player");

    let client = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("connect test client");

    let (event_tx, event_rx) = async_channel::bounded(16);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let mpris_h = tokio::spawn(run_mpris_watcher(client, event_tx, shutdown_rx));

    // Must skip `aaa_hung` within bounded timeout and deliver `zzz_healthy`.
    let got = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if let ServiceEvent::Media(Some(m)) = event_rx.recv().await.expect("event channel open")
            {
                return m;
            }
        }
    })
    .await
    .expect("mpris watcher stalled on hung player instead of delivering healthy player");
    assert_eq!(got.player_name, "org.mpris.MediaPlayer2.zzz_healthy");
    assert_eq!(got.title, "Responsive Track");
    assert!(
        !got.can_play_pause,
        "a playing stream cannot pause via CanPlay"
    );
    assert_eq!(got.status, PlaybackStatus::Playing);

    // Dropping the healthy player leaves ONLY the hung player; must degrade to Media(None) promptly.
    drop(healthy_conn);
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if let ServiceEvent::Media(None) = event_rx.recv().await.expect("event channel open") {
                break;
            }
        }
    })
    .await
    .expect("mpris watcher stalled when only hung player remained");

    shutdown_tx.send(true).expect("signal mpris shutdown");
    tokio::time::timeout(Duration::from_millis(500), mpris_h)
        .await
        .expect("mpris watcher did not exit promptly on shutdown")
        .expect("mpris watcher panicked");
}

#[tokio::test]
async fn rapid_audio_burst_direction_changes_and_mute_never_revert_to_stale_watcher_snapshot() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().expect("create private audio fixture dir");
    let state_path = dir.path().join("state.json");
    let lock_path = dir.path().join("state.lock");
    let sock_path = dir.path().join("sub.sock");
    let pid_path = dir.path().join("sub.pid");
    fs::write(
        &state_path,
        r#"{"volume":40,"muted":false,"mic_muted":false,"sink":"stub-sink"}"#,
    )
    .expect("write initial audio state");

    let stub_path = dir.path().join("pactl");
    let script = format!(
        r#"#!/usr/bin/env python3
import fcntl, json, os, socket, sys, time

STATE = {state:?}
LOCK = {lock:?}
SOCK = {sock:?}
PID = {pid:?}

def load_state():
    with open(STATE, "r", encoding="utf-8") as fh:
        return json.load(fh)

def save_state(data):
    tmp = STATE + ".tmp." + str(os.getpid())
    with open(tmp, "w", encoding="utf-8") as fh:
        json.dump(data, fh)
    os.replace(tmp, STATE)

def notify(line):
    if not os.path.exists(SOCK):
        return
    try:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
        s.sendto(line.encode("utf-8"), SOCK)
        s.close()
    except OSError:
        pass

args = sys.argv[1:]
if args == ["subscribe"]:
    if os.path.exists(SOCK):
        os.unlink(SOCK)
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
    srv.bind(SOCK)
    tmp_pid = PID + ".tmp." + str(os.getpid())
    with open(tmp_pid, "w", encoding="utf-8") as fh:
        fh.write(str(os.getpid()))
    os.replace(tmp_pid, PID)
    while True:
        data, _ = srv.recvfrom(4096)
        sys.stdout.write(data.decode("utf-8"))
        sys.stdout.flush()

with open(LOCK, "w", encoding="utf-8") as lfh:
    fcntl.flock(lfh, fcntl.LOCK_EX)
    st = load_state()
    if args == ["--format=json", "list", "sinks"]:
        # Small delay stresses overlap with concurrent pactl subscribe bursts.
        time.sleep(0.015)
        pct = int(st["volume"])
        val = int(round(pct * 65536 / 100))
        out = [{{
            "index": 1,
            "name": st["sink"],
            "description": "Private Fixture Sink",
            "mute": bool(st["muted"]),
            "volume": {{
                "front-left": {{"value": val, "value_percent": f"{{pct}}%"}},
                "front-right": {{"value": val, "value_percent": f"{{pct}}%"}},
            }},
        }}]
        print(json.dumps(out))
    elif args == ["get-default-sink"]:
        print(st["sink"])
    elif args == ["get-source-mute", "@DEFAULT_SOURCE@"]:
        print("Mute: " + ("yes" if st["mic_muted"] else "no"))
    elif len(args) == 3 and args[0] == "set-sink-volume":
        st["volume"] = int(args[2].rstrip("%"))
        save_state(st)
        notify("Event 'change' on sink #1\n")
    elif len(args) == 3 and args[0] == "set-sink-mute" and args[2] == "toggle":
        st["muted"] = not bool(st["muted"])
        save_state(st)
        notify("Event 'change' on sink #1\n")
    elif len(args) == 3 and args[0] == "set-source-mute" and args[2] == "toggle":
        st["mic_muted"] = not bool(st["mic_muted"])
        save_state(st)
        notify("Event 'change' on source #2\n")
    else:
        sys.stderr.write(f"unexpected args: {{args}}\n")
        sys.exit(1)
"#,
        state = state_path.to_str().expect("utf8 state path"),
        lock = lock_path.to_str().expect("utf8 lock path"),
        sock = sock_path.to_str().expect("utf8 sock path"),
        pid = pid_path.to_str().expect("utf8 pid path"),
    );
    fs::write(&stub_path, script).expect("write private pactl stub");
    fs::set_permissions(&stub_path, fs::Permissions::from_mode(0o700)).expect("chmod stub");

    let stub_program = stub_path.to_str().expect("utf8 stub path").to_owned();
    let sync = AudioSync::new();
    let (event_tx, event_rx) = async_channel::bounded(128);
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    let watcher_program = stub_program.clone();
    let watcher_sync = sync.clone();
    let watcher_tx = event_tx.clone();
    let watcher_shutdown = shutdown_rx.clone();
    let watcher_task = tokio::spawn(async move {
        run_audio_watcher_with_program_and_sync(
            &watcher_program,
            watcher_tx,
            watcher_shutdown,
            watcher_sync,
        )
        .await;
    });

    // Wait for initial 40% snapshot and active subscribe listener.
    let initial = tokio::time::timeout(Duration::from_secs(3), event_rx.recv())
        .await
        .expect("timed out waiting for initial audio state")
        .expect("event channel open");
    assert!(
        matches!(&initial, ServiceEvent::Audio(Some(s)) if s.volume_percent == 40 && !s.muted && s.mic_muted == Some(false)),
        "unexpected initial audio snapshot: {initial:?}"
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while !pid_path.is_file() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("timed out waiting for private pactl subscribe pid");

    let commands = [
        ServiceCommand::AdjustVolume(5),
        ServiceCommand::AdjustVolume(5),
        ServiceCommand::AdjustVolume(5),
        ServiceCommand::AdjustVolume(5),
        ServiceCommand::AdjustVolume(5),
        ServiceCommand::AdjustVolume(5), // 70%
        ServiceCommand::AdjustVolume(-5),
        ServiceCommand::AdjustVolume(-5), // 60%
        ServiceCommand::ToggleMute,       // 60%, muted
        ServiceCommand::AdjustVolume(5),  // 65%, muted
        ServiceCommand::ToggleMute,       // 65%, unmuted
        ServiceCommand::ToggleMicMute,    // 65%, mic muted
        ServiceCommand::AdjustVolume(-5),
        ServiceCommand::AdjustVolume(-5), // 55%, mic muted
        ServiceCommand::AdjustVolume(10),
        ServiceCommand::AdjustVolume(10),
        ServiceCommand::AdjustVolume(10),
        ServiceCommand::AdjustVolume(10),
        ServiceCommand::AdjustVolume(10), // clamped at 100%
        ServiceCommand::AdjustVolume(-5), // direction change off clamp -> 95%
    ];

    for cmd in commands {
        let keep_going = execute_audio_command_with_program(
            &stub_program,
            cmd,
            100,
            &sync,
            &event_tx,
            &mut shutdown_rx,
        )
        .await
        .expect("private pactl command succeeded");
        assert!(keep_going, "command loop unexpectedly cancelled");
    }

    // Wait comfortably past SUBSCRIBE_DEBOUNCE plus full stub query latency so any
    // trailing watcher refresh completes before checking the emitted event stream.
    tokio::time::sleep(Duration::from_millis(350)).await;

    let mut observed: Vec<AudioState> = Vec::new();
    while let Ok(evt) = event_rx.try_recv() {
        if let ServiceEvent::Audio(Some(state)) = evt {
            observed.push(state);
        }
    }

    assert!(
        !observed.is_empty(),
        "expected audio events during rapid burst"
    );
    let expected_steps: &[(u16, bool, bool)] = &[
        (45, false, false),
        (50, false, false),
        (55, false, false),
        (60, false, false),
        (65, false, false),
        (70, false, false),
        (65, false, false),
        (60, false, false),
        (60, true, false),
        (65, true, false),
        (65, false, false),
        (65, false, true),
        (60, false, true),
        (55, false, true),
        (65, false, true),
        (75, false, true),
        (85, false, true),
        (95, false, true),
        (100, false, true),
        (95, false, true),
    ];
    let observed_tuples: Vec<(u16, bool, bool)> = observed
        .iter()
        .map(|s| {
            (
                s.volume_percent,
                s.muted,
                s.mic_muted.expect("fixture provides a default source"),
            )
        })
        .collect();
    assert_eq!(
        observed_tuples, expected_steps,
        "rapid burst events must stay strictly ordered with zero stale watcher rollbacks or duplicates"
    );

    let sub_pid: u32 = fs::read_to_string(&pid_path)
        .expect("read subscribe pid")
        .trim()
        .parse()
        .expect("parse subscribe pid");

    shutdown_tx.send(true).expect("signal audio shutdown");
    tokio::time::timeout(Duration::from_secs(1), watcher_task)
        .await
        .expect("audio watcher did not exit promptly")
        .expect("audio watcher panicked");
    assert!(
        !Path::new(&format!("/proc/{sub_pid}")).exists(),
        "private pactl subscribe PID {sub_pid} must be reaped on shutdown"
    );
}

struct MockSysfsLogindSession {
    device_dir: std::path::PathBuf,
    calls: Arc<Mutex<Vec<(String, String, u32)>>>,
}

#[zbus::interface(name = "org.freedesktop.login1.Session")]
impl MockSysfsLogindSession {
    fn set_brightness(
        &self,
        subsystem: &str,
        name: &str,
        brightness: u32,
    ) -> zbus::fdo::Result<()> {
        if subsystem != "backlight" {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "unexpected subsystem: {subsystem}"
            )));
        }
        let tmp_path = self.device_dir.join("brightness.tmp");
        let dst_path = self.device_dir.join("brightness");
        fs::write(&tmp_path, format!("{brightness}\n"))
            .and_then(|()| fs::rename(&tmp_path, &dst_path))
            .map_err(|err| zbus::fdo::Error::IOError(err.to_string()))?;
        self.calls.lock().expect("lock calls").push((
            subsystem.to_owned(),
            name.to_owned(),
            brightness,
        ));
        Ok(())
    }
}

#[tokio::test]
async fn rapid_brightness_burst_and_direction_changes_settle_on_latest_sysfs_level() {
    assert_eq!(apply_brightness_delta(50, 5), 55);
    assert_eq!(apply_brightness_delta(98, 5), 100);
    assert_eq!(apply_brightness_delta(3, -10), 1);

    let sysfs_root = TempDir::new().expect("create private backlight root");
    let dev_dir = sysfs_root.path().join("intel_backlight");
    fs::create_dir(&dev_dir).expect("create intel_backlight dir");
    fs::write(dev_dir.join("max_brightness"), "1000\n").expect("write max_brightness");
    fs::write(dev_dir.join("brightness"), "500\n").expect("write initial brightness");

    let dev =
        discover_backlight_from_env(Some(sysfs_root.path().to_str().expect("utf8 sysfs root")))
            .expect("discover private backlight device");
    assert_eq!(
        dev,
        BacklightDevice {
            name: "intel_backlight".to_owned(),
            path: dev_dir.clone(),
        }
    );

    let bus = PrivateDbus::start();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let _server = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.freedesktop.login1")
        .serve_at(
            "/org/freedesktop/login1/session/auto",
            MockSysfsLogindSession {
                device_dir: dev_dir.clone(),
                calls: Arc::clone(&calls),
            },
        )
        .build()
        .await
        .expect("start mock logind session");

    let client = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("connect backlight client");

    let sequence: &[(ServiceCommand, u8)] = &[
        (ServiceCommand::AdjustBrightness(5), 55),
        (ServiceCommand::AdjustBrightness(5), 60),
        (ServiceCommand::AdjustBrightness(5), 65),
        (ServiceCommand::AdjustBrightness(5), 70),
        (ServiceCommand::AdjustBrightness(5), 75),
        (ServiceCommand::AdjustBrightness(5), 80),
        (ServiceCommand::AdjustBrightness(-5), 75),
        (ServiceCommand::AdjustBrightness(-5), 70),
        (ServiceCommand::AdjustBrightness(-5), 65),
        (ServiceCommand::AdjustBrightness(15), 80),
        (ServiceCommand::AdjustBrightness(15), 95),
        (ServiceCommand::AdjustBrightness(15), 100),
        (ServiceCommand::AdjustBrightness(15), 100),
        (ServiceCommand::AdjustBrightness(-5), 95),
        (ServiceCommand::AdjustBrightness(-5), 90),
        (ServiceCommand::AdjustBrightness(-50), 40),
        (ServiceCommand::AdjustBrightness(-50), 1),
        (ServiceCommand::AdjustBrightness(-50), 1),
        (ServiceCommand::AdjustBrightness(24), 25),
    ];

    let mut last_state: Option<BacklightState> = None;
    for (cmd, expected_pct) in sequence {
        let updated = apply_brightness_command(&client, &dev, cmd.clone())
            .await
            .expect("brightness command succeeded")
            .expect("brightness state present");
        assert_eq!(updated.percent, *expected_pct);
        last_state = Some(updated);
    }

    let final_state = last_state.expect("at least one brightness update");
    assert_eq!(final_state.percent, 25);
    assert_eq!(final_state.raw, 250);
    assert_eq!(read_backlight_state(&dev), Some(final_state));
    assert_eq!(calls.lock().expect("lock calls").len(), sequence.len());
}

struct DynamicHeadsetState {
    headset_connected: bool,
    headset_battery: Option<u8>,
    legacy_connected: bool,
}

struct DynamicBluezObjectManager {
    state: Arc<Mutex<DynamicHeadsetState>>,
}

#[zbus::interface(name = "org.freedesktop.DBus.ObjectManager")]
impl DynamicBluezObjectManager {
    fn get_managed_objects(&self) -> zbus::fdo::Result<ManagedObjects> {
        let guard = self.state.lock().expect("lock dynamic bluez state");
        let mut objects = ManagedObjects::new();

        let mut adapter_props = HashMap::new();
        adapter_props.insert("Powered".to_owned(), OwnedVariant::from(true));
        adapter_props.insert("Alias".to_owned(), OwnedVariant::from(Str::from("hci0")));
        let mut adapter_ifaces = HashMap::new();
        adapter_ifaces.insert(
            OwnedInterfaceName::try_from("org.bluez.Adapter1").expect("adapter iface"),
            adapter_props,
        );
        objects.insert(
            OwnedObjectPath::try_from("/org/bluez/hci0").expect("adapter path"),
            adapter_ifaces,
        );

        let mut headset_props = HashMap::new();
        headset_props.insert(
            "Connected".to_owned(),
            OwnedVariant::from(guard.headset_connected),
        );
        headset_props.insert(
            "Alias".to_owned(),
            OwnedVariant::from(Str::from("WH-1000XM5")),
        );
        headset_props.insert(
            "Icon".to_owned(),
            OwnedVariant::from(Str::from("audio-headset")),
        );
        let mut headset_ifaces = HashMap::new();
        headset_ifaces.insert(
            OwnedInterfaceName::try_from("org.bluez.Device1").expect("device iface"),
            headset_props,
        );
        if let Some(pct) = guard.headset_battery {
            let mut bat_props = HashMap::new();
            bat_props.insert("Percentage".to_owned(), OwnedVariant::from(pct));
            headset_ifaces.insert(
                OwnedInterfaceName::try_from("org.bluez.Battery1").expect("battery iface"),
                bat_props,
            );
        }
        objects.insert(
            OwnedObjectPath::try_from("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01")
                .expect("headset path"),
            headset_ifaces,
        );

        let mut legacy_props = HashMap::new();
        legacy_props.insert(
            "Connected".to_owned(),
            OwnedVariant::from(guard.legacy_connected),
        );
        legacy_props.insert(
            "Alias".to_owned(),
            OwnedVariant::from(Str::from("Legacy Headset")),
        );
        legacy_props.insert(
            "Icon".to_owned(),
            OwnedVariant::from(Str::from("audio-headphones")),
        );
        let mut legacy_ifaces = HashMap::new();
        legacy_ifaces.insert(
            OwnedInterfaceName::try_from("org.bluez.Device1").expect("device iface"),
            legacy_props,
        );
        objects.insert(
            OwnedObjectPath::try_from("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_02")
                .expect("legacy path"),
            legacy_ifaces,
        );

        Ok(objects)
    }

    #[zbus(signal)]
    async fn interfaces_added(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        object_path: OwnedObjectPath,
        interfaces: HashMap<OwnedInterfaceName, HashMap<String, OwnedVariant>>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn interfaces_removed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        object_path: OwnedObjectPath,
        interfaces: Vec<OwnedInterfaceName>,
    ) -> zbus::Result<()>;
}

struct DynamicBluezDevice {
    state: Arc<Mutex<DynamicHeadsetState>>,
    is_legacy: bool,
}

#[zbus::interface(name = "org.bluez.Device1")]
impl DynamicBluezDevice {
    #[zbus(property)]
    fn connected(&self) -> bool {
        let guard = self.state.lock().expect("lock dynamic bluez state");
        if self.is_legacy {
            guard.legacy_connected
        } else {
            guard.headset_connected
        }
    }
}

struct DynamicBluezBattery {
    state: Arc<Mutex<DynamicHeadsetState>>,
}

#[zbus::interface(name = "org.bluez.Battery1")]
impl DynamicBluezBattery {
    #[zbus(property)]
    fn percentage(&self) -> u8 {
        self.state
            .lock()
            .expect("lock dynamic bluez state")
            .headset_battery
            .unwrap_or(255)
    }
}

#[tokio::test]
async fn bluetooth_watcher_tracks_headset_battery_updates_and_reconnects() {
    let bus = PrivateDbus::start();
    let state = Arc::new(Mutex::new(DynamicHeadsetState {
        headset_connected: true,
        headset_battery: Some(84),
        legacy_connected: false,
    }));

    let headset_path = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01";
    let legacy_path = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_02";
    let server = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.bluez")
        .serve_at(
            "/",
            DynamicBluezObjectManager {
                state: Arc::clone(&state),
            },
        )
        .serve_at(
            headset_path,
            DynamicBluezDevice {
                state: Arc::clone(&state),
                is_legacy: false,
            },
        )
        .serve_at(
            headset_path,
            DynamicBluezBattery {
                state: Arc::clone(&state),
            },
        )
        .serve_at(
            legacy_path,
            DynamicBluezDevice {
                state: Arc::clone(&state),
                is_legacy: true,
            },
        )
        .build()
        .await
        .expect("start dynamic mock bluez");

    let client = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("connect test client");

    let (event_tx, event_rx) = async_channel::bounded(16);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let bt_h = tokio::spawn(run_bluetooth_watcher(client, event_tx, shutdown_rx));

    async fn wait_for_bt(
        rx: &async_channel::Receiver<ServiceEvent>,
        pred: impl Fn(&BluetoothState) -> bool,
    ) -> BluetoothState {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let ServiceEvent::Bluetooth(Some(bt)) = rx.recv().await.expect("channel open")
                    && pred(&bt)
                {
                    return bt;
                }
            }
        })
        .await
        .expect("timed out waiting for expected Bluetooth snapshot")
    }

    // 1. Initial connected headset with Battery1 = 84%.
    let initial = wait_for_bt(&event_rx, |bt| {
        bt.connected_devices.len() == 1 && bt.connected_devices[0].battery_percent == Some(84)
    })
    .await;
    assert_eq!(initial.connected_devices[0].name, "WH-1000XM5");
    assert_eq!(
        initial.connected_devices[0].kind,
        BluetoothDeviceKind::Headset
    );

    // 2. Live Battery1::Percentage change (84% -> 72%) triggers PropertiesChanged refresh.
    state.lock().expect("lock").headset_battery = Some(72);
    let bat_iface = server
        .object_server()
        .interface::<_, DynamicBluezBattery>(headset_path)
        .await
        .expect("battery iface");
    bat_iface
        .get()
        .await
        .percentage_changed(bat_iface.signal_emitter())
        .await
        .expect("emit battery changed");
    let drained = wait_for_bt(&event_rx, |bt| {
        bt.connected_devices.first().and_then(|d| d.battery_percent) == Some(72)
    })
    .await;
    assert_eq!(drained.connected_devices[0].battery_percent, Some(72));

    // 3. Headset disconnects even while stale Battery1 still exists -> removed cleanly.
    state.lock().expect("lock").headset_connected = false;
    let dev_iface = server
        .object_server()
        .interface::<_, DynamicBluezDevice>(headset_path)
        .await
        .expect("device iface");
    dev_iface
        .get()
        .await
        .connected_changed(dev_iface.signal_emitter())
        .await
        .expect("emit disconnect");
    let disconnected = wait_for_bt(&event_rx, |bt| bt.connected_devices.is_empty()).await;
    assert!(disconnected.connected_devices.is_empty());

    // 4. Reconnect before Battery1 is ready -> connected with None (NOT stale 72% or 0%).
    {
        let mut guard = state.lock().expect("lock");
        guard.headset_connected = true;
        guard.headset_battery = None;
    }
    dev_iface
        .get()
        .await
        .connected_changed(dev_iface.signal_emitter())
        .await
        .expect("emit reconnect");
    let reconnected_no_bat = wait_for_bt(&event_rx, |bt| {
        bt.connected_devices.len() == 1 && bt.connected_devices[0].battery_percent.is_none()
    })
    .await;
    assert_eq!(
        reconnected_no_bat.connected_devices[0].battery_percent,
        None
    );

    // 5. BlueZ attaches Battery1 later via InterfacesAdded -> updates live to 61%.
    state.lock().expect("lock").headset_battery = Some(61);
    let om_iface = server
        .object_server()
        .interface::<_, DynamicBluezObjectManager>("/")
        .await
        .expect("om iface");
    let mut added = HashMap::new();
    added.insert(
        OwnedInterfaceName::try_from("org.bluez.Battery1").expect("iface"),
        HashMap::from([("Percentage".to_owned(), OwnedVariant::from(61u8))]),
    );
    DynamicBluezObjectManager::interfaces_added(
        om_iface.signal_emitter(),
        OwnedObjectPath::try_from(headset_path).expect("path"),
        added,
    )
    .await
    .expect("emit interfaces_added");
    let after_added = wait_for_bt(&event_rx, |bt| {
        bt.connected_devices.first().and_then(|d| d.battery_percent) == Some(61)
    })
    .await;
    assert_eq!(after_added.connected_devices[0].battery_percent, Some(61));

    // 6. Second headset without battery support connects alongside the first.
    state.lock().expect("lock").legacy_connected = true;
    let legacy_iface = server
        .object_server()
        .interface::<_, DynamicBluezDevice>(legacy_path)
        .await
        .expect("legacy iface");
    legacy_iface
        .get()
        .await
        .connected_changed(legacy_iface.signal_emitter())
        .await
        .expect("emit legacy connect");
    let both = wait_for_bt(&event_rx, |bt| bt.connected_devices.len() == 2).await;
    assert_eq!(both.connected_devices[0].name, "Legacy Headset");
    assert_eq!(both.connected_devices[0].battery_percent, None);
    assert_eq!(both.connected_devices[1].name, "WH-1000XM5");
    assert_eq!(both.connected_devices[1].battery_percent, Some(61));

    // 7. Battery1 removed while headset stays connected -> reverts to None cleanly.
    state.lock().expect("lock").headset_battery = None;
    DynamicBluezObjectManager::interfaces_removed(
        om_iface.signal_emitter(),
        OwnedObjectPath::try_from(headset_path).expect("path"),
        vec![OwnedInterfaceName::try_from("org.bluez.Battery1").expect("iface")],
    )
    .await
    .expect("emit interfaces_removed");
    let cleared = wait_for_bt(&event_rx, |bt| {
        bt.connected_devices.len() == 2
            && bt
                .connected_devices
                .iter()
                .all(|d| d.battery_percent.is_none())
    })
    .await;
    assert!(
        cleared
            .connected_devices
            .iter()
            .all(|d| d.battery_percent.is_none())
    );

    shutdown_tx.send(true).expect("signal bt shutdown");
    tokio::time::timeout(Duration::from_millis(500), bt_h)
        .await
        .expect("bt watcher did not exit promptly")
        .expect("bt watcher panicked");
}

struct MockPowerProfilesState {
    active_profile: String,
    profiles: Vec<String>,
    performance_degraded: String,
    set_calls: Vec<String>,
}

fn encode_profiles_dicts(profiles: &[String]) -> Vec<HashMap<String, OwnedVariant>> {
    profiles
        .iter()
        .map(|name| {
            HashMap::from([(
                "Profile".to_owned(),
                OwnedVariant::from(Str::from(name.clone())),
            )])
        })
        .collect()
}

struct MockUPowerPowerProfiles {
    state: Arc<Mutex<MockPowerProfilesState>>,
}

#[zbus::interface(name = "org.freedesktop.UPower.PowerProfiles")]
impl MockUPowerPowerProfiles {
    #[zbus(property)]
    fn active_profile(&self) -> String {
        self.state
            .lock()
            .expect("lock power profiles")
            .active_profile
            .clone()
    }

    #[zbus(property)]
    fn set_active_profile(&mut self, value: String) -> zbus::fdo::Result<()> {
        let mut st = self.state.lock().expect("lock power profiles");
        st.set_calls.push(value.clone());
        if !st.profiles.iter().any(|p| p == &value) {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "unsupported profile `{value}`"
            )));
        }
        st.active_profile = value;
        Ok(())
    }

    #[zbus(property)]
    fn profiles(&self) -> Vec<HashMap<String, OwnedVariant>> {
        let st = self.state.lock().expect("lock power profiles");
        encode_profiles_dicts(&st.profiles)
    }

    #[zbus(property)]
    fn performance_degraded(&self) -> String {
        self.state
            .lock()
            .expect("lock power profiles")
            .performance_degraded
            .clone()
    }
}

struct MockHadessPowerProfiles {
    state: Arc<Mutex<MockPowerProfilesState>>,
}

#[zbus::interface(name = "net.hadess.PowerProfiles")]
impl MockHadessPowerProfiles {
    #[zbus(property)]
    fn active_profile(&self) -> String {
        self.state
            .lock()
            .expect("lock legacy power profiles")
            .active_profile
            .clone()
    }

    #[zbus(property)]
    fn set_active_profile(&mut self, value: String) -> zbus::fdo::Result<()> {
        let mut st = self.state.lock().expect("lock legacy power profiles");
        st.set_calls.push(value.clone());
        if !st.profiles.iter().any(|p| p == &value) {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "unsupported profile `{value}`"
            )));
        }
        st.active_profile = value;
        Ok(())
    }

    #[zbus(property)]
    fn profiles(&self) -> Vec<HashMap<String, OwnedVariant>> {
        let st = self.state.lock().expect("lock legacy power profiles");
        encode_profiles_dicts(&st.profiles)
    }

    #[zbus(property)]
    fn performance_degraded(&self) -> String {
        self.state
            .lock()
            .expect("lock legacy power profiles")
            .performance_degraded
            .clone()
    }
}

#[test]
fn power_profile_mocks_record_rejected_setter_attempts_without_changing_active_profile() {
    let state = Arc::new(Mutex::new(MockPowerProfilesState {
        active_profile: "balanced".to_owned(),
        profiles: vec!["balanced".to_owned()],
        performance_degraded: String::new(),
        set_calls: Vec::new(),
    }));
    let mut upower = MockUPowerPowerProfiles {
        state: Arc::clone(&state),
    };
    let mut hadess = MockHadessPowerProfiles {
        state: Arc::clone(&state),
    };

    assert!(matches!(
        upower.set_active_profile("performance".to_owned()),
        Err(zbus::fdo::Error::InvalidArgs(_))
    ));
    assert!(matches!(
        hadess.set_active_profile("power-saver".to_owned()),
        Err(zbus::fdo::Error::InvalidArgs(_))
    ));
    let st = state.lock().expect("lock power profiles");
    assert_eq!(st.set_calls, ["performance", "power-saver"]);
    assert_eq!(st.active_profile, "balanced");
}

#[tokio::test]
async fn power_profiles_watcher_tracks_external_changes_legacy_fallback_and_service_recovery() {
    // Pure projection edge cases: empty/unrecognized profiles -> None; dedup + sanitize reason.
    assert_eq!(project_power_profiles(&HashMap::new()), None);
    let raw_profiles = vec![
        HashMap::from([(
            "Profile".to_owned(),
            OwnedVariant::from(Str::from("performance")),
        )]),
        HashMap::from([(
            "Profile".to_owned(),
            OwnedVariant::from(Str::from("unknown-mode")),
        )]),
        HashMap::from([(
            "Profile".to_owned(),
            OwnedVariant::from(Str::from("power-saver")),
        )]),
        HashMap::from([(
            "Profile".to_owned(),
            OwnedVariant::from(Str::from("power-saver")),
        )]),
    ];
    let props = HashMap::from([
        (
            "Profiles".to_owned(),
            OwnedVariant::try_from(Variant::from(raw_profiles)).expect("encode profiles"),
        ),
        (
            "ActiveProfile".to_owned(),
            OwnedVariant::from(Str::from("balanced")),
        ),
        (
            "PerformanceDegraded".to_owned(),
            OwnedVariant::from(Str::from("lap-\u{202e}detected\n")),
        ),
    ]);
    assert_eq!(
        project_power_profiles(&props),
        Some(PowerProfilesState {
            active: None,
            available: vec![PowerProfile::PowerSaver, PowerProfile::Performance],
            performance_degraded: Some("lap-detected".to_owned()),
        })
    );

    let bus = PrivateDbus::start();
    let upower_state = Arc::new(Mutex::new(MockPowerProfilesState {
        active_profile: "balanced".to_owned(),
        profiles: vec!["power-saver".to_owned(), "balanced".to_owned()],
        performance_degraded: String::new(),
        set_calls: Vec::new(),
    }));
    let upower_conn = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.freedesktop.UPower.PowerProfiles")
        .serve_at(
            "/org/freedesktop/UPower/PowerProfiles",
            MockUPowerPowerProfiles {
                state: Arc::clone(&upower_state),
            },
        )
        .build()
        .await
        .expect("start mock UPower PowerProfiles");

    let client = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("connect test client");

    let (event_tx, event_rx) = async_channel::bounded(32);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let watcher_h = tokio::spawn(run_power_profiles_watcher(
        client.clone(),
        event_tx,
        shutdown_rx,
    ));

    // Initial snapshot reflects only supported profiles (no performance).
    let initial = tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
        .await
        .expect("initial power profiles event")
        .expect("channel open");
    assert_eq!(
        initial,
        ServiceEvent::PowerProfiles(Some(PowerProfilesState {
            active: Some(PowerProfile::Balanced),
            available: vec![PowerProfile::PowerSaver, PowerProfile::Balanced],
            performance_degraded: None,
        }))
    );

    // Requesting unsupported profile is refused without mutating ActiveProfile on the bus.
    assert!(
        set_power_profile(&client, PowerProfile::Performance)
            .await
            .is_err(),
        "unsupported power profile must return Err"
    );
    assert!(
        upower_state
            .lock()
            .expect("lock upower state")
            .set_calls
            .is_empty(),
        "unsupported profile must not invoke ActiveProfile setter"
    );

    // Switching to a supported profile succeeds and updates watcher state.
    let after_set = set_power_profile(&client, PowerProfile::PowerSaver)
        .await
        .expect("switch to power-saver");
    assert_eq!(
        after_set,
        Some(PowerProfilesState {
            active: Some(PowerProfile::PowerSaver),
            available: vec![PowerProfile::PowerSaver, PowerProfile::Balanced],
            performance_degraded: None,
        })
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::PowerProfiles(Some(st)) =
                event_rx.recv().await.expect("channel open")
                && st.active == Some(PowerProfile::PowerSaver)
            {
                break;
            }
        }
    })
    .await
    .expect("watcher should observe switch to power-saver");

    // External PropertiesChanged for Profiles and PerformanceDegraded independently (including
    // clearing PerformanceDegraded back to empty string -> None).
    let upower_iface = upower_conn
        .object_server()
        .interface::<_, MockUPowerPowerProfiles>("/org/freedesktop/UPower/PowerProfiles")
        .await
        .expect("resolve upower power profiles interface");
    {
        let mut st = upower_state.lock().expect("lock upower state");
        st.profiles.push("performance".to_owned());
    }
    {
        let iface = upower_iface.get().await;
        iface
            .profiles_changed(upower_iface.signal_emitter())
            .await
            .expect("emit profiles_changed");
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::PowerProfiles(Some(st)) =
                event_rx.recv().await.expect("channel open")
                && st.available.contains(&PowerProfile::Performance)
            {
                assert_eq!(st.active, Some(PowerProfile::PowerSaver));
                assert_eq!(st.performance_degraded, None);
                break;
            }
        }
    })
    .await
    .expect("watcher should reflect independent Profiles PropertiesChanged");

    {
        let mut st = upower_state.lock().expect("lock upower state");
        st.performance_degraded = "high-operating-temperature".to_owned();
    }
    {
        let iface = upower_iface.get().await;
        iface
            .performance_degraded_changed(upower_iface.signal_emitter())
            .await
            .expect("emit performance_degraded_changed");
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::PowerProfiles(Some(st)) =
                event_rx.recv().await.expect("channel open")
                && st.performance_degraded.as_deref() == Some("high-operating-temperature")
            {
                break;
            }
        }
    })
    .await
    .expect("watcher should reflect independent PerformanceDegraded PropertiesChanged");

    {
        let mut st = upower_state.lock().expect("lock upower state");
        st.performance_degraded.clear();
        st.active_profile = "performance".to_owned();
    }
    {
        let iface = upower_iface.get().await;
        iface
            .performance_degraded_changed(upower_iface.signal_emitter())
            .await
            .expect("emit cleared performance_degraded_changed");
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::PowerProfiles(Some(st)) =
                event_rx.recv().await.expect("channel open")
                && st.active == Some(PowerProfile::Performance)
                && st.performance_degraded.is_none()
            {
                break;
            }
        }
    })
    .await
    .expect("watcher should clear PerformanceDegraded back to None");

    // Start legacy net.hadess.PowerProfiles simultaneously while UPower is still owned:
    // UPower must retain precedence for both reads and writes, and dropping UPower must fall
    // back directly to Hadess without emitting None in between.
    let hadess_state = Arc::new(Mutex::new(MockPowerProfilesState {
        active_profile: "balanced".to_owned(),
        profiles: vec![
            "power-saver".to_owned(),
            "balanced".to_owned(),
            "performance".to_owned(),
        ],
        performance_degraded: String::new(),
        set_calls: Vec::new(),
    }));
    let hadess_conn = zbus::connection::Builder::address(bus.address.as_str())
        .name("net.hadess.PowerProfiles")
        .serve_at(
            "/net/hadess/PowerProfiles",
            MockHadessPowerProfiles {
                state: Arc::clone(&hadess_state),
            },
        )
        .build()
        .await
        .expect("start simultaneous legacy hadess PowerProfiles");

    let while_both_owned = set_power_profile(&client, PowerProfile::Balanced)
        .await
        .expect("set profile while both endpoints owned");
    assert_eq!(
        while_both_owned.as_ref().and_then(|s| s.active),
        Some(PowerProfile::Balanced)
    );
    assert_eq!(
        upower_state
            .lock()
            .expect("lock upower state")
            .active_profile,
        "balanced",
        "UPower endpoint must take precedence for writes when both endpoints exist"
    );
    assert!(
        hadess_state
            .lock()
            .expect("lock hadess state")
            .set_calls
            .is_empty(),
        "legacy Hadess endpoint must not receive writes while UPower is owned"
    );
    // Drain the watcher update to Balanced before dropping UPower.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::PowerProfiles(Some(st)) =
                event_rx.recv().await.expect("channel open")
                && st.active == Some(PowerProfile::Balanced)
            {
                break;
            }
        }
    })
    .await
    .expect("watcher reflects UPower switch to balanced");

    // Set Hadess to power-saver externally so dropping UPower visibly transitions directly to Hadess.
    hadess_state
        .lock()
        .expect("lock hadess state")
        .active_profile = "power-saver".to_owned();
    drop(upower_iface);
    drop(upower_conn);

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match event_rx.recv().await.expect("channel open") {
                ServiceEvent::PowerProfiles(None) => {
                    panic!("must fall back directly to live Hadess without emitting None");
                }
                ServiceEvent::PowerProfiles(Some(st))
                    if st.active == Some(PowerProfile::PowerSaver) =>
                {
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("dropping UPower should seamlessly fall back to legacy Hadess");

    let legacy_updated = set_power_profile(&client, PowerProfile::Performance)
        .await
        .expect("set profile on legacy endpoint");
    assert_eq!(
        legacy_updated.as_ref().and_then(|s| s.active),
        Some(PowerProfile::Performance)
    );
    // Let the watcher publish the intermediate state before reverting to power-saver.
    let legacy_event = tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
        .await
        .expect("watcher should publish Performance on Hadess")
        .expect("channel open");
    assert_eq!(legacy_event, ServiceEvent::PowerProfiles(legacy_updated));

    // External PropertiesChanged on the legacy endpoint after fallback.
    let hadess_iface = hadess_conn
        .object_server()
        .interface::<_, MockHadessPowerProfiles>("/net/hadess/PowerProfiles")
        .await
        .expect("resolve hadess interface");
    {
        hadess_state
            .lock()
            .expect("lock hadess state")
            .active_profile = "power-saver".to_owned();
    }
    {
        let iface = hadess_iface.get().await;
        iface
            .active_profile_changed(hadess_iface.signal_emitter())
            .await
            .expect("emit legacy active_profile_changed");
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::PowerProfiles(Some(st)) =
                event_rx.recv().await.expect("channel open")
                && st.active == Some(PowerProfile::PowerSaver)
            {
                break;
            }
        }
    })
    .await
    .expect("watcher should reflect external change on legacy endpoint");

    // Re-acquiring UPower reclaims precedence immediately.
    let upower_reclaimed_state = Arc::new(Mutex::new(MockPowerProfilesState {
        active_profile: "balanced".to_owned(),
        profiles: vec!["power-saver".to_owned(), "balanced".to_owned()],
        performance_degraded: String::new(),
        set_calls: Vec::new(),
    }));
    let upower_reclaimed_conn = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.freedesktop.UPower.PowerProfiles")
        .serve_at(
            "/org/freedesktop/UPower/PowerProfiles",
            MockUPowerPowerProfiles {
                state: Arc::clone(&upower_reclaimed_state),
            },
        )
        .build()
        .await
        .expect("restart UPower PowerProfiles");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::PowerProfiles(Some(st)) =
                event_rx.recv().await.expect("channel open")
                && st.active == Some(PowerProfile::Balanced)
                && st.available == vec![PowerProfile::PowerSaver, PowerProfile::Balanced]
            {
                break;
            }
        }
    })
    .await
    .expect("re-acquiring UPower must reclaim precedence over Hadess");

    // Dropping both endpoints degrades cleanly to PowerProfiles(None).
    drop(upower_reclaimed_conn);
    drop(hadess_iface);
    drop(hadess_conn);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::PowerProfiles(None) = event_rx.recv().await.expect("channel open")
            {
                break;
            }
        }
    })
    .await
    .expect("watcher should emit PowerProfiles(None) when all services disappear");
    assert_eq!(
        set_power_profile(&client, PowerProfile::Balanced)
            .await
            .expect("absent service returns Ok(None)"),
        None
    );

    shutdown_tx.send(true).expect("shutdown watcher");
    tokio::time::timeout(Duration::from_millis(500), watcher_h)
        .await
        .expect("power profiles watcher prompt shutdown")
        .expect("power profiles watcher panicked");
}

#[tokio::test]
async fn mpris_enforces_capabilities_reflects_external_changes_and_recovers_on_player_exit() {
    // Missing capability properties fail closed to false.
    let mut media = extract_mpris_media("org.mpris.MediaPlayer2.bare", "Playing", &HashMap::new());
    apply_mpris_capabilities(&mut media, &HashMap::new());
    assert!(!media.can_control);
    assert!(!media.can_play_pause);
    assert!(!media.can_go_next);
    assert!(!media.can_go_previous);

    let bus = PrivateDbus::start();
    let cmds = Arc::new(Mutex::new(Vec::new()));
    let player_conn = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.mpris.MediaPlayer2.captest")
        .serve_at(
            "/org/mpris/MediaPlayer2",
            MockMprisPlayer {
                can_control: false,
                can_play: true,
                pausable: true,
                can_go_next: true,
                can_go_previous: true,
                playback_status: "Playing".to_owned(),
                title: "Locked Stream".to_owned(),
                artists: vec!["Radio".to_owned()],
                commands: Arc::clone(&cmds),
            },
        )
        .build()
        .await
        .expect("start capability test player");

    let client = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("connect test client");

    let (event_tx, event_rx) = async_channel::bounded(32);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mpris_h = tokio::spawn(run_mpris_watcher(client.clone(), event_tx, shutdown_rx));

    // When CanControl == false, all capabilities are false and all commands are rejected without D-Bus calls.
    let initial = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Media(Some(m)) = event_rx.recv().await.expect("channel open") {
                return m;
            }
        }
    })
    .await
    .expect("initial locked player snapshot");
    assert!(!initial.can_control);
    assert!(!initial.can_play_pause);
    assert!(!initial.can_go_next);
    assert!(!initial.can_go_previous);

    for cmd in [
        ServiceCommand::MediaPlayPause,
        ServiceCommand::MediaNext,
        ServiceCommand::MediaPrevious,
    ] {
        assert!(
            send_mpris_command(&client, "org.mpris.MediaPlayer2.captest", cmd)
                .await
                .is_err(),
            "CanControl == false must reject all commands"
        );
    }
    assert!(
        cmds.lock().expect("lock cmds").is_empty(),
        "rejected commands must never invoke MPRIS D-Bus methods"
    );

    // Live PropertiesChanged enables CanControl + Next only (CanPause=false, CanGoPrevious=false).
    let iface = player_conn
        .object_server()
        .interface::<_, MockMprisPlayer>("/org/mpris/MediaPlayer2")
        .await
        .expect("resolve mock mpris interface");
    {
        let mut p = iface.get_mut().await;
        p.can_control = true;
        p.pausable = false;
        p.can_go_previous = false;
        p.can_control_changed(iface.signal_emitter())
            .await
            .expect("emit can_control_changed");
    }
    let updated = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Media(Some(m)) = event_rx.recv().await.expect("channel open")
                && m.can_control
            {
                return m;
            }
        }
    })
    .await
    .expect("watcher should reflect live CanControl change");
    assert!(updated.can_go_next);
    assert!(!updated.can_play_pause);
    assert!(!updated.can_go_previous);

    assert!(
        send_mpris_command(&client, "captest", ServiceCommand::MediaPlayPause)
            .await
            .is_err()
    );
    assert!(
        send_mpris_command(&client, "captest", ServiceCommand::MediaPrevious)
            .await
            .is_err()
    );
    send_mpris_command(&client, "captest", ServiceCommand::MediaNext)
        .await
        .expect("supported Next succeeds");
    assert_eq!(*cmds.lock().expect("lock cmds"), vec!["Next".to_owned()]);

    // Symmetric check: Paused with CanPlay == false and CanPause == true must disable PlayPause
    // and reject MediaPlayPause without invoking D-Bus PlayPause.
    {
        let mut p = iface.get_mut().await;
        p.playback_status = "Paused".to_owned();
        p.can_play = false;
        p.pausable = true;
        p.playback_status_changed(iface.signal_emitter())
            .await
            .expect("emit paused unplayable");
    }
    let paused_unplayable = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Media(Some(m)) = event_rx.recv().await.expect("channel open")
                && m.status == PlaybackStatus::Paused
            {
                return m;
            }
        }
    })
    .await
    .expect("watcher should reflect Paused with CanPlay=false");
    assert!(
        !paused_unplayable.can_play_pause,
        "a paused player with CanPlay=false cannot resume via CanPause"
    );
    assert!(
        send_mpris_command(&client, "captest", ServiceCommand::MediaPlayPause)
            .await
            .is_err(),
        "MediaPlayPause must be rejected when Paused and CanPlay=false"
    );
    assert_eq!(*cmds.lock().expect("lock cmds"), vec!["Next".to_owned()]);

    // With CanPlay but not CanPause, resume must use Play, not PlayPause.
    {
        let mut p = iface.get_mut().await;
        p.can_play = true;
        p.pausable = false;
        p.can_go_previous = true;
        p.can_pause_changed(iface.signal_emitter())
            .await
            .expect("emit can_pause_changed");
        p.can_go_previous_changed(iface.signal_emitter())
            .await
            .expect("emit can_go_previous_changed");
        p.can_play_changed(iface.signal_emitter())
            .await
            .expect("emit can_play_changed");
    }
    let paused = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Media(Some(m)) = event_rx.recv().await.expect("channel open")
                && m.can_play_pause
                && m.can_go_previous
            {
                return m;
            }
        }
    })
    .await
    .expect("watcher should reflect live CanPlay & CanGoPrevious enablement");
    assert_eq!(paused.status, PlaybackStatus::Paused);

    send_mpris_command(&client, "captest", ServiceCommand::MediaPlayPause)
        .await
        .expect("Play succeeds while paused with CanPlay=true and CanPause=false");
    send_mpris_command(&client, "captest", ServiceCommand::MediaPrevious)
        .await
        .expect("Previous succeeds once CanGoPrevious=true");
    assert_eq!(
        *cmds.lock().expect("lock cmds"),
        ["Next", "Play", "Previous"]
    );

    // Dropping the player recovers cleanly to Media(None) and subsequent commands fail safely.
    drop(iface);
    drop(player_conn);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ServiceEvent::Media(None) = event_rx.recv().await.expect("channel open") {
                break;
            }
        }
    })
    .await
    .expect("watcher should emit Media(None) after player exits");
    assert!(
        send_mpris_command(&client, "captest", ServiceCommand::MediaNext)
            .await
            .is_err()
    );

    shutdown_tx.send(true).expect("shutdown mpris watcher");
    tokio::time::timeout(Duration::from_millis(500), mpris_h)
        .await
        .expect("mpris watcher prompt shutdown")
        .expect("mpris watcher panicked");
}

#[tokio::test]
async fn services_manager_dispatches_power_profile_and_capability_checked_media_commands() {
    use rusti_core::config::ServicesConfig;
    use rusti_services::{ServicesManager, ServicesState};

    let bus = PrivateDbus::start();
    let pp_state = Arc::new(Mutex::new(MockPowerProfilesState {
        active_profile: "balanced".to_owned(),
        profiles: vec!["power-saver".to_owned(), "balanced".to_owned()],
        performance_degraded: String::new(),
        set_calls: Vec::new(),
    }));
    let _pp_conn = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.freedesktop.UPower.PowerProfiles")
        .serve_at(
            "/org/freedesktop/UPower/PowerProfiles",
            MockUPowerPowerProfiles {
                state: Arc::clone(&pp_state),
            },
        )
        .build()
        .await
        .expect("start mock power profiles");

    let media_cmds = Arc::new(Mutex::new(Vec::new()));
    let _mpris_conn = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.mpris.MediaPlayer2.manager_test")
        .serve_at(
            "/org/mpris/MediaPlayer2",
            MockMprisPlayer {
                can_control: true,
                can_play: true,
                pausable: true,
                can_go_next: true,
                can_go_previous: false,
                playback_status: "Playing".to_owned(),
                title: "Manager Track".to_owned(),
                artists: vec!["Artist".to_owned()],
                commands: Arc::clone(&media_cmds),
            },
        )
        .build()
        .await
        .expect("start mock mpris");

    let session_conn = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("connect session client");
    let system_conn = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .expect("connect system client");

    let (umbriel_tx, _umbriel_rx) = async_channel::bounded(4);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let handle = ServicesManager::spawn_with_connections(
        ServicesConfig::default(),
        Some(session_conn),
        Some(system_conn),
        umbriel_tx,
        shutdown_rx,
    );

    let mut state = ServicesState::default();
    tokio::time::timeout(Duration::from_secs(3), async {
        while state.power_profiles.is_none() || state.media.is_none() {
            let evt = handle.event_rx.recv().await.expect("event channel open");
            state.apply_event(evt);
        }
    })
    .await
    .expect("timed out waiting for ServicesManager initial PowerProfiles & Media state");

    assert_eq!(
        state.power_profiles.as_ref().and_then(|p| p.active),
        Some(PowerProfile::Balanced)
    );
    assert!(
        state
            .media
            .as_ref()
            .is_some_and(|m| m.can_control && m.can_go_next && !m.can_go_previous)
    );

    // Unsupported SetPowerProfile(Performance) is rejected; supported SetPowerProfile(PowerSaver)
    // updates through the single-writer watcher cleanly.
    handle
        .cmd_tx
        .send(ServiceCommand::SetPowerProfile(PowerProfile::Performance))
        .await
        .expect("queue unsupported profile");
    handle
        .cmd_tx
        .send(ServiceCommand::SetPowerProfile(PowerProfile::PowerSaver))
        .await
        .expect("queue supported profile");

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let evt = handle.event_rx.recv().await.expect("event channel open");
            state.apply_event(evt);
            if state.power_profiles.as_ref().and_then(|p| p.active)
                == Some(PowerProfile::PowerSaver)
            {
                break;
            }
        }
    })
    .await
    .expect("ServicesManager should publish PowerSaver after serialized command dispatch");
    assert_eq!(
        *pp_state.lock().expect("lock pp state").set_calls,
        vec!["power-saver".to_owned()]
    );

    // Unsupported MediaPrevious is dropped before hitting D-Bus; supported MediaNext executes.
    handle
        .cmd_tx
        .send(ServiceCommand::MediaPrevious)
        .await
        .expect("queue unsupported previous");
    handle
        .cmd_tx
        .send(ServiceCommand::MediaNext)
        .await
        .expect("queue supported next");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if !media_cmds.lock().expect("lock cmds").is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("supported MediaNext should reach mock player");
    assert_eq!(
        *media_cmds.lock().expect("lock cmds"),
        vec!["Next".to_owned()]
    );

    shutdown_tx.send(true).expect("shutdown services manager");
    tokio::time::timeout(Duration::from_secs(2), handle.join())
        .await
        .expect("ServicesManager prompt shutdown");
    assert_eq!(
        pp_state.lock().expect("lock pp state").set_calls,
        ["power-saver"]
    );
    assert_eq!(*media_cmds.lock().expect("lock cmds"), ["Next"]);
}

#[test]
fn test_sysfs_charge_limit_discovery_read_only_and_explicit_updates() {
    use rusti_services::power::{
        discover_charge_limit_in, read_charge_limit_state, set_charge_limit,
    };
    use std::os::unix::fs::PermissionsExt;

    // 1. Desktop / unsupported hardware (no power_supply batteries or no threshold file) -> None.
    let empty_root = TempDir::new().expect("tempdir");
    assert_eq!(discover_charge_limit_in(empty_root.path()), None);

    let ac = empty_root.path().join("AC");
    fs::create_dir(&ac).expect("create AC dir");
    fs::write(ac.join("type"), "Mains\n").expect("write AC type");
    fs::write(ac.join("charge_control_end_threshold"), "80\n").expect("write AC threshold");
    let plain_bat = empty_root.path().join("BAT0");
    fs::create_dir(&plain_bat).expect("create plain BAT0");
    fs::write(plain_bat.join("type"), "Battery\n").expect("write BAT0 type");
    assert_eq!(
        discover_charge_limit_in(empty_root.path()),
        None,
        "non-battery Mains and batteries without threshold attributes must return None"
    );

    // 2. Supported hardware with read-only attribute (0o444): discovered honestly as writable=false,
    //    never modified by discovery or read, and refuses set_charge_limit.
    let ro_root = TempDir::new().expect("tempdir");
    let ro_bat = ro_root.path().join("BAT0");
    fs::create_dir(&ro_bat).expect("create ro BAT0");
    fs::write(ro_bat.join("type"), "Battery\n").expect("write type");
    let ro_attr = ro_bat.join("charge_control_end_threshold");
    fs::write(&ro_attr, "80\n").expect("write ro threshold");
    fs::set_permissions(&ro_attr, fs::Permissions::from_mode(0o444)).expect("chmod 444");

    let ro_dev = discover_charge_limit_in(ro_root.path()).expect("discover ro charge limit");
    let ro_state = read_charge_limit_state(&ro_dev).expect("read ro state");
    assert_eq!(ro_state.device, "BAT0");
    assert_eq!(ro_state.end_threshold_percent, 80);
    assert_eq!(ro_state.start_threshold_percent, None);
    assert!(!ro_state.writable, "0o444 attribute must be read-only");
    assert_eq!(
        fs::read_to_string(&ro_attr).expect("read unaltered ro attr"),
        "80\n"
    );
    assert!(
        set_charge_limit(&ro_dev, 100).is_err(),
        "set_charge_limit must refuse read-only attributes"
    );
    let _ = fs::set_permissions(&ro_attr, fs::Permissions::from_mode(0o644));

    // 3. Supported writable hardware with start threshold & legacy fallback check:
    //    discovery/read never modifies the file; explicit set_charge_limit enforces 50..=100
    //    and start < end bounds, then writes & re-reads cleanly.
    let rw_root = TempDir::new().expect("tempdir");
    let rw_bat = rw_root.path().join("BAT1");
    fs::create_dir(&rw_bat).expect("create rw BAT1");
    fs::write(rw_bat.join("type"), "Battery\n").expect("write type");
    let rw_end = rw_bat.join("charge_stop_threshold");
    let rw_start = rw_bat.join("charge_start_threshold");
    fs::write(&rw_end, "100\n").expect("write initial end");
    fs::write(&rw_start, "70\n").expect("write initial start");
    fs::set_permissions(&rw_end, fs::Permissions::from_mode(0o644)).expect("chmod 644");

    let rw_dev = discover_charge_limit_in(rw_root.path()).expect("discover legacy stop threshold");
    let initial = read_charge_limit_state(&rw_dev).expect("read initial rw state");
    assert_eq!(initial.device, "BAT1");
    assert_eq!(initial.end_threshold_percent, 100);
    assert_eq!(initial.start_threshold_percent, Some(70));
    assert!(initial.writable);
    assert_eq!(fs::read_to_string(&rw_end).expect("still 100"), "100\n");

    // Out-of-bounds and <= start_threshold requests are rejected without touching the file.
    assert!(set_charge_limit(&rw_dev, 49).is_err());
    assert!(set_charge_limit(&rw_dev, 101).is_err());
    assert!(set_charge_limit(&rw_dev, 70).is_err());
    assert!(set_charge_limit(&rw_dev, 60).is_err());
    assert_eq!(fs::read_to_string(&rw_end).expect("unchanged"), "100\n");

    // Explicit valid user update writes cleanly and re-reads verified state.
    let updated = set_charge_limit(&rw_dev, 80).expect("set explicit 80% limit");
    assert_eq!(updated.end_threshold_percent, 80);
    assert_eq!(updated.start_threshold_percent, Some(70));
    assert!(updated.writable);
    assert_eq!(
        fs::read_to_string(&rw_end)
            .expect("read updated")
            .lines()
            .next(),
        Some("80")
    );

    // 4. Peripheral batteries (scope = "Device") and empty bays (present = "0") are skipped;
    //    symlinked system battery directories work and prefer charge_control_end_threshold over
    //    legacy charge_stop_threshold.
    let filter_root = TempDir::new().expect("filter root");
    let dev_bat = filter_root.path().join("BAT_DEV");
    fs::create_dir(&dev_bat).expect("create peripheral bat");
    fs::write(dev_bat.join("type"), "Battery\n").expect("write type");
    fs::write(dev_bat.join("scope"), "Device\n").expect("write scope Device");
    fs::write(dev_bat.join("charge_control_end_threshold"), "80\n").expect("write dev end");

    let empty_bay = filter_root.path().join("BAT_EMPTY");
    fs::create_dir(&empty_bay).expect("create empty bay");
    fs::write(empty_bay.join("type"), "Battery\n").expect("write type");
    fs::write(empty_bay.join("scope"), "System\n").expect("write scope System");
    fs::write(empty_bay.join("present"), "0\n").expect("write present 0");
    fs::write(empty_bay.join("charge_control_end_threshold"), "80\n").expect("write empty end");
    assert_eq!(
        discover_charge_limit_in(filter_root.path()),
        None,
        "peripheral scope=Device and empty present=0 batteries must be ignored"
    );

    let real_target_parent = TempDir::new().expect("symlink target parent");
    let real_bat = real_target_parent.path().join("BAT0_REAL");
    fs::create_dir(&real_bat).expect("create real bat");
    fs::write(real_bat.join("type"), "Battery\n").expect("write type");
    fs::write(real_bat.join("scope"), "System\n").expect("write scope System");
    fs::write(real_bat.join("present"), "1\n").expect("write present 1");
    fs::write(real_bat.join("charge_control_end_threshold"), "80\n").expect("write std end");
    fs::write(real_bat.join("charge_stop_threshold"), "95\n").expect("write legacy stop");
    fs::write(real_bat.join("charge_control_start_threshold"), "80\n").expect("write start==end");
    std::os::unix::fs::symlink(&real_bat, filter_root.path().join("BAT0")).expect("symlink BAT0");

    let sym_dev = discover_charge_limit_in(filter_root.path()).expect("discover symlinked BAT0");
    assert_eq!(sym_dev.name, "BAT0");
    assert_eq!(
        sym_dev
            .end_threshold_path
            .file_name()
            .and_then(|n| n.to_str()),
        Some("charge_control_end_threshold"),
        "standard charge_control_end_threshold must take precedence over legacy charge_stop_threshold"
    );
    let sym_state = read_charge_limit_state(&sym_dev).expect("read symlinked state");
    assert_eq!(sym_state.end_threshold_percent, 80);
    assert_eq!(
        sym_state.start_threshold_percent,
        Some(80),
        "start_threshold_percent must be preserved when start >= end"
    );

    // 5. ServicesState::apply_event tracks ChargeLimit changes and deduplicates identical updates.
    let mut services_state = rusti_services::ServicesState::default();
    assert!(services_state.apply_event(ServiceEvent::ChargeLimit(Some(sym_state.clone()))));
    assert!(!services_state.apply_event(ServiceEvent::ChargeLimit(Some(sym_state))));
    assert!(services_state.apply_event(ServiceEvent::ChargeLimit(None)));
    assert_eq!(services_state.charge_limit, None);
}

fn charge_battery(root: &Path) -> std::path::PathBuf {
    let battery = root.join("BAT0");
    fs::create_dir(&battery).expect("create BAT0");
    fs::write(battery.join("type"), "Battery\n").expect("write type");
    fs::write(battery.join("charge_control_end_threshold"), "90\n").expect("write end");
    battery
}

#[test]
fn sysfs_charge_rejects_broken_start_instead_of_treating_it_as_missing() {
    use rusti_services::power::{
        discover_charge_limit_in, read_charge_limit_state, set_charge_limit,
    };

    let root = TempDir::new().expect("tempdir");
    let battery = charge_battery(root.path());
    let start = battery.join("charge_control_start_threshold");
    let end = battery.join("charge_control_end_threshold");
    fs::write(&start, "60\n").expect("write start");
    let dev = discover_charge_limit_in(root.path()).expect("discover BAT0");

    for invalid in ["bad\n", "101\n", "60\n95\n", "+60\n"] {
        fs::write(&start, invalid).expect("break start");
        assert!(set_charge_limit(&dev, 80).is_err(), "start = {invalid:?}");
        assert_eq!(fs::read_to_string(&end).expect("read end"), "90\n");
        assert!(read_charge_limit_state(&dev).is_none());
        assert!(discover_charge_limit_in(root.path()).is_none());
    }
    fs::remove_file(&start).expect("remove start");
    assert!(set_charge_limit(&dev, 80).is_err());
    let no_start = discover_charge_limit_in(root.path()).expect("start is optional");
    std::os::unix::fs::symlink("missing", &start).expect("dangling start");
    assert!(set_charge_limit(&no_start, 80).is_err());
    assert!(discover_charge_limit_in(root.path()).is_none());
    assert_eq!(fs::read_to_string(end).expect("read end"), "90\n");
}

#[test]
fn sysfs_charge_rechecks_system_battery_before_writing() {
    use rusti_services::power::{
        discover_charge_limit_in, read_charge_limit_state, set_charge_limit,
    };

    let root = TempDir::new().expect("tempdir");
    let battery = charge_battery(root.path());
    let end = battery.join("charge_control_end_threshold");
    let dev = discover_charge_limit_in(root.path()).expect("optional attributes missing");
    for (name, value) in [
        ("present", "0"),
        ("present", "unknown"),
        ("scope", "Device"),
        ("scope", ""),
        ("type", "Mains"),
    ] {
        let attr = battery.join(name);
        fs::write(&attr, value).expect("change battery");
        assert!(set_charge_limit(&dev, 80).is_err(), "{name} = {value:?}");
        assert_eq!(fs::read_to_string(&end).expect("read end"), "90\n");
        assert!(read_charge_limit_state(&dev).is_none());
        assert!(discover_charge_limit_in(root.path()).is_none());
        fs::remove_file(attr).expect("remove attribute");
    }
}

#[test]
fn sysfs_charge_rejects_retargeted_class_symlink() {
    use rusti_services::power::{
        discover_charge_limit_in, read_charge_limit_state, set_charge_limit,
    };
    use std::os::unix::fs::symlink;

    let class = TempDir::new().expect("class");
    let link = class.path().join("BAT0");
    let first = TempDir::new().expect("original");
    let second = TempDir::new().expect("replacement");
    let original = charge_battery(first.path());
    let replacement = charge_battery(second.path());
    symlink(&original, &link).expect("link BAT0");
    let dev = discover_charge_limit_in(class.path()).expect("discover BAT0");
    fs::remove_file(&link).expect("unlink BAT0");
    symlink(&replacement, &link).expect("replace BAT0");

    assert!(set_charge_limit(&dev, 80).is_err());
    assert!(read_charge_limit_state(&dev).is_none());
    for battery in [original, replacement] {
        let end = battery.join("charge_control_end_threshold");
        assert_eq!(fs::read_to_string(end).expect("read end"), "90\n");
    }
}

#[test]
fn sysfs_charge_rejects_replaced_end_attribute_at_same_path() {
    use rusti_services::power::{
        discover_charge_limit_in, read_charge_limit_state, set_charge_limit,
    };

    let root = TempDir::new().expect("tempdir");
    let battery = charge_battery(root.path());
    let end = battery.join("charge_control_end_threshold");
    let old = battery.join("old");
    let dev = discover_charge_limit_in(root.path()).expect("discover BAT0");
    fs::rename(&end, &old).expect("move original");
    fs::write(&end, "90\n").expect("replace end");

    assert!(set_charge_limit(&dev, 80).is_err());
    assert!(read_charge_limit_state(&dev).is_none());
    assert_eq!(fs::read_to_string(&old).expect("original end"), "90\n");
    assert_eq!(fs::read_to_string(&end).expect("replacement end"), "90\n");
    let fresh = discover_charge_limit_in(root.path()).expect("rediscover BAT0");
    assert_ne!(dev, fresh);
    assert_eq!(
        set_charge_limit(&fresh, 80)
            .expect("set on fresh BAT0")
            .end_threshold_percent,
        80
    );
}

#[test]
fn sysfs_charge_rejects_a_different_valid_readback() {
    use rusti_services::power::{discover_charge_limit_in, set_charge_limit};
    use std::io::Write;

    let root = TempDir::new().expect("tempdir");
    let battery = charge_battery(root.path());
    let dev = discover_charge_limit_in(root.path()).expect("discover BAT0");
    let kind = battery.join("type");
    let next = battery.join("next_type");
    fs::remove_file(&kind).expect("replace type");
    assert!(
        Command::new("mkfifo")
            .args([&kind, &next])
            .status()
            .expect("mkfifo")
            .success()
    );

    // Gate both type reads so the fixture can emulate firmware clamping the write
    // before readback, without racing the setter or sleeping.
    let (tx, rx) = std::sync::mpsc::channel();
    let firmware = std::thread::spawn(move || {
        let mut first = fs::File::options()
            .write(true)
            .open(&kind)
            .expect("preflight");
        fs::rename(next, &kind).expect("install readback gate");
        first.write_all(b"Battery\n").expect("preflight type");
        drop(first);
        let mut second = fs::File::options()
            .write(true)
            .open(&kind)
            .expect("readback");
        let end = battery.join("charge_control_end_threshold");
        assert_eq!(fs::read_to_string(&end).expect("written limit"), "80\n");
        fs::write(end, "85\n").expect("clamp limit");
        second.write_all(b"Battery\n").expect("readback type");
    });
    let setter =
        std::thread::spawn(move || tx.send(set_charge_limit(&dev, 80)).expect("send result"));
    let result = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("setter completed");
    let error = result.expect_err("different readback must fail");
    assert!(error.contains("85%"), "{error}");
    setter.join().expect("setter thread");
    firmware.join().expect("firmware thread");
}
