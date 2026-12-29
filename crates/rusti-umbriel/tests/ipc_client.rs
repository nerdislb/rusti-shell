use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rusti_umbriel::client::{MAX_LINE_BYTES, UmbrielClient, UmbrielError, resolve_socket_path};
use rusti_umbriel::protocol::{
    LogicalSize, Output, Overview, Rect, UmbrielAction, UmbrielEvent, Window, Workspace,
};
use rusti_umbriel::state::CompositorState;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::watch;

#[test]
fn test_resolve_socket_path_prefers_umbriel_socket_env() {
    let explicit = resolve_socket_path(
        Some("/tmp/custom-umbriel.sock"),
        Some("/run/user/1000"),
        Some("wayland-0"),
    )
    .expect("explicit UMBRIEL_SOCKET should resolve");
    assert_eq!(explicit, PathBuf::from("/tmp/custom-umbriel.sock"));

    let fallback = resolve_socket_path(None, Some("/run/user/1000"), Some("wayland-1"))
        .expect("XDG_RUNTIME_DIR + WAYLAND_DISPLAY fallback should resolve");
    assert_eq!(
        fallback,
        PathBuf::from("/run/user/1000/umbriel-wayland-1.sock")
    );

    let empty_env_fallback =
        resolve_socket_path(Some(""), Some("/run/user/1000"), Some("wayland-2"))
            .expect("empty UMBRIEL_SOCKET should fall back");
    assert_eq!(
        empty_env_fallback,
        PathBuf::from("/run/user/1000/umbriel-wayland-2.sock")
    );

    let whitespace_env_fallback =
        resolve_socket_path(Some("   "), Some("/run/user/1000/"), Some("wayland-3"))
            .expect("whitespace-only UMBRIEL_SOCKET should fall back");
    assert_eq!(
        whitespace_env_fallback,
        PathBuf::from("/run/user/1000/umbriel-wayland-3.sock")
    );

    assert!(matches!(
        resolve_socket_path(None, None, Some("wayland-0")),
        Err(UmbrielError::MissingSocketEnv)
    ));
    assert!(matches!(
        resolve_socket_path(None, Some("/run/user/1000"), None),
        Err(UmbrielError::MissingSocketEnv)
    ));
    assert!(matches!(
        resolve_socket_path(Some(""), Some(""), Some("wayland-0")),
        Err(UmbrielError::MissingSocketEnv)
    ));
}

