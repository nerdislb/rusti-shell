use std::fs;

use rusti_core::config::DockConfig;
use rusti_ui::desktop::DesktopIndex;
use rusti_ui::dock::{
    DockPickerRefresh, DockPrimaryClick, build_dock_window_picker_model, dock_entry_tooltip,
    dock_window_badge_text, reconcile_open_context_menu, reconcile_open_window_picker,
    resolve_dock_primary_click, resolve_live_window_focus,
};
use rusti_ui::model::project_dock;
use rusti_umbriel::{CompositorState, UmbrielAction, UmbrielEvent, Window, Workspace};
use tempfile::TempDir;

fn write_desktop_entry(dir: &TempDir, id: &str, name: &str, exec: &str, wm_class: Option<&str>) {
    let mut contents =
        format!("[Desktop Entry]\nType=Application\nName={name}\nIcon={id}\nExec={exec}\n");
    if let Some(wm) = wm_class {
        contents.push_str(&format!("StartupWMClass={wm}\n"));
    }
    fs::write(dir.path().join(format!("{id}.desktop")), contents).expect("write desktop fixture");
}

fn fixture_index() -> (TempDir, DesktopIndex) {
    let dir = TempDir::new().expect("create desktop tempdir");
    write_desktop_entry(&dir, "foot", "Foot", "foot", None);
    write_desktop_entry(&dir, "helium", "Helium", "helium %U", None);
    write_desktop_entry(
        &dir,
        "hermes",
        "Hermes",
        "hermes-client %U",
        Some("com.nousresearch.hermes"),
    );
    let index = DesktopIndex::scan_dirs(&[dir.path().to_path_buf()]);
    (dir, index)
}

fn sample_workspaces() -> Vec<Workspace> {
    vec![
        Workspace {
            id: "ws-1".into(),
            index: 1,
            name: String::new(),
            output: "eDP-1".into(),
            active: true,
            focused: true,
            ..Workspace::default()
        },
        Workspace {
            id: "ws-2".into(),
            index: 2,
            name: "code".into(),
            output: "eDP-1".into(),
            active: false,
            focused: false,
            ..Workspace::default()
        },
    ]
}

#[test]
fn project_dock_groups_multiple_windows_with_sanitized_metadata_and_global_focus() {
    let (_dir, index) = fixture_index();
    let mut state = CompositorState::new();
    state.apply_event(UmbrielEvent::Workspaces(sample_workspaces()));
    state.apply_event(UmbrielEvent::Windows(vec![
        Window {
            id: "w-foot-1".into(),
            app_id: "foot".into(),
            title: "  cargo\ttest\nline2  ".into(),
            workspace: "ws-1".into(),
            output: "eDP-1".into(),
            focused: true,
            ..Window::default()
        },
        Window {
            id: "w-foot-2".into(),
            app_id: "FOOT".into(),
            title: "   ".into(),
            workspace: "ws-2".into(),
            output: "eDP-1".into(),
            // Workspace-local focus on inactive workspace must NOT mark globally focused.
            focused: true,
            urgent: true,
            minimized: true,
            ..Window::default()
        },
        Window {
            id: "w-empty-id".into(),
            app_id: "foot".into(),
            title: "Ignored".into(),
            workspace: "ws-1".into(),
            output: "eDP-1".into(),
            ..Window::default()
        },
        Window {
            id: "w-hermes-1".into(),
            app_id: "com.nousresearch.hermes".into(),
            title: "Chat".into(),
            workspace: String::new(),
            scratchpad: "quick".into(),
            output: "eDP-1".into(),
            ..Window::default()
        },
    ]));

    // Manually blank the invalid window's id to verify empty IDs are filtered out.
    let mut windows = state.windows().to_vec();
    windows[2].id = "   ".into();
    state.apply_event(UmbrielEvent::Windows(windows));

    let entries = project_dock(
        &state,
        &DockConfig {
            live_previews: true,
            pinned: vec!["foot".into(), "helium".into(), "missing-app".into()],
            icon_size: 18,
        },
        &index,
    );

    // Pinned Foot has 2 live windows; empty-id window excluded.
    let foot = &entries[0];
    assert_eq!(foot.app_id, "foot");
    assert!(foot.running);
    assert!(foot.focused);
    assert!(foot.has_multiple_windows());
    assert_eq!(foot.window_count(), 2);
    assert_eq!(foot.window_ids, vec!["w-foot-1", "w-foot-2"]);
    assert_eq!(foot.windows.len(), 2);

    assert_eq!(foot.windows[0].id, "w-foot-1");
    assert_eq!(foot.windows[0].title, "cargo test line2");
    assert_eq!(foot.windows[0].workspace_label.as_deref(), Some("1"));
    assert!(foot.windows[0].focused);
    assert!(!foot.windows[0].urgent);
    assert!(!foot.windows[0].minimized);

    assert_eq!(foot.windows[1].id, "w-foot-2");
    assert_eq!(foot.windows[1].title, "Foot");
    assert_eq!(foot.windows[1].workspace_label.as_deref(), Some("code"));
    assert!(!foot.windows[1].focused);
    assert!(foot.windows[1].urgent);
    assert!(foot.windows[1].minimized);

    // Single-window unpinned Hermes uses scratchpad label cleanly.
    let hermes = entries
        .iter()
        .find(|e| e.app_id == "hermes")
        .expect("hermes entry");
    assert!(!hermes.has_multiple_windows());
    assert_eq!(hermes.window_count(), 1);
    assert_eq!(
        hermes.windows[0].workspace_label.as_deref(),
        Some("Scratchpad")
    );
}

