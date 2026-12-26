use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rusti_core::control::{ControlRequest, ControlResponse, OsdAction, StatusReport};
use tempfile::TempDir;

fn spawn_mock_daemon(
    socket_path: &Path,
    expected_requests: usize,
    responder: impl Fn(&ControlRequest) -> ControlResponse + Send + 'static,
) -> (Arc<Mutex<Vec<ControlRequest>>>, thread::JoinHandle<()>) {
    let listener = UnixListener::bind(socket_path).expect("bind mock daemon socket");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_clone = Arc::clone(&recorded);

    let handle = thread::spawn(move || {
        for _ in 0..expected_requests {
            let (mut stream, _addr) = listener.accept().expect("accept client connection");
            let mut reader = BufReader::new(stream.try_clone().expect("clone unix stream"));
            let mut line = String::new();
            reader.read_line(&mut line).expect("read request line");

            let req: ControlRequest =
                serde_json::from_str(line.trim()).expect("deserialize ControlRequest");
            let resp = responder(&req);
            recorded_clone
                .lock()
                .expect("lock recorded requests")
                .push(req);

            let mut out = serde_json::to_string(&resp).expect("serialize ControlResponse");
            out.push('\n');
            stream
                .write_all(out.as_bytes())
                .expect("write response line");
            stream.flush().expect("flush response line");
        }
    });

    (recorded, handle)
}

fn doctor() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustictl"));
    cmd.arg("doctor")
        .env_remove("RUSTI_CONTROL_SOCKET")
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("WAYLAND_DISPLAY");
    cmd
}

#[test]
fn doctor_checks_status_only_and_dnd_is_healthy() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("private.sock");
    let (requests, server) = spawn_mock_daemon(&path, 1, |_| {
        ControlResponse::Status(StatusReport {
            outputs: vec!["PRIVATE-OUTPUT".into()],
            notifications_available: true,
            dnd_active: true,
            ..Default::default()
        })
    });
    let out = doctor()
        .args(["--json", "--socket"])
        .arg(path)
        .env("RUSTI_CONTROL_SOCKET", dir.path().join("wrong.sock"))
        .output()
        .expect("doctor");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).expect("report"),
        serde_json::json!({"ok":true, "checks":{"daemon":"ok", "outputs":"ok", "config":"ok", "notifications":"ok"}})
    );
    server.join().expect("server");
    assert_eq!(
        *requests.lock().expect("requests"),
        [ControlRequest::Status]
    );
}

#[test]
fn doctor_reports_each_issue_without_exposing_config() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("private.sock");
    let (_, server) = spawn_mock_daemon(&path, 2, |_| {
        ControlResponse::Status(StatusReport {
            last_error: Some("SECRET-CSS".into()),
            ..Default::default()
        })
    });
    for json in [true, false] {
        let mut cmd = doctor();
        if json {
            cmd.arg("--json");
        }
        let out = cmd
            .env("RUSTI_CONTROL_SOCKET", &path)
            .output()
            .expect("doctor");
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stderr.is_empty());
        let text = String::from_utf8(out.stdout).expect("utf8");
        assert!(!text.contains("SECRET"));
        if json {
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&text).expect("report"),
                serde_json::json!({"ok":false,"checks":{"daemon":"ok","outputs":"missing","config":"error","notifications":"unavailable"}})
            );
        } else {
            for hint in [
                "daemon: ok",
                "outputs: missing",
                "config: error",
                "rustictl status",
                "notifications: unavailable",
                "D-Bus",
            ] {
                assert!(text.contains(hint), "missing {hint} in {text}");
            }
        }
    }
    server.join().expect("server");
}

fn expect_doctor_failure(mut cmd: Command, state: &str) {
    let out = cmd.arg("--json").output().expect("doctor");
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stderr.is_empty(), "unexpected stderr");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).expect("report"),
        serde_json::json!({"ok":false,"checks":{"daemon":state}})
    );
}