#[test]
fn test_deserializes_umbriel_1_0_workspace_and_output_payloads() {
    let workspaces_line = r#"{"event":"workspaces","data":[{"id":"ws-1","name":"1","index":1,"output":"eDP-1","layout":"scrolling","layout_override":false,"active":true,"focused":true,"occupied":true,"named":false,"persistent":true,"previous":false,"urgent":false,"window_count":2,"focused_window":"0123456789abcdef0123456789abcdef","home_output":null,"future_unknown_field":42}]}"#;
    let ws_event: UmbrielEvent =
        serde_json::from_str(workspaces_line).expect("deserialize live workspaces event");
    match ws_event {
        UmbrielEvent::Workspaces(workspaces) => {
            assert_eq!(workspaces.len(), 1);
            let ws = &workspaces[0];
            assert_eq!(ws.id, "ws-1");
            assert_eq!(ws.name, "1");
            assert_eq!(ws.index, 1);
            assert_eq!(ws.output, "eDP-1");
            assert_eq!(ws.layout, "scrolling");
            assert!(ws.active);
            assert!(ws.focused);
            assert!(ws.occupied);
            assert!(!ws.named);
            assert!(ws.persistent);
            assert!(!ws.urgent);
            assert_eq!(ws.window_count, 2);
            assert_eq!(ws.focused_window, "0123456789abcdef0123456789abcdef");
            assert_eq!(ws.home_output, None);
        }
        other => panic!("expected Workspaces event, got {other:?}"),
    }

    let outputs_line = r#"{"event":"outputs","data":[{"active_workspace":"ws-1","adaptive_sync":null,"config_name":"Example Displays PanelHD Unknown","description":"Example Displays PanelHD (eDP-1)","direct_scanout":null,"enabled":true,"focused":true,"hdr_active":false,"logical_size":{"height":1080,"width":1920},"make":"Example Displays","model":"PanelHD","modes":[{"current":true,"height":1080,"preferred":true,"refresh_mhz":60001,"width":1920}],"name":"eDP-1","physical_size":{"height_mm":190,"width_mm":340},"position":{"x":0,"y":1080},"powered":true,"scale":1.0,"serial":"","transform":"normal","usable_area":{"height":1080,"width":1890,"x":30,"y":1080}}]}"#;
    let output_event: UmbrielEvent =
        serde_json::from_str(outputs_line).expect("deserialize live outputs event");
    match output_event {
        UmbrielEvent::Outputs(outputs) => {
            assert_eq!(outputs.len(), 1);
            let out: &Output = &outputs[0];
            assert_eq!(out.name, "eDP-1");
            assert!(out.enabled);
            assert!(out.powered);
            assert!(out.focused);
            assert_eq!(out.active_workspace.as_deref(), Some("ws-1"));
            assert_eq!(
                out.logical_size,
                LogicalSize {
                    width: 1920,
                    height: 1080
                }
            );
            assert_eq!(
                out.usable_area,
                Rect {
                    x: 30,
                    y: 1080,
                    width: 1890,
                    height: 1080
                }
            );
            assert!((out.scale - 1.0).abs() < f64::EPSILON);
            assert_eq!(out.transform, "normal");
        }
        other => panic!("expected Outputs event, got {other:?}"),
    }

    let windows_line = r#"{"event":"windows","data":[{"active":true,"app_id":"helium","border_effect":{"name":"","overlay":"","pool":"","source":"default","suppressed":false},"column":0,"content_type":"none","floating":false,"focused":true,"fullscreen":false,"h":1060,"id":"win-1","maximized":false,"maximized_to_edges":false,"minimizable":false,"minimized":false,"output":"eDP-1","parent":"","pid":-1,"pinned":false,"region":null,"row":0,"scratchpad":"","tab_hidden":false,"tab_index":-1,"tabbed":false,"title":"Browser","title_bar":false,"urgent":false,"visible":true,"w":929,"window_effect":{"name":"","pool":"","source":"default","suppressed":false},"windowed_fullscreen":false,"workspace":"ws-1","x":511,"xdg_tag":"","xwayland":false,"y":1090}]}"#;
    let win_event: UmbrielEvent =
        serde_json::from_str(windows_line).expect("deserialize live windows event");
    match win_event {
        UmbrielEvent::Windows(windows) => {
            assert_eq!(windows.len(), 1);
            let win = &windows[0];
            assert_eq!(win.id, "win-1");
            assert_eq!(win.app_id, "helium");
            assert_eq!(win.title, "Browser");
            assert_eq!(win.workspace, "ws-1");
            assert_eq!(win.output, "eDP-1");
            assert_eq!(win.pid, -1);
            assert_eq!(win.tab_index, -1);
            assert!(win.focused);
            assert_eq!((win.x, win.y, win.w, win.h), (511, 1090, 929, 1060));
        }
        other => panic!("expected Windows event, got {other:?}"),
    }

    let overview_line = r#"{"event":"overview","data":{"mode":"workspaces","open":false}}"#;
    let overview_event: UmbrielEvent =
        serde_json::from_str(overview_line).expect("deserialize live overview event");
    assert_eq!(
        overview_event,
        UmbrielEvent::Overview(Overview {
            open: false,
            mode: "workspaces".to_owned(),
        })
    );

    let unknown_line = r#"{"event":"keyboard_layout","data":{"name":"German"}}"#;
    let unknown_event: UmbrielEvent =
        serde_json::from_str(unknown_line).expect("deserialize unknown event family");
    assert_eq!(
        unknown_event,
        UmbrielEvent::Unknown {
            event: "keyboard_layout".to_owned(),
            data: json!({"name": "German"}),
        }
    );
}