#[test]
fn dock_badge_tooltip_and_primary_click_preserve_single_window_and_open_picker_for_multiple() {
    let (_dir, index) = fixture_index();
    let mut state = CompositorState::new();
    state.apply_event(UmbrielEvent::Workspaces(sample_workspaces()));
    state.apply_event(UmbrielEvent::Windows(vec![
        Window {
            id: "w-1".into(),
            app_id: "foot".into(),
            title: "One".into(),
            workspace: "ws-1".into(),
            output: "eDP-1".into(),
            focused: true,
            ..Window::default()
        },
        Window {
            id: "w-2".into(),
            app_id: "foot".into(),
            title: "Two".into(),
            workspace: "ws-2".into(),
            output: "eDP-1".into(),
            ..Window::default()
        },
        Window {
            id: "w-h".into(),
            app_id: "hermes".into(),
            title: "Solo".into(),
            workspace: "ws-1".into(),
            output: "eDP-1".into(),
            ..Window::default()
        },
    ]));

    let entries = project_dock(
        &state,
        &DockConfig {
            live_previews: true,
            pinned: vec!["foot".into(), "helium".into(), "missing-app".into()],
            icon_size: 18,
        },
        &index,
    );

    // Multi-window app -> badge "2", tooltip with count, primary click opens picker.
    let foot = &entries[0];
    assert_eq!(
        dock_window_badge_text(foot.window_count()),
        Some("2".into())
    );
    assert_eq!(dock_entry_tooltip(foot), "Foot (2 windows)");
    assert_eq!(
        resolve_dock_primary_click(foot),
        DockPrimaryClick::OpenWindowPicker {
            app_id: "foot".into(),
        }
    );

    // Stopped pinned app with desktop entry -> no badge, launches directly.
    let helium = &entries[1];
    assert_eq!(dock_window_badge_text(helium.window_count()), None);
    assert_eq!(dock_entry_tooltip(helium), "Helium");
    assert_eq!(
        resolve_dock_primary_click(helium),
        DockPrimaryClick::Launch {
            command: "helium".into(),
        }
    );

    // Stopped pinned app with missing desktop entry -> unavailable.
    let missing = &entries[2];
    assert_eq!(
        dock_entry_tooltip(missing),
        "missing-app (desktop entry missing)"
    );
    assert_eq!(
        resolve_dock_primary_click(missing),
        DockPrimaryClick::Unavailable {
            app_id: "missing-app".into(),
        }
    );

    // Single-window running app -> no badge, focuses directly (preserves single-window behavior).
    let hermes = &entries[3];
    assert_eq!(dock_window_badge_text(hermes.window_count()), None);
    assert_eq!(dock_entry_tooltip(hermes), "Hermes");
    assert_eq!(
        resolve_dock_primary_click(hermes),
        DockPrimaryClick::FocusWindow {
            window_id: "w-h".into(),
        }
    );

    // Compact badge caps cleanly at "9+".
    assert_eq!(dock_window_badge_text(0), None);
    assert_eq!(dock_window_badge_text(1), None);
    assert_eq!(dock_window_badge_text(9), Some("9".into()));
    assert_eq!(dock_window_badge_text(10), Some("9+".into()));
    assert_eq!(dock_window_badge_text(42), Some("9+".into()));
}

