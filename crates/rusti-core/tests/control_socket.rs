use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::path::PathBuf;
use std::time::Duration;

use rusti_core::control::{
    ControlError, ControlRequest, ControlResponse, MAX_CONTROL_LINE_BYTES, OsdAction, StatusReport,
    bind_control_socket, parse_proc_status_vmrss_kib, parse_smaps_rollup_kib, read_self_memory_kib,
    resolve_control_socket_path, run_control_server, send_control_request,
    send_control_request_with_timeout,
};
use tempfile::TempDir;
use tokio::sync::{oneshot, watch};

#[tokio::test]
async fn test_control_server_replaces_stale_socket_and_rejects_live_peer() {
    let dir = TempDir::new().expect("create tempdir");
    let sock_path = dir.path().join("nested").join("rusti.sock");

    // Create a stale socket by binding and dropping a std UnixListener.
    fs::create_dir_all(sock_path.parent().expect("socket parent dir")).expect("create parent dir");
    {
        let _stale = StdUnixListener::bind(&sock_path).expect("bind stale socket");
    }
    assert!(
        sock_path.exists(),
        "stale socket file should remain on disk"
    );

    // bind_control_socket must unlink the stale socket and bind cleanly with 0o600 permissions.
    let live_listener =
        bind_control_socket(&sock_path).expect("bind_control_socket should replace stale socket");
    let mode = fs::symlink_metadata(&sock_path)
        .expect("stat bound socket")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "control socket must be owner-only (0o600)");

    // While the live listener is active, a second bind on the same path must fail with AlreadyRunning.
    let err = bind_control_socket(&sock_path)
        .expect_err("bind_control_socket must reject path with live listener");
    assert!(
        matches!(err, ControlError::AlreadyRunning { ref path } if path == &sock_path),
        "expected ControlError::AlreadyRunning, got {err:?}"
    );

    drop(live_listener);
}

#[tokio::test]
async fn test_bind_control_socket_refuses_non_socket_path() {
    let dir = TempDir::new().expect("create tempdir");
    let file_path = dir.path().join("important.txt");
    fs::write(&file_path, "do not delete").expect("write regular file");

    let err = bind_control_socket(&file_path)
        .expect_err("bind_control_socket must refuse to replace regular file");
    assert!(
        matches!(err, ControlError::NotASocket { ref path } if path == &file_path),
        "expected ControlError::NotASocket, got {err:?}"
    );
    assert_eq!(
        fs::read_to_string(&file_path).expect("regular file must still exist"),
        "do not delete"
    );

    // Also refuse symlinks (symlink_metadata reports symlink, not socket).
    let link_path = dir.path().join("link.sock");
    std::os::unix::fs::symlink(&file_path, &link_path).expect("create symlink");
    let err = bind_control_socket(&link_path)
        .expect_err("bind_control_socket must refuse to replace symlink");
    assert!(
        matches!(err, ControlError::NotASocket { ref path } if path == &link_path),
        "expected ControlError::NotASocket for symlink, got {err:?}"
    );
    assert!(
        fs::symlink_metadata(&link_path).is_ok(),
        "symlink must remain untouched"
    );
}