#[test]
fn test_global_focused_window_ignores_inactive_workspace_focus() {
    let mut state = CompositorState::default();

    // Insert workspaces out of index order and across two outputs to verify sorting & filtering.
    state.apply_event(UmbrielEvent::Workspaces(vec![
        Workspace {
            id: "ws-2".to_owned(),
            name: "2".to_owned(),
            index: 2,
            output: "eDP-1".to_owned(),
            layout: "scrolling".to_owned(),
            active: true,
            focused: true,
            occupied: true,
            ..Workspace::default()
        },
        Workspace {
            id: "ws-1".to_owned(),
            name: "1".to_owned(),
            index: 1,
            output: "eDP-1".to_owned(),
            layout: "scrolling".to_owned(),
            active: false,
            focused: false,
            occupied: true,
            ..Workspace::default()
        },
        Workspace {
            id: "ws-ext-1".to_owned(),
            name: "1".to_owned(),
            index: 1,
            output: "DP-1".to_owned(),
            layout: "master".to_owned(),
            active: true,
            focused: false,
            occupied: true,
            ..Workspace::default()
        },
    ]));

    // Both windows have workspace-local `focused: true`, but only `ws-2` is globally focused.
    state.apply_event(UmbrielEvent::Windows(vec![
        Window {
            id: "win-ws1".to_owned(),
            app_id: "foot".to_owned(),
            title: "Terminal".to_owned(),
            workspace: "ws-1".to_owned(),
            output: "eDP-1".to_owned(),
            focused: true,
            ..Window::default()
        },
        Window {
            id: "win-ws2".to_owned(),
            app_id: "helium".to_owned(),
            title: "Browser".to_owned(),
            workspace: "ws-2".to_owned(),
            output: "eDP-1".to_owned(),
            focused: true,
            ..Window::default()
        },
        Window {
            id: "win-dp1".to_owned(),
            app_id: "code".to_owned(),
            title: "Editor".to_owned(),
            workspace: "ws-ext-1".to_owned(),
            output: "DP-1".to_owned(),
            focused: true,
            ..Window::default()
        },
    ]));

    let global = state
        .globally_focused_window()
        .expect("ws-2 focused window should be globally focused");
    assert_eq!(global.id, "win-ws2");

    // Workspaces for eDP-1 must be sorted by index (ws-1 before ws-2).
    let edp_workspaces: Vec<&str> = state
        .workspaces_for_output("eDP-1")
        .into_iter()
        .map(|ws| ws.id.as_str())
        .collect();
    assert_eq!(edp_workspaces, vec!["ws-1", "ws-2"]);

    // Windows for DP-1 must contain only DP-1 windows.
    let dp1_windows: Vec<&str> = state
        .windows_for_output("DP-1")
        .into_iter()
        .map(|w| w.id.as_str())
        .collect();
    assert_eq!(dp1_windows, vec!["win-dp1"]);

    // Full snapshot replacement: replacing workspaces with no focused workspace clears global focus,
    // without touching existing windows snapshot.
    state.apply_event(UmbrielEvent::Workspaces(vec![Workspace {
        id: "ws-1".to_owned(),
        name: "1".to_owned(),
        index: 1,
        output: "eDP-1".to_owned(),
        focused: false,
        ..Workspace::default()
    }]));
    assert!(state.globally_focused_window().is_none());
    assert_eq!(state.workspaces_for_output("eDP-1").len(), 1);
    assert_eq!(state.windows_for_output("eDP-1").len(), 2);

    // Unknown events leave existing snapshot state untouched.
    state.apply_event(UmbrielEvent::Unknown {
        event: "submap".to_owned(),
        data: json!("resize"),
    });
    assert_eq!(state.workspaces_for_output("eDP-1").len(), 1);
}

#[test]
fn overview_uses_explicit_actions_without_a_window_or_focus_command() {
    for (action, name) in [
        (UmbrielAction::OverviewOpen, "overview-open"),
        (UmbrielAction::OverviewClose, "overview-close"),
    ] {
        assert_eq!(
            serde_json::to_value(action).expect("overview request"),
            json!({"cmd":"action","action":name})
        );
    }
}