#[test]
fn window_picker_model_and_live_reconciliation_handle_closing_windows_and_stale_focus() {
    let (_dir, index) = fixture_index();
    let dock_cfg = DockConfig {
        live_previews: true,
        pinned: vec!["foot".into()],
        icon_size: 18,
    };

    let mut state = CompositorState::new();
    state.apply_event(UmbrielEvent::Workspaces(sample_workspaces()));
    state.apply_event(UmbrielEvent::Windows(vec![
        Window {
            id: "w1".into(),
            app_id: "foot".into(),
            title: "Editor".into(),
            workspace: "ws-1".into(),
            output: "eDP-1".into(),
            focused: true,
            ..Window::default()
        },
        Window {
            id: "w2".into(),
            app_id: "foot".into(),
            title: "Logs".into(),
            workspace: "ws-2".into(),
            output: "eDP-1".into(),
            urgent: true,
            ..Window::default()
        },
        Window {
            id: "w3".into(),
            app_id: "foot".into(),
            title: "Scratch".into(),
            workspace: "ws-2".into(),
            output: "eDP-1".into(),
            minimized: true,
            ..Window::default()
        },
        Window {
            id: "w-unpinned".into(),
            app_id: "hermes".into(),
            title: "Inbox".into(),
            workspace: "ws-1".into(),
            output: "eDP-1".into(),
            ..Window::default()
        },
    ]));

    let entries = project_dock(&state, &dock_cfg, &index);
    let model = build_dock_window_picker_model(&entries[0]).expect("picker model");
    assert_eq!(model.app_id, "foot");
    assert_eq!(model.title, "Foot");
    assert_eq!(model.subtitle, "3 open windows");
    assert_eq!(model.windows.len(), 3);
    assert_eq!(model.windows[0].window_id, "w1");
    assert_eq!(model.windows[0].title, "Editor");
    assert_eq!(model.windows[0].meta.as_deref(), Some("WS 1 · Active"));
    assert_eq!(model.windows[1].meta.as_deref(), Some("WS code · Urgent"));
    assert_eq!(
        model.windows[2].meta.as_deref(),
        Some("WS code · Minimized")
    );

    // Selecting a live window resolves to UmbrielAction::WindowFocus.
    assert_eq!(
        resolve_live_window_focus(&state, "w2"),
        Some(UmbrielAction::WindowFocus {
            window: "w2".into(),
        })
    );

    // Window w2 closes while the picker is open: picker updates in place to [w1, w3].
    state.apply_event(UmbrielEvent::Windows(vec![
        Window {
            id: "w1".into(),
            app_id: "foot".into(),
            title: "Editor".into(),
            workspace: "ws-1".into(),
            output: "eDP-1".into(),
            focused: true,
            ..Window::default()
        },
        Window {
            id: "w3".into(),
            app_id: "foot".into(),
            title: "Scratch".into(),
            workspace: "ws-2".into(),
            output: "eDP-1".into(),
            minimized: true,
            ..Window::default()
        },
    ]));
    let entries_two = project_dock(&state, &dock_cfg, &index);
    match reconcile_open_window_picker("FOOT", &entries_two) {
        DockPickerRefresh::Update(updated) => {
            assert_eq!(updated.subtitle, "2 open windows");
            assert_eq!(updated.windows.len(), 2);
            assert_eq!(updated.windows[0].window_id, "w1");
            assert_eq!(updated.windows[1].window_id, "w3");
        }
        DockPickerRefresh::Close => panic!("picker should remain open with 2 live windows"),
    }

    // Stale click for closed window w2 must be rejected cleanly.
    assert_eq!(resolve_live_window_focus(&state, "w2"), None);
    assert_eq!(resolve_live_window_focus(&state, "   "), None);

    // Unpinned Hermes disappeared -> open context menu for Hermes must close, Foot stays open.
    assert!(reconcile_open_context_menu("foot", &entries_two));
    assert!(!reconcile_open_context_menu("hermes", &entries_two));

    // Only 1 Foot window remains while picker is open -> updates to 1 live window.
    state.apply_event(UmbrielEvent::Windows(vec![Window {
        id: "w3".into(),
        app_id: "foot".into(),
        title: "Scratch (updated)".into(),
        workspace: "ws-1".into(),
        output: "eDP-1".into(),
        focused: true,
        ..Window::default()
    }]));
    let entries_one = project_dock(&state, &dock_cfg, &index);
    match reconcile_open_window_picker("foot", &entries_one) {
        DockPickerRefresh::Update(updated) => {
            assert_eq!(updated.subtitle, "1 open window");
            assert_eq!(updated.windows.len(), 1);
            assert_eq!(updated.windows[0].window_id, "w3");
            assert_eq!(updated.windows[0].title, "Scratch (updated)");
            assert_eq!(updated.windows[0].meta.as_deref(), Some("WS 1 · Active"));
        }
        DockPickerRefresh::Close => panic!("picker should show final remaining window"),
    }

    // Last window closes -> picker closes immediately and build returns None.
    state.apply_event(UmbrielEvent::Windows(vec![]));
    let entries_none = project_dock(&state, &dock_cfg, &index);
    assert!(build_dock_window_picker_model(&entries_none[0]).is_none());
    assert_eq!(
        reconcile_open_window_picker("foot", &entries_none),
        DockPickerRefresh::Close
    );
}