#[tokio::test]
async fn test_control_roundtrip_status_and_reload() {
    let dir = TempDir::new().expect("create tempdir");
    let sock_path = dir.path().join("rusti-roundtrip.sock");
    let listener = bind_control_socket(&sock_path).expect("bind control socket");

    let (handler_tx, handler_rx) =
        async_channel::bounded::<(ControlRequest, oneshot::Sender<ControlResponse>)>(16);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let server_task = tokio::spawn(run_control_server(listener, handler_tx, shutdown_rx));

    let expected_report = StatusReport {
        rss_kib: 42_000,
        pss_kib: Some(19_500),
        uptime_secs: 123,
        outputs: vec!["eDP-1".to_owned(), "DP-1".to_owned()],
        config_reloads: 3,
        last_error: None,
        ..StatusReport::default()
    };
    let report_for_handler = expected_report.clone();
    let shutdown_for_handler = shutdown_tx.clone();

    let handler_task = tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Ok((req, reply_tx)) = handler_rx.recv().await {
            seen.push(req.clone());
            match req {
                ControlRequest::Status => {
                    let _ = reply_tx.send(ControlResponse::Status(report_for_handler.clone()));
                }
                ControlRequest::WidgetSet { .. }
                | ControlRequest::ExportTheme
                | ControlRequest::ApplyWallpaperAccent { .. }
                | ControlRequest::RestoreFixedTheme { .. }
                | ControlRequest::WallpaperNext
                | ControlRequest::Capture { .. }
                | ControlRequest::WallpaperFavoriteToggle { .. }
                | ControlRequest::Reload
                | ControlRequest::ToggleBar
                | ControlRequest::ToggleOverview
                | ControlRequest::ToggleControlCenter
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
                | ControlRequest::Osd { .. } => {
                    let _ = reply_tx.send(ControlResponse::Ok);
                }
                ControlRequest::Quit => {
                    let _ = reply_tx.send(ControlResponse::Ok);
                    let _ = shutdown_for_handler.send(true);
                    break;
                }
            }
        }
        seen
    });

    // Status round-trip
    let p = sock_path.clone();
    let resp =
        tokio::task::spawn_blocking(move || send_control_request(&p, &ControlRequest::Status))
            .await
            .expect("join blocking status")
            .expect("status request should succeed");
    assert_eq!(resp, ControlResponse::Status(expected_report));

    // Reload round-trip
    let p = sock_path.clone();
    let resp =
        tokio::task::spawn_blocking(move || send_control_request(&p, &ControlRequest::Reload))
            .await
            .expect("join blocking reload")
            .expect("reload request should succeed");
    assert_eq!(resp, ControlResponse::Ok);

    // ToggleBar round-trip
    let p = sock_path.clone();
    let resp =
        tokio::task::spawn_blocking(move || send_control_request(&p, &ControlRequest::ToggleBar))
            .await
            .expect("join blocking toggle")
            .expect("toggle bar request should succeed");
    assert_eq!(resp, ControlResponse::Ok);

    // Quit round-trip (triggers clean shutdown and socket unlink)
    let p = sock_path.clone();
    let resp = tokio::task::spawn_blocking(move || send_control_request(&p, &ControlRequest::Quit))
        .await
        .expect("join blocking quit")
        .expect("quit request should succeed");
    assert_eq!(resp, ControlResponse::Ok);

    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server should exit promptly on shutdown")
        .expect("server task should not panic");

    let seen = handler_task.await.expect("handler task should not panic");
    assert_eq!(
        seen,
        vec![
            ControlRequest::Status,
            ControlRequest::Reload,
            ControlRequest::ToggleBar,
            ControlRequest::Quit,
        ]
    );

    assert!(
        !sock_path.exists(),
        "control socket should be unlinked on clean shutdown"
    );
}