#[test]
fn test_action_serialization_matches_umbriel_typed_schema() {
    assert_eq!(
        serde_json::to_value(UmbrielAction::WorkspaceSetLayout { layout: "stacking" })
            .expect("workspace layout"),
        json!({"cmd":"action","action":"workspace-set-layout","layout":"stacking"})
    );
    assert_eq!(
        serde_json::to_value(UmbrielAction::WindowToggleFloating {
            window: "win-1".into()
        })
        .expect("floating window"),
        json!({"cmd":"action","action":"window-toggle-floating","window":"win-1"})
    );
    let switch_with_output = UmbrielAction::WorkspaceSwitch {
        workspace: 2,
        output: Some("eDP-1".to_owned()),
    };
    let json_with_output =
        serde_json::to_string(&switch_with_output).expect("serialize WorkspaceSwitch with output");
    assert_eq!(
        json_with_output,
        r#"{"cmd":"action","action":"workspace-switch","workspace":2,"output":"eDP-1"}"#
    );

    // Optional `output: None` MUST be omitted (Umbriel rejects null/empty optional fields).
    let switch_without_output = UmbrielAction::WorkspaceSwitch {
        workspace: 3,
        output: None,
    };
    let val_without_output: Value = serde_json::to_value(&switch_without_output)
        .expect("serialize WorkspaceSwitch without output");
    assert_eq!(
        val_without_output,
        json!({"cmd": "action", "action": "workspace-switch", "workspace": 3})
    );
    assert!(
        val_without_output.get("output").is_none(),
        "None output must be omitted from JSON"
    );

    // Empty optional `output: Some("")` should also be omitted rather than sent empty.
    let switch_empty_output = UmbrielAction::WorkspaceSwitch {
        workspace: 4,
        output: Some(String::new()),
    };
    let val_empty_output: Value = serde_json::to_value(&switch_empty_output)
        .expect("serialize WorkspaceSwitch with empty output");
    assert_eq!(
        val_empty_output,
        json!({"cmd": "action", "action": "workspace-switch", "workspace": 4})
    );

    // A name stays a string: Umbriel reads a number as a position.
    let open = UmbrielAction::WorkspaceOpen {
        name: "2".to_owned(),
    };
    assert_eq!(
        serde_json::to_value(&open).expect("serialize WorkspaceOpen"),
        json!({"cmd": "action", "action": "workspace-switch", "workspace": "2", "create": true})
    );

    assert_eq!(
        serde_json::to_string(&UmbrielAction::WorkspaceNext).expect("serialize WorkspaceNext"),
        r#"{"cmd":"action","action":"workspace-next"}"#
    );
    assert_eq!(
        serde_json::to_string(&UmbrielAction::WorkspacePrevious)
            .expect("serialize WorkspacePrevious"),
        r#"{"cmd":"action","action":"workspace-previous"}"#
    );
    assert_eq!(
        serde_json::to_string(&UmbrielAction::WindowFocus {
            window: "0123456789abcdef0123456789abcdef".to_owned(),
        })
        .expect("serialize WindowFocus"),
        r#"{"cmd":"action","action":"window-focus","window":"0123456789abcdef0123456789abcdef"}"#
    );
    assert_eq!(
        serde_json::to_string(&UmbrielAction::Spawn {
            command: "foot --title dev".to_owned(),
        })
        .expect("serialize Spawn"),
        r#"{"cmd":"action","action":"spawn","command":"foot --title dev"}"#
    );
    assert_eq!(
        serde_json::to_string(&UmbrielAction::SessionQuit).expect("serialize SessionQuit"),
        r#"{"cmd":"action","action":"session-quit"}"#
    );
}