#[test]
fn sanitization_strips_bidi_controls_avoids_false_ellipsis_and_preserves_raw_window_ids() {
    let (_dir, index) = fixture_index();
    let exact_96 = "x".repeat(96);
    let exact_with_trailing_space = format!("{exact_96}   \n\t  ");
    let over_96 = format!("{exact_96}y");
    let bidi_title = "Invoice \u{202e}fdp.exe\u{202c} \u{2066}hidden\u{2069}";
    let bidi_app_id = "custom\u{202e}\napp";

    let mut state = CompositorState::new();
    state.apply_event(UmbrielEvent::Workspaces(sample_workspaces()));
    state.apply_event(UmbrielEvent::Windows(vec![
        Window {
            id: " win-padded-1 ".into(),
            app_id: "foot".into(),
            title: exact_with_trailing_space,
            workspace: "ws-1".into(),
            output: "eDP-1".into(),
            focused: true,
            ..Window::default()
        },
        Window {
            id: "win-2".into(),
            app_id: "foot".into(),
            title: over_96,
            workspace: "ws-1".into(),
            output: "eDP-1".into(),
            ..Window::default()
        },
        Window {
            id: "win-3".into(),
            app_id: bidi_app_id.into(),
            title: bidi_title.into(),
            workspace: "ws-1".into(),
            output: "eDP-1".into(),
            ..Window::default()
        },
    ]));

    let entries = project_dock(
        &state,
        &DockConfig {
            live_previews: true,
            pinned: vec!["foot".into()],
            icon_size: 18,
        },
        &index,
    );

    let foot = &entries[0];
    // Raw window ID is preserved verbatim so it matches globally_focused_window and Umbriel IPC.
    assert_eq!(foot.windows[0].id, " win-padded-1 ");
    assert_eq!(foot.window_ids[0], " win-padded-1 ");
    assert!(foot.windows[0].focused);
    assert_eq!(
        resolve_live_window_focus(&state, " win-padded-1 "),
        Some(UmbrielAction::WindowFocus {
            window: " win-padded-1 ".into(),
        })
    );
    // Trimmed copy does NOT silently match a different raw compositor ID.
    assert_eq!(resolve_live_window_focus(&state, "win-padded-1"), None);

    // Exact 96-char title with trailing whitespace must NOT get a false ellipsis.
    assert_eq!(foot.windows[0].title, exact_96);
    // 97 visible chars DOES truncate with ellipsis.
    assert_eq!(foot.windows[1].title, format!("{exact_96}…"));

    // Bidi overrides and newlines are stripped from both titles and fallback app names.
    let custom = &entries[1];
    assert_eq!(custom.display_name, "custom app");
    assert_eq!(custom.windows[0].title, "Invoice fdp.exe hidden");
}