#[tokio::test]
async fn test_control_server_survives_malformed_json_empty_probe_and_oversized_line() {
    let dir = TempDir::new().expect("create tempdir");
    let sock_path = dir.path().join("rusti-malformed.sock");
    let listener = bind_control_socket(&sock_path).expect("bind control socket");

    let (handler_tx, handler_rx) =
        async_channel::bounded::<(ControlRequest, oneshot::Sender<ControlResponse>)>(16);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let server_task = tokio::spawn(run_control_server(listener, handler_tx, shutdown_rx));
    let handler_task = tokio::spawn(async move {
        while let Ok((_req, reply_tx)) = handler_rx.recv().await {
            let _ = reply_tx.send(ControlResponse::Ok);
        }
    });

    // 1. Immediate EOF (simulates live-peer probe from bind_control_socket).
    let p = sock_path.clone();
    tokio::task::spawn_blocking(move || {
        let probe = StdUnixStream::connect(&p).expect("connect probe");
        drop(probe);
    })
    .await
    .expect("join probe");

    // 2. Malformed JSON line must return ControlResponse::Err without crashing the server.
    let p = sock_path.clone();
    let malformed_resp: ControlResponse = tokio::task::spawn_blocking(move || {
        let mut stream = StdUnixStream::connect(&p).expect("connect malformed client");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set read timeout");
        stream
            .write_all(b"{not valid json\n")
            .expect("write malformed line");
        stream.flush().expect("flush malformed line");

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read error response");
        serde_json::from_str(&line).expect("parse ControlResponse::Err JSON")
    })
    .await
    .expect("join malformed client");
    assert!(
        matches!(malformed_resp, ControlResponse::Err(ref msg) if !msg.is_empty()),
        "expected ControlResponse::Err for malformed JSON, got {malformed_resp:?}"
    );

    // 3. Oversized line (> MAX_CONTROL_LINE_BYTES) must be rejected cleanly without hanging.
    let p = sock_path.clone();
    let oversized_resp: Option<ControlResponse> = tokio::task::spawn_blocking(move || {
        let mut stream = StdUnixStream::connect(&p).expect("connect oversized client");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .expect("set write timeout");

        let mut payload = vec![b'a'; MAX_CONTROL_LINE_BYTES + 1024];
        payload.push(b'\n');
        let _ = stream.write_all(&payload);
        let _ = stream.flush();

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => serde_json::from_str(&line).ok(),
        }
    })
    .await
    .expect("join oversized client");
    if let Some(resp) = oversized_resp {
        assert!(
            matches!(resp, ControlResponse::Err(_)),
            "oversized line must not produce Ok/Status, got {resp:?}"
        );
    }

    // 4. Subsequent valid request must still succeed.
    let p = sock_path.clone();
    let resp =
        tokio::task::spawn_blocking(move || send_control_request(&p, &ControlRequest::Reload))
            .await
            .expect("join recovery reload")
            .expect("valid request after malformed clients must succeed");
    assert_eq!(resp, ControlResponse::Ok);

    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server should shut down")
        .expect("server task should not panic");
    handler_task.abort();
}

#[test]
fn test_resolve_control_socket_path_env_and_fallback() {
    let explicit = resolve_control_socket_path(
        Some("/tmp/custom-rusti.sock"),
        Some("/run/user/1000"),
        Some("wayland-1"),
    )
    .expect("explicit RUSTI_CONTROL_SOCKET should resolve");
    assert_eq!(explicit, PathBuf::from("/tmp/custom-rusti.sock"));

    let fallback =
        resolve_control_socket_path(Some("   "), Some("/run/user/1000"), Some("wayland-1"))
            .expect("empty override should fall back to XDG_RUNTIME_DIR + WAYLAND_DISPLAY");
    assert_eq!(
        fallback,
        PathBuf::from("/run/user/1000/rusti-wayland-1.sock")
    );

    let missing = resolve_control_socket_path(None, Some("/run/user/1000"), None)
        .expect_err("missing WAYLAND_DISPLAY should fail");
    assert!(matches!(missing, ControlError::MissingSocketEnv));
}