#[tokio::test]
async fn test_client_skips_malformed_json_and_reconnects() {
    let dir = TempDir::new().expect("create tempdir");
    let socket_path = dir.path().join("umbriel-test.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind mock unix socket");

    let server_task = tokio::spawn(async move {
        // First connection: accept subscribe, send valid workspaces snapshot, malformed line,
        // unknown future event, then close EOF.
        let (stream1, _) = listener.accept().await.expect("accept connection 1");
        let (read1, mut write1) = stream1.into_split();
        let mut reader1 = BufReader::new(read1);
        let mut sub_line1 = String::new();
        reader1
            .read_line(&mut sub_line1)
            .await
            .expect("read subscribe line 1");
        let sub_json1: Value = serde_json::from_str(&sub_line1).expect("parse subscribe line 1");
        assert_eq!(
            sub_json1,
            json!({"cmd": "subscribe", "events": ["workspaces", "windows"]})
        );

        write1
            .write_all(
                concat!(
                    r#"{"event":"workspaces","data":[{"id":"ws-1","name":"1","index":1,"output":"eDP-1","active":true,"focused":true}]}"#,
                    "\n",
                    "not-json\n",
                    r#"{"event":"future_family","data":{"ok":true}}"#,
                    "\n",
                )
                .as_bytes(),
            )
            .await
            .expect("write connection 1 payload");
        write1.flush().await.expect("flush connection 1");
        drop(write1);
        drop(reader1);

        // Second connection: accept resubscribe and send updated full workspaces snapshot.
        let (stream2, _) = listener.accept().await.expect("accept connection 2");
        let (read2, mut write2) = stream2.into_split();
        let mut reader2 = BufReader::new(read2);
        let mut sub_line2 = String::new();
        reader2
            .read_line(&mut sub_line2)
            .await
            .expect("read subscribe line 2");
        let sub_json2: Value = serde_json::from_str(&sub_line2).expect("parse subscribe line 2");
        assert_eq!(
            sub_json2,
            json!({"cmd": "subscribe", "events": ["workspaces", "windows"]})
        );

        write2
            .write_all(
                concat!(
                    r#"{"event":"workspaces","data":[{"id":"ws-2","name":"2","index":2,"output":"eDP-1","active":true,"focused":true}]}"#,
                    "\n",
                )
                .as_bytes(),
            )
            .await
            .expect("write connection 2 payload");
        write2.flush().await.expect("flush connection 2");

        // Keep connection open briefly until client shuts down.
        let mut sink = String::new();
        let _ = reader2.read_line(&mut sink).await;
    });

    let client = UmbrielClient::new(socket_path);
    let (tx, rx) = async_channel::bounded(16);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let client_task = tokio::spawn(async move {
        client
            .subscribe_loop(&["workspaces", "windows"], tx, shutdown_rx)
            .await;
    });

    let mut state = CompositorState::default();

    let ev1 = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for event 1")
        .expect("channel closed before event 1");
    assert!(matches!(&ev1, UmbrielEvent::Workspaces(ws) if ws.len() == 1 && ws[0].id == "ws-1"));
    state.apply_event(ev1);
    assert_eq!(state.workspaces_for_output("eDP-1")[0].id, "ws-1");

    let ev2 = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for unknown event")
        .expect("channel closed before unknown event");
    assert_eq!(
        ev2,
        UmbrielEvent::Unknown {
            event: "future_family".to_owned(),
            data: json!({"ok": true}),
        }
    );
    state.apply_event(ev2);

    let ev3 = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for reconnected event")
        .expect("channel closed before reconnected event");
    assert!(matches!(&ev3, UmbrielEvent::Workspaces(ws) if ws.len() == 1 && ws[0].id == "ws-2"));
    state.apply_event(ev3);
    assert_eq!(state.workspaces_for_output("eDP-1").len(), 1);
    assert_eq!(state.workspaces_for_output("eDP-1")[0].id, "ws-2");

    shutdown_tx.send(true).expect("signal shutdown");
    tokio::time::timeout(Duration::from_secs(2), client_task)
        .await
        .expect("subscribe_loop should exit promptly on shutdown")
        .expect("client task should not panic");
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("mock server should finish")
        .expect("server task should not panic");
}

#[tokio::test]
async fn test_client_skips_oversized_line_and_continues() {
    let dir = TempDir::new().expect("create tempdir");
    let socket_path = dir.path().join("umbriel-oversized.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind mock unix socket");

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept connection");
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut sub_line = String::new();
        reader
            .read_line(&mut sub_line)
            .await
            .expect("read subscribe line");

        // Send first valid event.
        write_half
            .write_all(
                b"{\"event\":\"overview\",\"data\":{\"mode\":\"workspaces\",\"open\":false}}\n",
            )
            .await
            .expect("write overview 1");

        // Send a single line larger than MAX_LINE_BYTES (4 MiB) in chunks.
        let chunk = vec![b'a'; 64 * 1024];
        let mut remaining = MAX_LINE_BYTES + 1024;
        while remaining > 0 {
            let to_write = remaining.min(chunk.len());
            write_half
                .write_all(&chunk[..to_write])
                .await
                .expect("write oversized chunk");
            remaining -= to_write;
        }
        write_half
            .write_all(b"\n")
            .await
            .expect("write oversized newline");

        // Send second valid event on the SAME connection to prove recovery without reconnect.
        write_half
            .write_all(b"{\"event\":\"overview\",\"data\":{\"mode\":\"spread\",\"open\":true}}\n")
            .await
            .expect("write overview 2");
        write_half.flush().await.expect("flush");

        let mut sink = String::new();
        let _ = reader.read_line(&mut sink).await;
    });

    let client = UmbrielClient::new(socket_path);
    let (tx, rx) = async_channel::bounded(8);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let client_task = tokio::spawn(async move {
        client.subscribe_loop(&["overview"], tx, shutdown_rx).await;
    });

    let ev1 = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for overview 1")
        .expect("channel closed before overview 1");
    assert_eq!(
        ev1,
        UmbrielEvent::Overview(Overview {
            open: false,
            mode: "workspaces".to_owned(),
        })
    );

    let ev2 = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for overview 2 after oversized line")
        .expect("channel closed before overview 2");
    assert_eq!(
        ev2,
        UmbrielEvent::Overview(Overview {
            open: true,
            mode: "spread".to_owned(),
        })
    );

    shutdown_tx.send(true).expect("signal shutdown");
    tokio::time::timeout(Duration::from_secs(2), client_task)
        .await
        .expect("client should exit promptly on shutdown")
        .expect("client task should not panic");
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server should finish")
        .expect("server task should not panic");
}