#[test]
fn doctor_handles_missing_environment_and_absent_socket() {
    expect_doctor_failure(doctor(), "no-socket");
    let dir = TempDir::new().expect("tempdir");
    let mut missing = doctor();
    missing
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("WAYLAND_DISPLAY", "private");
    expect_doctor_failure(missing, "unreachable");
    // A missing option value is a usage error, rejected before diagnostics.
    let empty = doctor()
        .args(["--socket", "", "--json"])
        .output()
        .expect("doctor");
    assert_eq!(empty.status.code(), Some(2));
    assert!(empty.stdout.is_empty());
}

#[test]
fn doctor_never_echoes_a_daemon_error_or_accepts_a_non_status_reply() {
    let dir = TempDir::new().expect("tempdir");
    for (name, response, state) in [
        ("error", ControlResponse::Err("SECRET".into()), "rejected"),
        ("unexpected", ControlResponse::Ok, "invalid-reply"),
    ] {
        let path = dir.path().join(name);
        let (_, server) = spawn_mock_daemon(&path, 1, move |_| response.clone());
        let mut cmd = doctor();
        cmd.arg("--socket").arg(path);
        expect_doctor_failure(cmd, state);
        server.join().expect("server");
    }
}

#[test]
fn test_cli_reports_error_when_daemon_not_running() {
    let dir = TempDir::new().expect("create tempdir");
    let missing_socket = dir.path().join("nonexistent-rusti.sock");

    let start = Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_rustictl"))
        .arg("status")
        .env("RUSTI_CONTROL_SOCKET", &missing_socket)
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .expect("execute rustictl");
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "rustictl status on missing socket took too long: {elapsed:?}"
    );
    assert!(
        !output.status.success(),
        "rustictl must exit non-zero when rustid is not running"
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("rustid is not running"),
        "stderr must contain 'rustid is not running', got: {stderr:?}"
    );
}