#[test]
fn test_parse_smaps_rollup_and_proc_status_memory() {
    let smaps_fixture = "\
5611d408d000-7ffe07d67000 ---p 00000000 00:00 0                          [rollup]
Rss:               34816 kB
Pss:               18432 kB
Pss_Dirty:         10240 kB
Shared_Clean:      16384 kB
";
    assert_eq!(
        parse_smaps_rollup_kib(smaps_fixture),
        Some((34_816, Some(18_432)))
    );

    let smaps_without_pss = "Rss:                4096 kB\nShared_Clean:       1024 kB\n";
    assert_eq!(
        parse_smaps_rollup_kib(smaps_without_pss),
        Some((4_096, None))
    );

    assert_eq!(parse_smaps_rollup_kib("Pss: 100 kB\n"), None);

    let status_fixture = "\
Name:\trustid
State:\tS (sleeping)
VmPeak:\t   90000 kB
VmRSS:\t   28160 kB
RssAnon:\t   12000 kB
";
    assert_eq!(parse_proc_status_vmrss_kib(status_fixture), Some(28_160));
    assert_eq!(parse_proc_status_vmrss_kib("Name:\trustid\n"), None);

    let (rss_kib, _pss_kib) = read_self_memory_kib();
    assert!(
        rss_kib > 0,
        "read_self_memory_kib should read a positive RSS for the test process"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn full_listen_queue_respects_client_deadline() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("busy.sock");
    let socket = tokio::net::UnixSocket::new_stream().expect("socket");
    socket.bind(&path).expect("bind");
    let listener = socket.listen(0).expect("listen");
    // Linux admits one pending connection at backlog zero. Do not accept it.
    let _pending = StdUnixStream::connect(&path).expect("fill queue");
    let task = tokio::task::spawn_blocking(move || {
        send_control_request_with_timeout(&path, &ControlRequest::Status, Duration::from_millis(80))
    });
    // Drop the listener even on regression so a stuck connect cannot hang CI.
    let result = tokio::time::timeout(Duration::from_secs(2), task).await;
    drop(listener);
    let reply = result
        .expect("connect exceeded deadline")
        .expect("client task");
    assert!(
        matches!(reply, Err(ControlError::Timeout { .. })),
        "{reply:?}"
    );
}

#[test]
fn test_send_control_request_not_running_and_timeout() {
    let dir = TempDir::new().expect("create tempdir");

    // 1. Nonexistent socket -> ControlError::NotRunning.
    let missing_path = dir.path().join("missing.sock");
    let err = send_control_request(&missing_path, &ControlRequest::Status)
        .expect_err("missing socket must return NotRunning");
    assert!(
        matches!(err, ControlError::NotRunning { ref path } if path == &missing_path),
        "expected ControlError::NotRunning, got {err:?}"
    );
    assert!(
        err.to_string().contains("rustid is not running"),
        "error message should mention 'rustid is not running', got: {err}"
    );

    // 2. Stale socket (listener dropped) -> ControlError::NotRunning.
    let stale_path = dir.path().join("stale.sock");
    {
        let _stale = StdUnixListener::bind(&stale_path).expect("bind stale socket");
    }
    let err = send_control_request(&stale_path, &ControlRequest::Status)
        .expect_err("stale socket must return NotRunning");
    assert!(
        matches!(err, ControlError::NotRunning { ref path } if path == &stale_path),
        "expected ControlError::NotRunning for stale socket, got {err:?}"
    );

    // 3. Stalled peer that accepts and never replies -> ControlError::Timeout.
    let stalled_path = dir.path().join("stalled.sock");
    let stalled_listener = StdUnixListener::bind(&stalled_path).expect("bind stalled socket");
    let peer = std::thread::spawn(move || {
        if let Ok((_stream, _addr)) = stalled_listener.accept() {
            std::thread::sleep(Duration::from_millis(500));
        }
    });

    let err = send_control_request_with_timeout(
        &stalled_path,
        &ControlRequest::Status,
        Duration::from_millis(120),
    )
    .expect_err("stalled peer must time out");
    assert!(
        matches!(err, ControlError::Timeout { ref path, .. } if path == &stalled_path),
        "expected ControlError::Timeout, got {err:?}"
    );

    peer.join().expect("join stalled peer thread");

    // 4. Oversized response from peer -> ControlError::LineTooLong.
    let huge_path = dir.path().join("huge-reply.sock");
    let huge_listener = StdUnixListener::bind(&huge_path).expect("bind huge-reply socket");
    let huge_peer = std::thread::spawn(move || {
        if let Ok((mut stream, _addr)) = huge_listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut req_line = String::new();
            let _ = reader.read_line(&mut req_line);
            let mut oversized = vec![b'x'; MAX_CONTROL_LINE_BYTES + 256];
            oversized.push(b'\n');
            let _ = stream.write_all(&oversized);
            let _ = stream.flush();
        }
    });

    let err = send_control_request(&huge_path, &ControlRequest::Status)
        .expect_err("oversized server reply must fail with LineTooLong");
    assert!(
        matches!(err, ControlError::LineTooLong { max_bytes } if max_bytes == MAX_CONTROL_LINE_BYTES),
        "expected ControlError::LineTooLong, got {err:?}"
    );

    huge_peer.join().expect("join huge-reply peer thread");
}