#[tokio::test]
async fn test_subscribe_loop_shuts_down_promptly_while_backing_off() {
    let dir = TempDir::new().expect("create tempdir");
    let missing_socket = dir.path().join("does-not-exist.sock");

    let client = UmbrielClient::new(missing_socket);
    let (tx, _rx) = async_channel::bounded(4);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let client_task = tokio::spawn(async move {
        client
            .subscribe_loop(&["workspaces"], tx, shutdown_rx)
            .await;
    });

    // Let the client enter reconnect backoff sleep.
    tokio::time::sleep(Duration::from_millis(50)).await;
    shutdown_tx.send(true).expect("signal shutdown");

    tokio::time::timeout(Duration::from_millis(500), client_task)
        .await
        .expect("subscribe_loop must wake immediately from backoff on shutdown")
        .expect("client task should not panic");
}

#[tokio::test]
async fn test_send_action_roundtrip_ok_err_and_timeout() {
    let dir = TempDir::new().expect("create tempdir");
    let socket_path = dir.path().join("umbriel-action.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind mock action socket");

    let server_task = tokio::spawn(async move {
        // Request 1: WindowFocus -> {"ok": null}
        let (stream1, _) = listener.accept().await.expect("accept action 1");
        let (r1, mut w1) = stream1.into_split();
        let mut line1 = String::new();
        BufReader::new(r1)
            .read_line(&mut line1)
            .await
            .expect("read action 1");
        assert_eq!(
            serde_json::from_str::<Value>(&line1).expect("parse action 1"),
            json!({"cmd": "action", "action": "window-focus", "window": "win-99"})
        );
        w1.write_all(b"{\"ok\":null}\n")
            .await
            .expect("reply ok null");
        w1.flush().await.expect("flush action 1");

        // Request 2: WorkspaceSwitch without output -> {"ok": true}
        let (stream2, _) = listener.accept().await.expect("accept action 2");
        let (r2, mut w2) = stream2.into_split();
        let mut line2 = String::new();
        BufReader::new(r2)
            .read_line(&mut line2)
            .await
            .expect("read action 2");
        let val2: Value = serde_json::from_str(&line2).expect("parse action 2");
        assert_eq!(
            val2,
            json!({"cmd": "action", "action": "workspace-switch", "workspace": 2})
        );
        assert!(val2.get("output").is_none());
        w2.write_all(b"{\"ok\":true}\n")
            .await
            .expect("reply ok true");
        w2.flush().await.expect("flush action 2");

        // Request 3: Spawn -> {"err": "command not found"}
        let (stream3, _) = listener.accept().await.expect("accept action 3");
        let (r3, mut w3) = stream3.into_split();
        let mut line3 = String::new();
        BufReader::new(r3)
            .read_line(&mut line3)
            .await
            .expect("read action 3");
        assert_eq!(
            serde_json::from_str::<Value>(&line3).expect("parse action 3"),
            json!({"cmd": "action", "action": "spawn", "command": "nonexistent"})
        );
        w3.write_all(b"{\"err\":\"command not found\"}\n")
            .await
            .expect("reply err");
        w3.flush().await.expect("flush action 3");

        // Request 4: Unexpected JSON reply without ok/err -> Protocol error.
        let (stream4, _) = listener.accept().await.expect("accept action 4");
        let (r4, mut w4) = stream4.into_split();
        let mut line4 = String::new();
        BufReader::new(r4)
            .read_line(&mut line4)
            .await
            .expect("read action 4");
        w4.write_all(b"{}\n")
            .await
            .expect("reply empty json object");
        w4.flush().await.expect("flush action 4");

        // Request 5: Peer closes immediately without replying -> Protocol error.
        let (stream5, _) = listener.accept().await.expect("accept action 5");
        let (r5, w5) = stream5.into_split();
        let mut line5 = String::new();
        BufReader::new(r5)
            .read_line(&mut line5)
            .await
            .expect("read action 5");
        drop(w5);

        // Request 6: Stalled peer that accepts and never replies.
        let (stream6, _) = listener.accept().await.expect("accept action 6");
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop(stream6);
    });

    let client = UmbrielClient::new(socket_path).with_action_timeout(Duration::from_millis(150));

    client
        .send_action(UmbrielAction::WindowFocus {
            window: "win-99".to_owned(),
        })
        .await
        .expect("WindowFocus with {\"ok\":null} should succeed");

    client
        .send_action(UmbrielAction::WorkspaceSwitch {
            workspace: 2,
            output: None,
        })
        .await
        .expect("WorkspaceSwitch with {\"ok\":true} should succeed");

    let remote_err = client
        .send_action(UmbrielAction::Spawn {
            command: "nonexistent".to_owned(),
        })
        .await
        .expect_err("Spawn with {\"err\":...} must return Err");
    assert!(
        matches!(remote_err, UmbrielError::Remote(ref msg) if msg == "command not found"),
        "expected Remote error, got {remote_err:?}"
    );

    let proto_empty = client
        .send_action(UmbrielAction::WorkspacePrevious)
        .await
        .expect_err("reply without ok/err must return Protocol error");
    assert!(
        matches!(proto_empty, UmbrielError::Protocol(_)),
        "expected Protocol error, got {proto_empty:?}"
    );

    let proto_eof = client
        .send_action(UmbrielAction::WorkspacePrevious)
        .await
        .expect_err("EOF before reply must return Protocol error");
    assert!(
        matches!(proto_eof, UmbrielError::Protocol(_)),
        "expected Protocol error on EOF, got {proto_eof:?}"
    );

    let timeout_err = client
        .send_action(UmbrielAction::WorkspaceNext)
        .await
        .expect_err("stalled socket must time out");
    assert!(
        matches!(timeout_err, UmbrielError::Timeout { .. }),
        "expected Timeout error, got {timeout_err:?}"
    );

    server_task.await.expect("server task should not panic");
}