#[test]
fn autohide_toggle_guard_and_row_reuse_handle_wayland_dismiss_and_title_updates() {
    use rusti_ui::dock::{DockPickerToggleGuard, PICKER_AUTOHIDE_DEBOUNCE, picker_rows_reusable};
    use std::time::{Duration, Instant};

    let t0 = Instant::now();
    let mut guard = DockPickerToggleGuard::default();

    // Autohide dismiss on "foot" suppresses immediate reopen on the same app (toggle close).
    guard.note_autohide_closed("foot", t0);
    assert!(guard.should_suppress_reopen("FOOT", t0 + Duration::from_millis(80)));
    // Suppression is one-shot; the next click opens normally.
    assert!(!guard.should_suppress_reopen("foot", t0 + Duration::from_millis(120)));

    // Clicking a different app is never suppressed.
    guard.note_autohide_closed("foot", t0);
    assert!(!guard.should_suppress_reopen("helium", t0 + Duration::from_millis(50)));

    // After the debounce window expires, clicking the same app reopens normally.
    guard.note_autohide_closed("foot", t0);
    assert!(!guard.should_suppress_reopen(
        "foot",
        t0 + PICKER_AUTOHIDE_DEBOUNCE + Duration::from_millis(1)
    ));

    // Explicit clear prevents suppression after deliberate row selection or close().
    guard.note_autohide_closed("foot", t0);
    guard.clear();
    assert!(!guard.should_suppress_reopen("foot", t0 + Duration::from_millis(10)));

    // picker_rows_reusable allows in-place updates when only titles/focus/meta change,
    // and requests rebuild when windows open, close, or reorder.
    let (_dir, index) = fixture_index();
    let dock_cfg = DockConfig {
        live_previews: true,
        pinned: vec!["foot".into()],
        icon_size: 18,
    };
    let mut state = CompositorState::new();
    state.apply_event(UmbrielEvent::Workspaces(sample_workspaces()));
    state.apply_event(UmbrielEvent::Windows(vec![
        Window {
            id: "w1".into(),
            app_id: "foot".into(),
            title: "Build 10%".into(),
            workspace: "ws-1".into(),
            output: "eDP-1".into(),
            focused: true,
            ..Window::default()
        },
        Window {
            id: "w2".into(),
            app_id: "foot".into(),
            title: "Shell".into(),
            workspace: "ws-1".into(),
            output: "eDP-1".into(),
            ..Window::default()
        },
    ]));
    let m1 =
        build_dock_window_picker_model(&project_dock(&state, &dock_cfg, &index)[0]).expect("m1");

    // Title & focus update with same IDs -> reusable in place.
    state.apply_event(UmbrielEvent::Windows(vec![
        Window {
            id: "w1".into(),
            app_id: "foot".into(),
            title: "Build 99%".into(),
            workspace: "ws-1".into(),
            output: "eDP-1".into(),
            ..Window::default()
        },
        Window {
            id: "w2".into(),
            app_id: "foot".into(),
            title: "Shell".into(),
            workspace: "ws-2".into(),
            output: "eDP-1".into(),
            urgent: true,
            ..Window::default()
        },
    ]));
    let m2 =
        build_dock_window_picker_model(&project_dock(&state, &dock_cfg, &index)[0]).expect("m2");
    assert_ne!(m1, m2);
    assert!(picker_rows_reusable(&m1, &m2));

    // Reorder -> must rebuild.
    state.apply_event(UmbrielEvent::Windows(vec![
        Window {
            id: "w2".into(),
            app_id: "foot".into(),
            title: "Shell".into(),
            workspace: "ws-2".into(),
            output: "eDP-1".into(),
            ..Window::default()
        },
        Window {
            id: "w1".into(),
            app_id: "foot".into(),
            title: "Build 99%".into(),
            workspace: "ws-1".into(),
            output: "eDP-1".into(),
            ..Window::default()
        },
    ]));
    let m3 =
        build_dock_window_picker_model(&project_dock(&state, &dock_cfg, &index)[0]).expect("m3");
    assert!(!picker_rows_reusable(&m2, &m3));
}