#[tokio::test]
async fn test_control_server_returns_err_when_handler_channel_is_closed() {
    let dir = TempDir::new().expect("create tempdir");
    let sock_path = dir.path().join("rusti-closed-handler.sock");
    let listener = bind_control_socket(&sock_path).expect("bind control socket");

    let (handler_tx, handler_rx) =
        async_channel::bounded::<(ControlRequest, oneshot::Sender<ControlResponse>)>(4);
    drop(handler_rx);

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let server_task = tokio::spawn(run_control_server(listener, handler_tx, shutdown_rx));

    let p = sock_path.clone();
    let resp =
        tokio::task::spawn_blocking(move || send_control_request(&p, &ControlRequest::Reload))
            .await
            .expect("join blocking request")
            .expect("server should still return structured Err response when handler is closed");
    assert!(
        matches!(resp, ControlResponse::Err(ref msg) if !msg.is_empty()),
        "expected ControlResponse::Err, got {resp:?}"
    );

    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server should exit on shutdown")
        .expect("server task should not panic");
}

#[tokio::test]
async fn test_control_server_shutdown_unlinks_own_socket_and_preserves_replaced_socket() {
    let dir = TempDir::new().expect("create tempdir");

    // Case 1: clean shutdown unlinks the server's own socket file.
    let own_path = dir.path().join("rusti-own.sock");
    let own_listener = bind_control_socket(&own_path).expect("bind own socket");
    let (own_tx, _own_rx) =
        async_channel::bounded::<(ControlRequest, oneshot::Sender<ControlResponse>)>(4);
    let (own_shutdown_tx, own_shutdown_rx) = watch::channel(false);
    let own_task = tokio::spawn(run_control_server(own_listener, own_tx, own_shutdown_rx));

    let _ = own_shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(2), own_task)
        .await
        .expect("own server should shut down promptly")
        .expect("own server task should not panic");
    assert!(
        !own_path.exists(),
        "clean shutdown must unlink the server's own socket file"
    );

    // Case 2: if another socket inode replaced the path before shutdown, cleanup must NOT delete it.
    let shared_path = dir.path().join("rusti-replaced.sock");
    let first_listener = bind_control_socket(&shared_path).expect("bind initial control socket");
    let first_meta = fs::symlink_metadata(&shared_path).expect("stat initial socket");
    let first_id = (first_meta.dev(), first_meta.ino());

    let (handler_tx, handler_rx) =
        async_channel::bounded::<(ControlRequest, oneshot::Sender<ControlResponse>)>(4);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let server_task = tokio::spawn(run_control_server(first_listener, handler_tx, shutdown_rx));
    let handler_task = tokio::spawn(async move {
        if let Ok((_req, reply_tx)) = handler_rx.recv().await {
            let _ = reply_tx.send(ControlResponse::Ok);
        }
    });

    // Round-trip one request so run_control_server is guaranteed past startup inode capture.
    let p = shared_path.clone();
    let resp =
        tokio::task::spawn_blocking(move || send_control_request(&p, &ControlRequest::Reload))
            .await
            .expect("join warmup reload")
            .expect("warmup reload should succeed");
    assert_eq!(resp, ControlResponse::Ok);

    // Replace the path with a new live UnixListener (different inode) before shutdown runs.
    fs::remove_file(&shared_path).expect("unlink initial socket path to simulate replacement");
    let replacement_listener =
        StdUnixListener::bind(&shared_path).expect("bind replacement socket at same path");
    let replacement_meta = fs::symlink_metadata(&shared_path).expect("stat replacement socket");
    let replacement_id = (replacement_meta.dev(), replacement_meta.ino());
    assert_ne!(
        first_id, replacement_id,
        "replacement socket must have a distinct inode"
    );

    // Shut down the original server; it must leave the replacement socket intact.
    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("original server should shut down promptly")
        .expect("original server task should not panic");
    handler_task.abort();

    let after_meta = fs::symlink_metadata(&shared_path)
        .expect("replacement socket must still exist after original server shuts down");
    assert_eq!(
        (after_meta.dev(), after_meta.ino()),
        replacement_id,
        "replacement socket inode must remain untouched"
    );

    // Confirm the replacement listener is still reachable on disk.
    let probe = StdUnixStream::connect(&shared_path)
        .expect("replacement socket must remain connectable after original server shutdown");
    drop(probe);
    drop(replacement_listener);
}