#[tokio::test]
async fn test_subscribe_loop_stops_on_compositor_error_response() {
    let dir = TempDir::new().expect("create tempdir");
    let socket_path = dir.path().join("umbriel-subscribe-err.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind mock unix socket");

    let connections = Arc::new(AtomicUsize::new(0));
    let server_connections = Arc::clone(&connections);
    let (stop_tx, mut stop_rx) = watch::channel(false);

    let server_task = tokio::spawn(async move {
        loop {
            let accept_res = tokio::select! {
                biased;
                _ = stop_rx.changed() => break,
                res = listener.accept() => res,
            };
            let (stream, _) = accept_res.expect("accept connection");
            server_connections.fetch_add(1, Ordering::SeqCst);

            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut sub_line = String::new();
            reader
                .read_line(&mut sub_line)
                .await
                .expect("read subscribe line");

            write_half
                .write_all(b"{\"err\":\"unknown event family\"}\n")
                .await
                .expect("write err response");
            write_half.flush().await.expect("flush err response");
            drop(write_half);
            drop(reader);
        }
    });

    let client = UmbrielClient::new(socket_path);
    let (tx, rx) = async_channel::bounded(8);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);

    let client_task = tokio::spawn(async move {
        client
            .subscribe_loop(&["workspaces", "bogus_family"], tx, shutdown_rx)
            .await;
    });

    let finished = tokio::time::timeout(Duration::from_millis(500), client_task).await;
    let _ = stop_tx.send(true);
    server_task.await.expect("server task should not panic");

    finished
        .expect("subscribe_loop must exit promptly on compositor err response")
        .expect("client task should not panic");
    assert_eq!(
        connections.load(Ordering::SeqCst),
        1,
        "subscribe_loop must not reconnect after compositor rejects subscription"
    );
    assert!(
        rx.is_empty(),
        "no events should be emitted for rejected subscription"
    );
    assert!(
        rx.try_recv().is_err(),
        "event channel should contain zero events and be closed"
    );
}