#[test]
fn test_cli_roundtrip_status_toggle_reload_and_quit() {
    let dir = TempDir::new().expect("create tempdir");
    let sock_path = dir.path().join("rusti-cli.sock");

    let expected_report = StatusReport {
        rss_kib: 34_816,
        pss_kib: Some(18_432),
        uptime_secs: 95,
        outputs: vec!["eDP-1".to_owned(), "DP-2".to_owned()],
        config_reloads: 2,
        last_error: None,
        ..StatusReport::default()
    };
    let report_for_server = expected_report.clone();

    let (recorded, server) = spawn_mock_daemon(&sock_path, 5, move |req| match req {
        ControlRequest::Status => ControlResponse::Status(report_for_server.clone()),
        ControlRequest::ToggleBar
        | ControlRequest::ToggleControlCenter
        | ControlRequest::ToggleOverview
        | ControlRequest::ToggleCaffeine
        | ControlRequest::ToggleLidAwake
        | ControlRequest::ToggleLauncher { .. }
        | ControlRequest::ToggleDnd
        | ControlRequest::Focus { .. }
        | ControlRequest::OpenSpace { .. }
        | ControlRequest::ReloadProfiles
        | ControlRequest::NotificationInvokeLatest
        | ControlRequest::NotificationDismissLatest
        | ControlRequest::NotificationClear
        | ControlRequest::Osd { .. }
        | ControlRequest::WidgetSet { .. }
        | ControlRequest::Capture { .. }
        | ControlRequest::ExportTheme
        | ControlRequest::ApplyWallpaperAccent { .. }
        | ControlRequest::RestoreFixedTheme { .. }
        | ControlRequest::WallpaperNext
        | ControlRequest::WallpaperFavoriteToggle { .. }
        | ControlRequest::Reload
        | ControlRequest::Quit => ControlResponse::Ok,
    });

    // 1. `rustictl --socket <path> status --json`
    let out = Command::new(env!("CARGO_BIN_EXE_rustictl"))
        .args(["--socket"])
        .arg(&sock_path)
        .args(["status", "--json"])
        .env_remove("RUSTI_CONTROL_SOCKET")
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .expect("run status --json");
    assert!(
        out.status.success(),
        "status --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: StatusReport =
        serde_json::from_slice(&out.stdout).expect("parse status --json output");
    assert_eq!(parsed, expected_report);

    // 2. `rustictl status` (human-readable, using RUSTI_CONTROL_SOCKET env)
    let out = Command::new(env!("CARGO_BIN_EXE_rustictl"))
        .arg("status")
        .env("RUSTI_CONTROL_SOCKET", &sock_path)
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .expect("run status");
    assert!(
        out.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("eDP-1"),
        "human status should list outputs: {stdout}"
    );
    assert!(
        stdout.contains("34816"),
        "human status should include RSS KiB: {stdout}"
    );
    assert!(
        stdout.contains("95"),
        "human status should include uptime: {stdout}"
    );

    // 3. `rustictl toggle bar`
    let out = Command::new(env!("CARGO_BIN_EXE_rustictl"))
        .args(["toggle", "bar", "--socket"])
        .arg(&sock_path)
        .output()
        .expect("run toggle bar");
    assert!(
        out.status.success(),
        "toggle bar failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 4. `rustictl reload`
    let out = Command::new(env!("CARGO_BIN_EXE_rustictl"))
        .arg("reload")
        .env("RUSTI_CONTROL_SOCKET", &sock_path)
        .output()
        .expect("run reload");
    assert!(
        out.status.success(),
        "reload failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 5. `rustictl quit`
    let out = Command::new(env!("CARGO_BIN_EXE_rustictl"))
        .arg("quit")
        .env("RUSTI_CONTROL_SOCKET", &sock_path)
        .output()
        .expect("run quit");
    assert!(
        out.status.success(),
        "quit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    server.join().expect("join mock daemon");
    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec![
            ControlRequest::Status,
            ControlRequest::Status,
            ControlRequest::ToggleBar,
            ControlRequest::Reload,
            ControlRequest::Quit,
        ]
    );
}

#[test]
fn test_cli_exits_nonzero_on_daemon_err_response() {
    let dir = TempDir::new().expect("create tempdir");
    let sock_path = dir.path().join("rusti-err.sock");

    let (_recorded, server) = spawn_mock_daemon(&sock_path, 1, |_| {
        ControlResponse::Err("failed to parse config.toml".to_owned())
    });

    let out = Command::new(env!("CARGO_BIN_EXE_rustictl"))
        .args(["reload", "--socket"])
        .arg(&sock_path)
        .output()
        .expect("run reload against erroring daemon");

    assert!(
        !out.status.success(),
        "rustictl must exit non-zero when daemon returns ControlResponse::Err"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to parse config.toml"),
        "stderr should contain daemon error message, got: {stderr:?}"
    );

    server.join().expect("join mock daemon");
}

#[test]
fn test_cli_m2_toggle_and_osd_subcommands_roundtrip() {
    let dir = TempDir::new().expect("create tempdir");
    let sock_path = dir.path().join("rusti-cli-m2.sock");

    let cases: Vec<(&[&str], ControlRequest)> = vec![
        (
            &["toggle", "control-center"],
            ControlRequest::ToggleControlCenter,
        ),
        (&["toggle", "overview"], ControlRequest::ToggleOverview),
        (&["toggle", "caffeine"], ControlRequest::ToggleCaffeine),
        (&["toggle", "lid-awake"], ControlRequest::ToggleLidAwake),
        (
            &["osd", "volume-up"],
            ControlRequest::Osd {
                action: OsdAction::VolumeUp,
            },
        ),
        (
            &["osd", "volume-down"],
            ControlRequest::Osd {
                action: OsdAction::VolumeDown,
            },
        ),
        (
            &["osd", "volume-mute"],
            ControlRequest::Osd {
                action: OsdAction::VolumeMute,
            },
        ),
        (
            &["osd", "mic-mute"],
            ControlRequest::Osd {
                action: OsdAction::MicMute,
            },
        ),
        (
            &["osd", "brightness-up"],
            ControlRequest::Osd {
                action: OsdAction::BrightnessUp,
            },
        ),
        (
            &["osd", "brightness-down"],
            ControlRequest::Osd {
                action: OsdAction::BrightnessDown,
            },
        ),
    ];

    let (recorded, server) = spawn_mock_daemon(&sock_path, cases.len(), |_| ControlResponse::Ok);

    for (args, _) in &cases {
        let out = Command::new(env!("CARGO_BIN_EXE_rustictl"))
            .args(*args)
            .args(["--socket"])
            .arg(&sock_path)
            .output()
            .expect("run M2 rustictl subcommand");
        assert!(
            out.status.success(),
            "rustictl {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    server.join().expect("join mock daemon");
    let expected: Vec<ControlRequest> = cases.into_iter().map(|(_, req)| req).collect();
    assert_eq!(*recorded.lock().expect("lock recorded"), expected);
}

#[test]
fn cli_notification_commands_and_status() {
    use ControlRequest::*;
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("notifications.sock");
    let (seen, server) = spawn_mock_daemon(&path, 6, |req| match req {
        ToggleDnd => ControlResponse::Err("notifications unavailable".into()),
        Status => ControlResponse::Status(StatusReport {
            notifications_available: true,
            dnd_active: false,
            notification_count: 5,
            notification_unread: 4,
            notification_toasts: 2,
            ..StatusReport::default()
        }),
        _ => ControlResponse::Ok,
    });
    let call = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_rustictl"))
            .args(args)
            .env("RUSTI_CONTROL_SOCKET", &path)
            .output()
            .expect("rustictl")
    };
    let failed = call(&["toggle", "dnd"]);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("notifications unavailable"));
    for action in ["invoke-latest", "dismiss-latest", "clear"] {
        assert_eq!(call(&["notification", action]).stdout, b"ok\n");
    }
    let json: serde_json::Value =
        serde_json::from_slice(&call(&["status", "--json"]).stdout).expect("status");
    let human = String::from_utf8(call(&["status"]).stdout).expect("human");
    for key in [
        "notifications_available",
        "dnd_active",
        "notification_count",
        "notification_unread",
        "notification_toasts",
    ] {
        assert!(human.contains(&format!("{}: {}", key.replace('_', " "), json[key])));
    }
    assert_eq!(json["notification_count"], 5);
    assert_eq!(json["notification_unread"], 4);
    assert_eq!(json["notification_toasts"], 2);
    assert_eq!(json["notifications_available"], true);
    assert_eq!(json["dnd_active"], false);
    server.join().expect("daemon");
    assert_eq!(
        *seen.lock().expect("requests"),
        vec![
            ToggleDnd,
            NotificationInvokeLatest,
            NotificationDismissLatest,
            NotificationClear,
            Status,
            Status
        ]
    );
}

#[test]
fn launcher_modes_use_the_control_socket() {
    let dir = TempDir::new().expect("temporary socket directory");
    let path = dir.path().join("launch.sock");
    let modes = [
        "apps",
        "windows",
        "clipboard",
        "wallpaper",
        "calc",
        "emoji",
        "projects",
        "actions",
        "notes",
        "files",
        "agents",
    ];
    let (seen, server) = spawn_mock_daemon(&path, 1 + modes.len(), |_| ControlResponse::Ok);
    let call = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_rustictl"))
            .args(args)
            .env("RUSTI_CONTROL_SOCKET", &path)
            .output()
            .expect("run CLI")
    };
    assert!(call(&["toggle", "launcher"]).status.success());
    for mode in modes {
        assert!(
            call(&["toggle", "launcher", "--mode", mode])
                .status
                .success()
        );
    }
    server.join().expect("mock server");
    let requests = seen.lock().expect("seen");
    assert_eq!(requests.len(), 1 + modes.len());
    for (req, mode) in requests.iter().zip(std::iter::once("apps").chain(modes)) {
        assert_eq!(
            serde_json::to_value(req).expect("wire"),
            serde_json::json!({"cmd":"toggle-launcher","mode":mode})
        );
    }
    assert_eq!(
        call(&["toggle", "launcher", "--mode", "unknown"])
            .status
            .code(),
        Some(2)
    );
}

#[test]
fn theme_export_uses_daemon_not_caller_config() {
    let dir = TempDir::new().expect("temporary config");
    let socket = dir.path().join("ctl");
    let (seen, server) = spawn_mock_daemon(&socket, 1, |_| ControlResponse::Ok);
    let output = Command::new(env!("CARGO_BIN_EXE_rustictl"))
        .args(["theme", "export"])
        .env("RUSTI_CONTROL_SOCKET", &socket)
        .env("RUSTI_CONFIG_DIR", dir.path())
        .output()
        .expect("CLI");
    assert!(output.status.success(), "{:?}", output.stderr);
    server.join().expect("mock server");
    assert_eq!(
        serde_json::to_value(&seen.lock().expect("lock")[0]).expect("wire"),
        serde_json::json!({"cmd":"export-theme"})
    );
    assert!(!dir.path().join("umbriel-colors.toml").exists());
}

#[test]
fn widget_set_sends_data_but_rejects_programs() {
    let dir = TempDir::new().expect("temporary config");
    let socket = dir.path().join("ctl");
    let (seen, server) = spawn_mock_daemon(&socket, 1, |_| ControlResponse::Ok);
    let call = |id: &str, data: &str| {
        Command::new(env!("CARGO_BIN_EXE_rustictl"))
            .args(["widget", "set", id, data])
            .env("RUSTI_CONTROL_SOCKET", &socket)
            .output()
            .expect("CLI")
    };
    assert!(call("mail", r#"{"text":"3"}"#).status.success());
    server.join().expect("mock server");
    let wire = serde_json::to_value(&seen.lock().expect("lock")[0]).expect("serialize");
    assert_eq!(wire["cmd"], "widget-set");
    assert_eq!(wire["id"], "mail");
    assert_eq!(wire["data"]["text"], "3");
    for (id, value) in [("!", "{}"), ("mail", r#"{"command":["tool"]}"#)] {
        let output = call(id, value);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("widget"));
    }
}

#[test]
fn theme_from_wallpaper_and_restore_send_expected_control_requests() {
    let dir = TempDir::new().expect("temporary config");
    let socket = dir.path().join("ctl");
    let (seen, server) = spawn_mock_daemon(&socket, 4, |_| ControlResponse::Ok);

    let apply_export = Command::new(env!("CARGO_BIN_EXE_rustictl"))
        .args(["theme", "from-wallpaper", "/tmp/sample.png", "--export"])
        .env("RUSTI_CONTROL_SOCKET", &socket)
        .output()
        .expect("CLI from-wallpaper --export");
    assert!(apply_export.status.success(), "{:?}", apply_export.stderr);

    let apply_plain = Command::new(env!("CARGO_BIN_EXE_rustictl"))
        .args(["theme", "from-wallpaper", "/tmp/sample.png"])
        .env("RUSTI_CONTROL_SOCKET", &socket)
        .output()
        .expect("CLI from-wallpaper");
    assert!(apply_plain.status.success(), "{:?}", apply_plain.stderr);

    let restore_export = Command::new(env!("CARGO_BIN_EXE_rustictl"))
        .args(["theme", "restore", "--export"])
        .env("RUSTI_CONTROL_SOCKET", &socket)
        .output()
        .expect("CLI restore --export");
    assert!(
        restore_export.status.success(),
        "{:?}",
        restore_export.stderr
    );

    let restore_plain = Command::new(env!("CARGO_BIN_EXE_rustictl"))
        .args(["theme", "restore"])
        .env("RUSTI_CONTROL_SOCKET", &socket)
        .output()
        .expect("CLI restore");
    assert!(restore_plain.status.success(), "{:?}", restore_plain.stderr);

    server.join().expect("mock server");
    let requests = seen.lock().expect("lock");
    assert_eq!(
        serde_json::to_value(&requests[0]).expect("wire 0"),
        serde_json::json!({"cmd":"apply-wallpaper-accent","path":"/tmp/sample.png","export":true})
    );
    assert_eq!(
        serde_json::to_value(&requests[1]).expect("wire 1"),
        serde_json::json!({"cmd":"apply-wallpaper-accent","path":"/tmp/sample.png","export":false})
    );
    assert_eq!(
        serde_json::to_value(&requests[2]).expect("wire 2"),
        serde_json::json!({"cmd":"restore-fixed-theme","export":true})
    );
    assert_eq!(
        serde_json::to_value(&requests[3]).expect("wire 3"),
        serde_json::json!({"cmd":"restore-fixed-theme","export":false})
    );
}

#[test]
fn status_human_output_reports_fixed_and_wallpaper_derived_theme() {
    let dir = TempDir::new().expect("temporary config");
    for (derived, expected_line) in [(false, "theme: fixed"), (true, "theme: wallpaper-derived")] {
        let socket = dir.path().join(format!("status-{derived}.sock"));
        let report = StatusReport {
            wallpaper_accent_active: derived,
            ..StatusReport::default()
        };
        let (_, server) =
            spawn_mock_daemon(&socket, 1, move |_| ControlResponse::Status(report.clone()));
        let out = Command::new(env!("CARGO_BIN_EXE_rustictl"))
            .arg("status")
            .env("RUSTI_CONTROL_SOCKET", &socket)
            .output()
            .expect("CLI status");
        assert!(out.status.success(), "{:?}", out.stderr);
        server.join().expect("mock server");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(expected_line),
            "expected '{expected_line}' in status output, got:\n{stdout}"
        );
    }
}

#[test]
fn wallpaper_next_and_favorite_send_expected_control_requests() {
    let dir = TempDir::new().expect("temporary config");
    let socket = dir.path().join("ctl");
    let (seen, server) = spawn_mock_daemon(&socket, 2, |_| ControlResponse::Ok);

    let next_out = Command::new(env!("CARGO_BIN_EXE_rustictl"))
        .args(["wallpaper", "next"])
        .env("RUSTI_CONTROL_SOCKET", &socket)
        .output()
        .expect("CLI wallpaper next");
    assert!(next_out.status.success(), "{:?}", next_out.stderr);

    let fav_out = Command::new(env!("CARGO_BIN_EXE_rustictl"))
        .args(["wallpaper", "favorite", "/tmp/alpine.png"])
        .env("RUSTI_CONTROL_SOCKET", &socket)
        .output()
        .expect("CLI wallpaper favorite");
    assert!(fav_out.status.success(), "{:?}", fav_out.stderr);

    server.join().expect("mock server");
    let requests = seen.lock().expect("lock");
    assert_eq!(
        serde_json::to_value(&requests[0]).expect("wire 0"),
        serde_json::json!({"cmd":"wallpaper-next"})
    );
    assert_eq!(
        serde_json::to_value(&requests[1]).expect("wire 1"),
        serde_json::json!({"cmd":"wallpaper-favorite-toggle","path":"/tmp/alpine.png"})
    );
}

#[test]
fn status_human_output_reports_wallpaper_rotation_state() {
    let dir = TempDir::new().expect("temporary config");
    for (active, expected_line) in [
        (false, "wallpaper rotation: off"),
        (true, "wallpaper rotation: on"),
    ] {
        let socket = dir.path().join(format!("rot-{active}.sock"));
        let report = StatusReport {
            wallpaper_rotation_active: active,
            ..StatusReport::default()
        };
        let (_, server) =
            spawn_mock_daemon(&socket, 1, move |_| ControlResponse::Status(report.clone()));
        let out = Command::new(env!("CARGO_BIN_EXE_rustictl"))
            .arg("status")
            .env("RUSTI_CONTROL_SOCKET", &socket)
            .output()
            .expect("CLI status");
        assert!(out.status.success(), "{:?}", out.stderr);
        server.join().expect("mock server");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(expected_line),
            "expected '{expected_line}' in status output, got:\n{stdout}"
        );
    }
}

#[test]
fn space_request_forwards_one_literal_selector() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("ctl");
    let (seen, server) = spawn_mock_daemon(&path, 1, |_| ControlResponse::Ok);
    let output = Command::new(env!("CARGO_BIN_EXE_rustictl"))
        .env("RUSTI_CONTROL_SOCKET", path)
        .args([
            "open-space",
            "--expect",
            &"f".repeat(64),
            "--",
            "Design & QA",
        ])
        .output()
        .expect("cli");
    server.join().expect("server");
    assert!(output.status.success());
    assert_eq!(
        seen.lock().expect("requests").as_slice(),
        [ControlRequest::OpenSpace {
            workspace: "Design & QA".into(),
            expect: Some("f".repeat(64))
        }]
    );
    assert_eq!(output.stdout, b"ok\n");
}