#[tokio::test]
async fn test_m2_control_requests_and_status_flags_roundtrip() {
    // Default StatusReport flags must be false, and M1-shaped JSON omitting them must default to false.
    let default_status = StatusReport::default();
    assert!(!default_status.caffeine_active);
    assert!(!default_status.lid_awake_active);
    assert!(!default_status.control_center_open);

    let m1_json = r#"{"rss_kib":12000,"pss_kib":6000,"uptime_secs":10,"outputs":["eDP-1"],"config_reloads":1,"last_error":null}"#;
    let decoded_m1: StatusReport =
        serde_json::from_str(m1_json).expect("deserialize M1 StatusReport without M2 flags");
    assert_eq!(decoded_m1.rss_kib, 12_000);
    assert!(!decoded_m1.caffeine_active);
    assert!(!decoded_m1.lid_awake_active);
    assert!(!decoded_m1.control_center_open);
    assert!(!decoded_m1.overview_open);

    // Wire-format check for new ControlRequest & OsdAction variants.
    assert_eq!(
        serde_json::to_string(&ControlRequest::ToggleControlCenter)
            .expect("serialize ToggleControlCenter"),
        r#"{"cmd":"toggle-control-center"}"#
    );
    assert_eq!(
        serde_json::to_string(&ControlRequest::ToggleCaffeine).expect("serialize ToggleCaffeine"),
        r#"{"cmd":"toggle-caffeine"}"#
    );
    assert_eq!(
        serde_json::to_string(&ControlRequest::ToggleLidAwake).expect("serialize ToggleLidAwake"),
        r#"{"cmd":"toggle-lid-awake"}"#
    );
    for (action, expected_wire) in [
        (OsdAction::VolumeUp, r#"{"cmd":"osd","action":"volume-up"}"#),
        (
            OsdAction::VolumeDown,
            r#"{"cmd":"osd","action":"volume-down"}"#,
        ),
        (
            OsdAction::VolumeMute,
            r#"{"cmd":"osd","action":"volume-mute"}"#,
        ),
        (OsdAction::MicMute, r#"{"cmd":"osd","action":"mic-mute"}"#),
        (
            OsdAction::BrightnessUp,
            r#"{"cmd":"osd","action":"brightness-up"}"#,
        ),
        (
            OsdAction::BrightnessDown,
            r#"{"cmd":"osd","action":"brightness-down"}"#,
        ),
    ] {
        let req = ControlRequest::Osd { action };
        let encoded = serde_json::to_string(&req).expect("serialize Osd request");
        assert_eq!(encoded, expected_wire);
        let decoded: ControlRequest =
            serde_json::from_str(&encoded).expect("deserialize Osd request");
        assert_eq!(decoded, req);
    }

    // Full socket round-trip for M2 ControlRequests and StatusReport flags.
    let dir = TempDir::new().expect("create tempdir");
    let sock_path = dir.path().join("rusti-m2-control.sock");
    let listener = bind_control_socket(&sock_path).expect("bind M2 control socket");

    let (handler_tx, handler_rx) =
        async_channel::bounded::<(ControlRequest, oneshot::Sender<ControlResponse>)>(16);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let server_task = tokio::spawn(run_control_server(listener, handler_tx, shutdown_rx));

    let expected_report = StatusReport {
        rss_kib: 51_200,
        pss_kib: Some(24_000),
        uptime_secs: 42,
        outputs: vec!["HEADLESS-1".to_owned()],
        config_reloads: 1,
        last_error: None,
        caffeine_active: true,
        lid_awake_active: true,
        control_center_open: true,
        ..StatusReport::default()
    };
    let report_for_handler = expected_report.clone();
    let shutdown_for_handler = shutdown_tx.clone();

    let handler_task = tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Ok((req, reply_tx)) = handler_rx.recv().await {
            seen.push(req.clone());
            match req {
                ControlRequest::Status => {
                    let _ = reply_tx.send(ControlResponse::Status(report_for_handler.clone()));
                }
                ControlRequest::ToggleControlCenter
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
                | ControlRequest::ToggleBar
                | ControlRequest::ToggleOverview
                | ControlRequest::WidgetSet { .. }
                | ControlRequest::ExportTheme
                | ControlRequest::ApplyWallpaperAccent { .. }
                | ControlRequest::RestoreFixedTheme { .. }
                | ControlRequest::WallpaperNext
                | ControlRequest::Capture { .. }
                | ControlRequest::WallpaperFavoriteToggle { .. }
                | ControlRequest::Reload => {
                    let _ = reply_tx.send(ControlResponse::Ok);
                }
                ControlRequest::Quit => {
                    let _ = reply_tx.send(ControlResponse::Ok);
                    let _ = shutdown_for_handler.send(true);
                    break;
                }
            }
        }
        seen
    });

    let requests = vec![
        ControlRequest::ToggleControlCenter,
        ControlRequest::ToggleOverview,
        ControlRequest::ToggleCaffeine,
        ControlRequest::ToggleLidAwake,
        ControlRequest::Osd {
            action: OsdAction::VolumeUp,
        },
    ];
    for req in &requests {
        let p = sock_path.clone();
        let r = req.clone();
        let resp = tokio::task::spawn_blocking(move || send_control_request(&p, &r))
            .await
            .expect("join blocking M2 control request")
            .expect("M2 control request should succeed");
        assert_eq!(resp, ControlResponse::Ok);
    }

    let p = sock_path.clone();
    let status_resp =
        tokio::task::spawn_blocking(move || send_control_request(&p, &ControlRequest::Status))
            .await
            .expect("join blocking status")
            .expect("status request should succeed");
    assert_eq!(status_resp, ControlResponse::Status(expected_report));

    let p = sock_path.clone();
    let quit_resp =
        tokio::task::spawn_blocking(move || send_control_request(&p, &ControlRequest::Quit))
            .await
            .expect("join blocking quit")
            .expect("quit request should succeed");
    assert_eq!(quit_resp, ControlResponse::Ok);

    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server should shut down promptly")
        .expect("server task should not panic");

    let seen = handler_task.await.expect("handler task should not panic");
    assert_eq!(
        seen,
        vec![
            ControlRequest::ToggleControlCenter,
            ControlRequest::ToggleOverview,
            ControlRequest::ToggleCaffeine,
            ControlRequest::ToggleLidAwake,
            ControlRequest::Osd {
                action: OsdAction::VolumeUp,
            },
            ControlRequest::Status,
            ControlRequest::Quit,
        ]
    );
}

#[test]
fn notification_requests_roundtrip() {
    for cmd in [
        "toggle-dnd",
        "notification-invoke-latest",
        "notification-dismiss-latest",
        "notification-clear",
    ] {
        let wire = serde_json::json!({"cmd":cmd});
        let request: ControlRequest =
            serde_json::from_value(wire.clone()).expect("notification command");
        assert_eq!(serde_json::to_value(request).expect("encode"), wire);
    }
}

#[test]
fn legacy_status_defaults_notifications_off() {
    let legacy = serde_json::json!({"rss_kib":1,"uptime_secs":2,"outputs":[],"config_reloads":0});
    let report: StatusReport = serde_json::from_value(legacy).expect("legacy daemon");
    let status = serde_json::to_value(report).expect("encode status");
    for field in ["notifications_available", "dnd_active"] {
        assert_eq!(status[field], false);
    }
    for field in [
        "notification_count",
        "notification_unread",
        "notification_toasts",
    ] {
        assert_eq!(status[field], 0);
    }
}

#[test]
fn widget_socket_rejects_unknown_envelope_fields() {
    let bad = r#"{"cmd":"widget-set","id":"jobs","data":{"text":"hi"},"command":["test"]}"#;
    assert!(serde_json::from_str::<ControlRequest>(bad).is_err());
}

#[test]
fn widget_socket_requires_an_object_without_duplicate_or_unknown_fields() {
    for payload in [
        r#"["hi","","","",null,true]"#,
        "[]",
        r#"{"text":"a","text":"b"}"#,
        r#"{"command":["test"]}"#,
    ] {
        let line = format!(r#"{{"cmd":"widget-set","id":"jobs","data":{payload}}}"#);
        assert!(
            serde_json::from_str::<ControlRequest>(&line).is_err(),
            "accepted {payload}"
        );
    }
    let good = r#"{"cmd":"widget-set","id":"jobs","data":{"text":"hi"}}"#;
    assert!(serde_json::from_str::<ControlRequest>(good).is_ok());
}

#[test]
fn wallpaper_theme_control_requests_and_status_flag_roundtrip() {
    let apply = ControlRequest::ApplyWallpaperAccent {
        path: PathBuf::from("/tmp/sample.png"),
        export: true,
    };
    let wire = serde_json::to_string(&apply).expect("encode apply");
    assert_eq!(
        serde_json::from_str::<ControlRequest>(&wire).expect("decode apply"),
        apply
    );

    let default_apply: ControlRequest =
        serde_json::from_str(r#"{"cmd":"apply-wallpaper-accent","path":"/tmp/a.png"}"#)
            .expect("default export=false");
    assert_eq!(
        default_apply,
        ControlRequest::ApplyWallpaperAccent {
            path: PathBuf::from("/tmp/a.png"),
            export: false,
        }
    );

    let restore: ControlRequest =
        serde_json::from_str(r#"{"cmd":"restore-fixed-theme"}"#).expect("restore default");
    assert_eq!(restore, ControlRequest::RestoreFixedTheme { export: false });

    let legacy_status: StatusReport =
        serde_json::from_str(r#"{"rss_kib":1,"uptime_secs":2,"outputs":[],"config_reloads":0}"#)
            .expect("legacy status");
    assert!(!legacy_status.wallpaper_accent_active);
}

#[test]
fn wallpaper_rotation_control_requests_and_status_flag_roundtrip() {
    let next_wire = serde_json::json!({"cmd":"wallpaper-next"});
    let next_req: ControlRequest =
        serde_json::from_value(next_wire.clone()).expect("decode wallpaper-next");
    assert_eq!(next_req, ControlRequest::WallpaperNext);
    assert_eq!(serde_json::to_value(next_req).expect("encode"), next_wire);

    let fav_wire = serde_json::json!({"cmd":"wallpaper-favorite-toggle","path":"/tmp/sample.png"});
    let fav_req: ControlRequest =
        serde_json::from_value(fav_wire.clone()).expect("decode favorite-toggle");
    assert_eq!(
        fav_req,
        ControlRequest::WallpaperFavoriteToggle {
            path: PathBuf::from("/tmp/sample.png")
        }
    );
    assert_eq!(serde_json::to_value(fav_req).expect("encode"), fav_wire);

    let legacy = serde_json::json!({"rss_kib":1,"uptime_secs":2,"outputs":[],"config_reloads":0});
    let report: StatusReport = serde_json::from_value(legacy).expect("legacy status");
    assert!(!report.wallpaper_rotation_active);

    let active = StatusReport {
        wallpaper_rotation_active: true,
        ..StatusReport::default()
    };
    let encoded = serde_json::to_value(&active).expect("encode status");
    assert_eq!(encoded["wallpaper_rotation_active"], true);
}

#[test]
fn launcher_modes_wire_roundtrip() {
    for mode in [
        "apps",
        "windows",
        "clipboard",
        "wallpaper",
        "calc",
        "emoji",
        "projects",
        "actions",
    ] {
        let wire = serde_json::json!({"cmd": "toggle-launcher", "mode": mode});
        let req: ControlRequest =
            serde_json::from_value(wire.clone()).expect("decode toggle-launcher mode");
        assert_eq!(serde_json::to_value(req).expect("encode"), wire);
    }
}

#[test]
fn notes_launcher_mode_wire_roundtrip_and_status_privacy() {
    let wire = serde_json::json!({"cmd": "toggle-launcher", "mode": "notes"});
    let req: ControlRequest = serde_json::from_value(wire.clone()).expect("decode notes mode");
    assert_eq!(serde_json::to_value(req).expect("encode"), wire);

    let report = StatusReport {
        launcher_mode: Some(rusti_core::control::LauncherMode::Notes),
        ..StatusReport::default()
    };
    let encoded = serde_json::to_value(report).expect("encode status");
    assert_eq!(encoded["launcher_mode"], "notes");
    assert!(encoded.get("note_dirs").is_none());
    assert!(encoded.get("query").is_none());
}
