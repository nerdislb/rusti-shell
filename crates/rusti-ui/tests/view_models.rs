use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::{Local, TimeZone};
use rusti_core::config::{BarConfig, ClockConfig, DockConfig, GroupConfig, ModuleId};
use rusti_core::control::OsdAction;
use rusti_services::{
    AudioSink, AudioState, AudioStream, BacklightState, BatteryState, BatteryStatus,
    BluetoothDevice, BluetoothDeviceKind, BluetoothState, InhibitorState, MediaState, NetworkKind,
    NetworkState, PlaybackStatus, PowerProfile, PowerProfilesState, ServiceCommand, ServicesState,
    SessionAction, SystemMetrics, TrayItem, TrayPixmap,
};
use rusti_ui::bar::{
    DockIconCache, ResolvedIcon, SectionEntry, load_dock_texture, resolve_section_entries,
};
use rusti_ui::desktop::{DesktopIndex, FALLBACK_ICON_NAME, IconSpec};
use rusti_ui::model::{
    any_metrics_visible, clock_view_from_config, format_bluetooth_devices_summary,
    format_clock_view, next_minute_delay_secs, primary_headset_battery, project_audio_panel,
    project_dock, project_media_controls, project_power_profiles_panel, project_status_icons,
    project_system_metrics, project_tray_items, project_workspaces, sync_group_expanded_state,
};
use rusti_ui::osd::{OsdPayload, osd_action_to_service_command, project_osd_payload};
use rusti_ui::popup::{
    CalendarDateSync, ConfirmGuard, ConfirmOutcome, SliderSyncGuard, strip_dbusmenu_mnemonic,
};
use rusti_umbriel::{CompositorState, UmbrielEvent, Window, Workspace};
use tempfile::TempDir;

fn make_workspace(id: &str, index: u32, output: &str, focused: bool) -> Workspace {
    Workspace {
        id: id.to_owned(),
        name: index.to_string(),
        index,
        output: output.to_owned(),
        active: focused,
        focused,
        ..Workspace::default()
    }
}

fn make_window(id: &str, app_id: &str, workspace: &str, output: &str, focused: bool) -> Window {
    Window {
        id: id.to_owned(),
        app_id: app_id.to_owned(),
        title: format!("{app_id} window"),
        workspace: workspace.to_owned(),
        output: output.to_owned(),
        focused,
        ..Window::default()
    }
}

#[test]
fn test_next_minute_delay_aligns_to_minute_boundary() {
    // Exact minute boundary: wait full minute + 50ms buffer.
    assert_eq!(
        next_minute_delay_secs(120, 0),
        Duration::from_millis(60_050)
    );
    // Half a second before next minute: wait 500ms + 50ms buffer.
    assert_eq!(next_minute_delay_secs(179, 500), Duration::from_millis(550));
    // 1ms before boundary: wait 1ms + 50ms buffer.
    assert_eq!(next_minute_delay_secs(179, 999), Duration::from_millis(51));
    // Exactly at :00.050: wait exactly 60.000s to next :00.050.
    assert_eq!(
        next_minute_delay_secs(120, 50),
        Duration::from_millis(60_000)
    );
    // Mid-minute: 30s left minus 250ms plus 50ms buffer = 29_800ms.
    assert_eq!(
        next_minute_delay_secs(150, 250),
        Duration::from_millis(29_800)
    );

    // Subsecond values >= 1000ms must carry into seconds cleanly without underflow.
    assert_eq!(
        next_minute_delay_secs(179, 1_500),
        Duration::from_millis(59_550)
    );
    assert_eq!(
        next_minute_delay_secs(178, 2_500),
        Duration::from_millis(59_550)
    );

    // Extreme u64::MAX must never overflow or panic.
    let extreme = next_minute_delay_secs(u64::MAX, 2_500);
    assert!(extreme >= Duration::from_millis(51));
    assert!(extreme <= Duration::from_millis(60_050));
}

#[test]
fn test_format_clock_view_and_clock_view_from_config() {
    let view = format_clock_view(7, 5, "Sunday, 13 December 2026".to_owned());
    assert_eq!(view.hour, "07");
    assert_eq!(view.minute, "05");
    assert_eq!(view.label_vertical, "07\n05");
    assert_eq!(view.tooltip, "Sunday, 13 December 2026");

    let late = format_clock_view(23, 59, "Late".to_owned());
    assert_eq!(late.label_vertical, "23\n59");

    let dt = Local
        .with_ymd_and_hms(2026, 12, 13, 14, 7, 30)
        .single()
        .expect("valid local datetime");

    let default_view = clock_view_from_config(&ClockConfig::default(), dt);
    assert_eq!(default_view.hour, "14");
    assert_eq!(default_view.minute, "07");
    assert_eq!(default_view.label_vertical, "14\n07");
    assert_eq!(default_view.tooltip, "Sunday, 13 December 2026");

    let custom_cfg = ClockConfig {
        format_hour: "%I".to_owned(),
        format_minute: "%M".to_owned(),
        tooltip_format: "%Y-%m-%d".to_owned(),
    };
    let custom_view = clock_view_from_config(&custom_cfg, dt);
    assert_eq!(custom_view.hour, "02");
    assert_eq!(custom_view.minute, "07");
    assert_eq!(custom_view.label_vertical, "02\n07");
    assert_eq!(custom_view.tooltip, "2026-12-13");

    // Invalid strftime specifiers must fall back safely instead of panicking.
    let invalid_cfg = ClockConfig {
        format_hour: "%Q".to_owned(),
        format_minute: "%Q".to_owned(),
        tooltip_format: "%Q".to_owned(),
    };
    let safe_view = clock_view_from_config(&invalid_cfg, dt);
    assert_eq!(safe_view.hour, "14");
    assert_eq!(safe_view.minute, "07");
    assert_eq!(safe_view.label_vertical, "14\n07");
    assert!(!safe_view.tooltip.is_empty());
}

#[test]
fn workspace_preview_is_bounded_and_does_not_replace_the_window_count() {
    let mut state = CompositorState::new();
    state.apply_event(UmbrielEvent::Workspaces(vec![make_workspace(
        "ws", 1, "DP-1", true,
    )]));
    state.apply_event(UmbrielEvent::Windows(
        ["foo", "foo", "bar", "baz", "a", "b", "c", "d"]
            .into_iter()
            .enumerate()
            .map(|(i, app)| make_window(&i.to_string(), app, "ws", "DP-1", false))
            .collect(),
    ));
    let views = project_workspaces(&state, "DP-1");
    assert_eq!(views[0].window_count, 8);
    assert_eq!(views[0].preview_apps.len(), 6);
    assert_eq!(
        views[0]
            .preview_apps
            .iter()
            .filter(|s| s.as_str() == "foo")
            .count(),
        1
    );
}

#[test]
fn remote_duplicate_invalidates_local_workspace_color_without_changing_label() {
    let mut state = CompositorState::new();
    let mut local = make_workspace("a", 1, "eDP-1", true);
    local.named = true;
    local.name = "Docs".into();
    local.urgent = true;
    let mut remote = make_workspace("b", 1, "DP-1", false);
    remote.named = true;
    remote.name = "docs".into();
    state.apply_event(UmbrielEvent::Workspaces(vec![
        local.clone(),
        remote.clone(),
    ]));
    let original = project_workspaces(&state, "eDP-1");
    remote.name = "Docs".into();
    state.apply_event(UmbrielEvent::Workspaces(vec![local.clone(), remote]));
    let conflict = project_workspaces(&state, "eDP-1");
    assert_ne!(
        conflict, original,
        "a conflict must invalidate the bar cache"
    );
    assert!(original[0].unique_name);
    assert!(!conflict[0].unique_name);
    assert!(!project_workspaces(&state, "DP-1")[0].unique_name);
    assert_eq!(conflict[0].label, "Docs");
    assert!(conflict[0].active && conflict[0].urgent);
    state.apply_event(UmbrielEvent::Workspaces(vec![local]));
    assert_eq!(project_workspaces(&state, "eDP-1"), original);
}

#[test]
fn test_project_workspaces_filters_by_output_and_sorts_by_index() {
    let mut state = CompositorState::new();

    let mut ws3 = make_workspace("ws-3", 3, "eDP-1", false);
    ws3.name = "web".to_owned();
    ws3.named = true;
    ws3.occupied = true;
    ws3.window_count = 1;

    let mut ws1 = make_workspace("ws-1", 1, "eDP-1", true);
    ws1.name = String::new(); // Empty name falls back to index label "1".
    ws1.occupied = false;
    ws1.window_count = 0;

    let mut ws2 = make_workspace("ws-2", 2, "eDP-1", false);
    ws2.urgent = true;

    let ws_other = make_workspace("ws-dp-1", 1, "DP-1", false);

    state.apply_event(UmbrielEvent::Workspaces(vec![ws3, ws1, ws_other, ws2]));
    state.apply_event(UmbrielEvent::Windows(vec![
        make_window("w-1", "foot", "ws-1", "eDP-1", true),
        make_window("w-2", "helium", "ws-1", "eDP-1", false),
    ]));

    let views = project_workspaces(&state, "eDP-1");
    assert_eq!(views.len(), 3);

    assert_eq!(views[0].id, "ws-1");
    assert_eq!(views[0].index, 1);
    assert_eq!(views[0].label, "1");
    assert!(views[0].focused);
    assert!(views[0].active);
    assert!(views[0].occupied);
    assert_eq!(views[0].window_count, 2);
    assert_eq!(views[0].preview_apps, ["foot", "helium"]);
    assert!(views[1].preview_apps.is_empty());

    assert_eq!(views[1].id, "ws-2");
    assert_eq!(views[1].index, 2);
    assert_eq!(views[1].label, "2");
    assert!(views[1].urgent);
    assert!(!views[1].occupied);
    assert_eq!(views[1].window_count, 0);

    assert_eq!(views[2].id, "ws-3");
    assert_eq!(views[2].index, 3);
    assert_eq!(views[2].label, "web");
    assert!(views[2].occupied);
    assert_eq!(views[2].window_count, 1);

    assert!(project_workspaces(&state, "HDMI-A-1").is_empty());
}

#[test]
fn test_dock_marks_only_globally_focused_window_active() {
    let mut state = CompositorState::new();
    state.apply_event(UmbrielEvent::Workspaces(vec![
        make_workspace("ws-1", 1, "eDP-1", false),
        make_workspace("ws-2", 2, "eDP-1", true),
    ]));
    // Both windows report workspace-local `window.focused == true`,
    // but only ws-2 has `workspace.focused == true`.
    state.apply_event(UmbrielEvent::Windows(vec![
        make_window("win-foot", "foot", "ws-1", "eDP-1", true),
        make_window("win-zed", "zed", "ws-2", "eDP-1", true),
        make_window("win-alacritty", "alacritty", "ws-1", "eDP-1", false),
    ]));

    let dock_cfg = DockConfig {
        live_previews: true,
        pinned: vec!["foot".to_owned(), "helium".to_owned()],
        icon_size: 18,
    };
    let index = DesktopIndex::default();

    let entries = project_dock(&state, &dock_cfg, &index);
    let ids: Vec<&str> = entries.iter().map(|e| e.app_id.as_str()).collect();
    assert_eq!(ids, vec!["foot", "helium", "alacritty", "zed"]);

    // Pinned & running on unfocused workspace -> NOT globally focused.
    assert!(entries[0].pinned);
    assert!(entries[0].running);
    assert!(!entries[0].focused);
    assert_eq!(entries[0].window_ids, vec!["win-foot".to_owned()]);

    // Pinned & not running.
    assert!(entries[1].pinned);
    assert!(!entries[1].running);
    assert!(!entries[1].focused);
    assert!(entries[1].window_ids.is_empty());

    // Unpinned & running, not focused.
    assert!(!entries[2].pinned);
    assert!(entries[2].running);
    assert!(!entries[2].focused);
    assert_eq!(entries[2].window_ids, vec!["win-alacritty".to_owned()]);

    // Unpinned & running on globally focused workspace -> ONLY focused entry.
    assert!(!entries[3].pinned);
    assert!(entries[3].running);
    assert!(entries[3].focused);
    assert_eq!(entries[3].window_ids, vec!["win-zed".to_owned()]);

    assert_eq!(entries.iter().filter(|e| e.focused).count(), 1);

    // Reversed window snapshot order must still yield identical stable dock order.
    state.apply_event(UmbrielEvent::Windows(vec![
        make_window("win-alacritty", "alacritty", "ws-1", "eDP-1", false),
        make_window("win-zed", "zed", "ws-2", "eDP-1", true),
        make_window("win-foot", "foot", "ws-1", "eDP-1", true),
    ]));
    let entries_reversed = project_dock(&state, &dock_cfg, &index);
    let ids_reversed: Vec<&str> = entries_reversed.iter().map(|e| e.app_id.as_str()).collect();
    assert_eq!(ids_reversed, vec!["foot", "helium", "alacritty", "zed"]);

    // When no workspace is focused, no dock entry may be marked focused even if window.focused is true.
    state.apply_event(UmbrielEvent::Workspaces(vec![
        make_workspace("ws-1", 1, "eDP-1", false),
        make_workspace("ws-2", 2, "eDP-1", false),
    ]));
    let none_focused = project_dock(&state, &dock_cfg, &index);
    assert!(none_focused.iter().all(|e| !e.focused));
}

#[test]
fn test_dock_merges_pinned_and_windows_via_wmclass_and_case_folding() {
    let dir = TempDir::new().expect("create tempdir");
    let icon_path = dir.path().join("hermes.png");
    fs::write(&icon_path, b"png").expect("write fixture icon");

    fs::write(
        dir.path().join("hermes.desktop"),
        format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=Hermes\n\
             StartupWMClass=com.nousresearch.hermes\n\
             Icon={}\n\
             Exec=hermes-client %U\n",
            icon_path.display()
        ),
    )
    .expect("write hermes.desktop");

    let index = DesktopIndex::scan_dirs(&[dir.path().to_path_buf()]);

    let mut state = CompositorState::new();
    state.apply_event(UmbrielEvent::Workspaces(vec![make_workspace(
        "ws-1", 1, "eDP-1", true,
    )]));
    state.apply_event(UmbrielEvent::Windows(vec![
        make_window("win-h1", "com.nousresearch.hermes", "ws-1", "eDP-1", false),
        make_window("win-h2", "com.nousresearch.hermes", "ws-1", "eDP-1", true),
        make_window("win-foot", "foot", "ws-1", "eDP-1", false),
    ]));

    let dock_cfg = DockConfig {
        live_previews: true,
        pinned: vec![
            "hermes.desktop".to_owned(),
            "Foot".to_owned(),
            "HERMES".to_owned(),
        ],
        icon_size: 18,
    };

    let entries = project_dock(&state, &dock_cfg, &index);
    assert_eq!(entries.len(), 2);

    assert_eq!(entries[0].app_id, "hermes");
    assert_eq!(entries[0].display_name, "Hermes");
    assert_eq!(entries[0].icon, IconSpec::File(icon_path));
    assert!(entries[0].pinned);
    assert!(entries[0].running);
    assert!(entries[0].focused);
    assert_eq!(
        entries[0].window_ids,
        vec!["win-h1".to_owned(), "win-h2".to_owned()]
    );
    assert_eq!(entries[0].launch_command.as_deref(), Some("hermes-client"));

    assert_eq!(entries[1].app_id, "Foot");
    assert!(entries[1].pinned);
    assert!(entries[1].running);
    assert!(!entries[1].focused);
    assert_eq!(entries[1].window_ids, vec!["win-foot".to_owned()]);
}

#[test]
fn test_desktop_icon_resolves_wmclass_abs_path_and_fallback() {
    let dir = TempDir::new().expect("create tempdir");
    let icon_file = dir.path().join("fixture.png");
    fs::write(&icon_file, b"fake-png-bytes").expect("create fixture icon file");

    fs::write(
        dir.path().join("hermes.desktop"),
        format!(
            "[Desktop Entry]\n\
             Name=Hermes\n\
             StartupWMClass=com.nousresearch.hermes\n\
             Icon={}\n\
             Exec=hermes %u\n",
            icon_file.display()
        ),
    )
    .expect("write hermes.desktop");

    fs::write(
        dir.path().join("foot.desktop"),
        "[Desktop Entry]\n\
         Name=Foot\n\
         Icon=utilities-terminal\n\
         Exec=foot\n",
    )
    .expect("write foot.desktop");

    fs::write(
        dir.path().join("helium.desktop"),
        "[Desktop Entry]\n\
         Name=Helium\n\
         Icon=helium-browser\n\
         Exec=helium-browser %U\n",
    )
    .expect("write helium.desktop");

    fs::write(
        dir.path().join("broken-icon.desktop"),
        "[Desktop Entry]\n\
         Name=Broken Icon App\n\
         Icon=/nonexistent/rusti/missing-fixture.png\n\
         Exec=broken-app\n",
    )
    .expect("write broken-icon.desktop");

    fs::write(
        dir.path().join("helper.desktop"),
        "[Desktop Entry]\n\
         Name=Internal Helper\n\
         Icon=system-run\n\
         Exec=internal-helper %F\n\
         NoDisplay=true\n",
    )
    .expect("write helper.desktop");

    fs::write(
        dir.path().join("no-icon.desktop"),
        "[Desktop Entry]\n\
         Name=No Icon App\n\
         Icon=\n\
         Exec=no-icon\n",
    )
    .expect("write no-icon.desktop");

    // A NoDisplay=true handler sharing StartupWMClass with a visible entry must not
    // shadow the visible entry during WMClass resolution.
    fs::write(
        dir.path().join("a-hermes-handler.desktop"),
        "[Desktop Entry]\n\
         Name=Hermes URL Handler\n\
         StartupWMClass=com.nousresearch.hermes\n\
         Icon=wrong-handler-icon\n\
         Exec=hermes-handler %u\n\
         NoDisplay=true\n",
    )
    .expect("write a-hermes-handler.desktop");

    fs::write(
        dir.path().join("bookmark.desktop"),
        "[Desktop Entry]\n\
         Type=Link\n\
         Name=Docs Bookmark\n\
         Icon=text-html\n\
         URL=https://example.com\n",
    )
    .expect("write bookmark.desktop");

    let index = DesktopIndex::scan_dirs(&[dir.path().to_path_buf()]);

    // Exact match, `.desktop` suffix stripping, and case-insensitive desktop_id match.
    assert_eq!(
        index.resolve_icon("foot"),
        IconSpec::Named("utilities-terminal".to_owned())
    );
    assert_eq!(
        index.resolve_icon("foot.desktop"),
        IconSpec::Named("utilities-terminal".to_owned())
    );
    assert_eq!(
        index.resolve_icon("FOOT"),
        IconSpec::Named("utilities-terminal".to_owned())
    );

    // StartupWMClass match (exact and case-insensitive) returning IconSpec::File for existing path.
    assert_eq!(
        index.resolve_icon("com.nousresearch.hermes"),
        IconSpec::File(icon_file.clone())
    );
    assert_eq!(
        index.resolve_icon("COM.NOUSRESEARCH.HERMES"),
        IconSpec::File(icon_file)
    );

    // Missing absolute icon path and empty Icon= both fall back to standard symbolic icon.
    assert_eq!(
        index.resolve_icon("broken-icon"),
        IconSpec::Named(FALLBACK_ICON_NAME.to_owned())
    );
    assert_eq!(
        index.resolve_icon("no-icon"),
        IconSpec::Named(FALLBACK_ICON_NAME.to_owned())
    );

    // Non-Application entries (Type=Link) are ignored.
    assert!(index.find_entry("bookmark").is_none());

    // Unknown app_id falls back cleanly.
    assert_eq!(
        index.resolve_icon("unknown-app-id"),
        IconSpec::Named("application-x-executable-symbolic".to_owned())
    );

    // Exec= field-code stripping.
    assert_eq!(
        index.launch_command("helium").as_deref(),
        Some("helium-browser")
    );
    assert_eq!(
        index.launch_command("com.nousresearch.hermes").as_deref(),
        Some("hermes")
    );
    assert_eq!(index.launch_command("unknown-app-id"), None);

    // NoDisplay=true is excluded from visible_entries() while still indexed for running apps.
    let visible_ids: Vec<&str> = index
        .visible_entries()
        .iter()
        .map(|e| e.desktop_id.as_str())
        .collect();
    assert!(!visible_ids.contains(&"helper"));
    assert!(visible_ids.contains(&"foot"));
    assert!(visible_ids.contains(&"hermes"));

    let helper = index
        .find_entry("helper")
        .expect("NoDisplay entry should still be lookup-resolvable");
    assert!(helper.no_display);
    assert_eq!(
        index.resolve_icon("helper"),
        IconSpec::Named("system-run".to_owned())
    );
}

#[test]
fn test_desktop_scan_precedence_hidden_and_action_sections() {
    let user_dir = TempDir::new().expect("create user applications dir");
    let sys_dir = TempDir::new().expect("create system applications dir");

    // User entry overrides system entry and includes a [Desktop Action ...] section
    // whose Name/Icon/Exec must NEVER leak into [Desktop Entry].
    fs::write(
        user_dir.path().join("foot.desktop"),
        "# comment line\n\
         [Desktop Entry]\n\
         Type=Application\n\
         Name=User Foot\n\
         Icon=user-terminal\n\
         Exec=foot --user-flag %U\n\
         \n\
         [Desktop Action new-window]\n\
         Name=Action New Window\n\
         Icon=wrong-action-icon\n\
         Exec=foot --wrong-action\n",
    )
    .expect("write user foot.desktop");

    fs::write(
        sys_dir.path().join("foot.desktop"),
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=System Foot\n\
         Icon=system-terminal\n\
         Exec=foot --system-flag\n",
    )
    .expect("write sys foot.desktop");

    // User Hidden=true must mask the same desktop_id in lower-precedence system dirs.
    fs::write(
        user_dir.path().join("masked.desktop"),
        "[Desktop Entry]\n\
         Name=Masked\n\
         Icon=masked-icon\n\
         Exec=masked\n\
         Hidden=true\n",
    )
    .expect("write user masked.desktop");

    fs::write(
        sys_dir.path().join("masked.desktop"),
        "[Desktop Entry]\n\
         Name=System Masked\n\
         Icon=system-masked-icon\n\
         Exec=masked-sys\n",
    )
    .expect("write sys masked.desktop");

    fs::write(
        sys_dir.path().join("sys-hidden.desktop"),
        "[Desktop Entry]\n\
         Name=Hidden System App\n\
         Icon=hidden-icon\n\
         Exec=hidden-app\n\
         Hidden=true\n",
    )
    .expect("write sys-hidden.desktop");

    let nested_dir = sys_dir.path().join("vendor");
    fs::create_dir_all(&nested_dir).expect("create nested vendor dir");
    fs::write(
        nested_dir.join("tool.desktop"),
        "[Desktop Entry]\n\
         Name=Vendor Tool\n\
         Icon=vendor-tool-icon\n\
         Exec=vendor-tool\n",
    )
    .expect("write nested vendor/tool.desktop");

    let missing_dir = user_dir.path().join("does-not-exist");
    let index = DesktopIndex::scan_dirs(&[
        missing_dir,
        user_dir.path().to_path_buf(),
        sys_dir.path().to_path_buf(),
    ]);

    // Earlier dir wins and [Desktop Action] does not overwrite [Desktop Entry].
    let foot = index.find_entry("foot").expect("foot entry exists");
    assert_eq!(foot.name, "User Foot");
    assert_eq!(
        index.resolve_icon("foot"),
        IconSpec::Named("user-terminal".to_owned())
    );
    assert_eq!(
        index.launch_command("foot").as_deref(),
        Some("foot --user-flag")
    );

    // Hidden=true entries are completely excluded and mask lower-priority duplicates.
    assert!(index.find_entry("masked").is_none());
    assert!(index.find_entry("sys-hidden").is_none());
    assert_eq!(
        index.resolve_icon("masked"),
        IconSpec::Named(FALLBACK_ICON_NAME.to_owned())
    );
    assert_eq!(index.launch_command("masked"), None);

    // Subdirectory desktop file uses XDG `-` separator desktop_id.
    assert_eq!(
        index.resolve_icon("vendor-tool"),
        IconSpec::Named("vendor-tool-icon".to_owned())
    );
}

#[test]
fn test_desktop_launch_command_strips_all_field_codes_and_unescapes_percent() {
    let dir = TempDir::new().expect("create tempdir");

    fs::write(
        dir.path().join("all-codes.desktop"),
        "[Desktop Entry]\n\
         Name=All Codes\n\
         Exec=my-app %f %F %u %U %d %D %n %N %i %c %k %v %m --keep\n",
    )
    .expect("write all-codes.desktop");

    fs::write(
        dir.path().join("quoted.desktop"),
        "[Desktop Entry]\n\
         Name=Quoted\n\
         Exec=\"/opt/My App/run\" \"%U\" --ratio 50%% %u\n",
    )
    .expect("write quoted.desktop");

    fs::write(
        dir.path().join("strftime.desktop"),
        "[Desktop Entry]\n\
         Name=Strftime\n\
         Exec=date +%H:%M\n",
    )
    .expect("write strftime.desktop");

    fs::write(
        dir.path().join("only-codes.desktop"),
        "[Desktop Entry]\n\
         Name=Only Codes\n\
         Exec=   %U   %f   \n",
    )
    .expect("write only-codes.desktop");

    let index = DesktopIndex::scan_dirs(&[dir.path().to_path_buf()]);

    assert_eq!(
        index.launch_command("all-codes").as_deref(),
        Some("my-app --keep")
    );
    assert_eq!(
        index.launch_command("quoted").as_deref(),
        Some("\"/opt/My App/run\" --ratio 50%")
    );
    assert_eq!(
        index.launch_command("strftime").as_deref(),
        Some("date +%H:%M")
    );
    assert_eq!(index.launch_command("only-codes"), None);
}

#[test]
fn test_default_xdg_dirs_precedence() {
    let dirs = DesktopIndex::xdg_dirs_from_env(
        Some("/tmp/xdg-data"),
        Some("/home/tester"),
        Some("/opt/share:/usr/share:/tmp/xdg-data"),
    );
    assert_eq!(
        dirs,
        vec![
            PathBuf::from("/tmp/xdg-data/applications"),
            PathBuf::from("/opt/share/applications"),
            PathBuf::from("/usr/share/applications"),
        ]
    );

    let fallback = DesktopIndex::xdg_dirs_from_env(Some(""), Some("/home/tester"), None);
    assert_eq!(
        fallback,
        vec![
            PathBuf::from("/home/tester/.local/share/applications"),
            PathBuf::from("/usr/local/share/applications"),
            PathBuf::from("/usr/share/applications"),
        ]
    );

    // Live env helper must return at least the standard system applications dir.
    let live = DesktopIndex::default_xdg_dirs();
    assert!(!live.is_empty());
}

#[test]
fn test_reverse_dns_desktop_suffix_app_ids_resolve_and_merge_in_dock() {
    let dir = TempDir::new().expect("create tempdir");
    fs::write(
        dir.path().join("org.telegram.desktop.desktop"),
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Telegram Desktop\n\
         Icon=telegram\n\
         Exec=telegram-desktop -- %u\n\
         StartupWMClass=org.telegram.desktop\n",
    )
    .expect("write org.telegram.desktop.desktop");

    let index = DesktopIndex::scan_dirs(&[dir.path().to_path_buf()]);

    assert_eq!(
        index.resolve_icon("org.telegram.desktop"),
        IconSpec::Named("telegram".to_owned())
    );
    assert_eq!(
        index.resolve_icon("org.telegram.desktop.desktop"),
        IconSpec::Named("telegram".to_owned())
    );
    assert_eq!(
        index.launch_command("org.telegram.desktop").as_deref(),
        Some("telegram-desktop --")
    );
    assert_eq!(
        index
            .launch_command("org.telegram.desktop.desktop")
            .as_deref(),
        Some("telegram-desktop --")
    );

    let mut state = CompositorState::new();
    state.apply_event(UmbrielEvent::Workspaces(vec![make_workspace(
        "ws-1", 1, "eDP-1", true,
    )]));
    state.apply_event(UmbrielEvent::Windows(vec![
        make_window("win-tg", "org.telegram.desktop", "ws-1", "eDP-1", true),
        make_window("win-unknown", "com.example.desktop", "ws-1", "eDP-1", false),
    ]));

    let dock_cfg = DockConfig {
        live_previews: true,
        pinned: vec!["org.telegram.desktop".to_owned()],
        icon_size: 18,
    };

    let entries = project_dock(&state, &dock_cfg, &index);
    assert_eq!(entries.len(), 2);

    assert_eq!(entries[0].app_id, "org.telegram.desktop");
    assert_eq!(entries[0].display_name, "Telegram Desktop");
    assert_eq!(entries[0].icon, IconSpec::Named("telegram".to_owned()));
    assert!(entries[0].pinned);
    assert!(entries[0].running);
    assert!(entries[0].focused);
    assert_eq!(entries[0].window_ids, vec!["win-tg".to_owned()]);
    assert_eq!(
        entries[0].launch_command.as_deref(),
        Some("telegram-desktop --")
    );

    // Unmatched reverse-DNS app IDs ending in `.desktop` must also remain intact.
    assert_eq!(entries[1].app_id, "com.example.desktop");
    assert_eq!(entries[1].display_name, "com.example.desktop");
    assert!(!entries[1].pinned);
    assert!(entries[1].running);
    assert!(!entries[1].focused);
}

#[test]
fn test_dock_icon_cache_handles_missing_theme_names_and_undecodable_files_with_caching() {
    let mut cache: DockIconCache<String> = DockIconCache::new();
    let mut theme_queries = 0usize;
    let mut file_loads = 0usize;

    // Known theme icon resolves directly.
    let present = cache.resolve(
        &IconSpec::Named("utilities-terminal".to_owned()),
        |name| {
            theme_queries += 1;
            name == "utilities-terminal"
        },
        |_path| -> Result<String, &'static str> {
            file_loads += 1;
            Ok("unexpected".to_owned())
        },
    );
    assert_eq!(
        present,
        ResolvedIcon::Named("utilities-terminal".to_owned())
    );
    assert_eq!(theme_queries, 1);
    assert_eq!(file_loads, 0);

    // Absent theme icon falls back to FALLBACK_ICON_NAME.
    let missing = cache.resolve(
        &IconSpec::Named("nonexistent-theme-icon".to_owned()),
        |_| {
            theme_queries += 1;
            false
        },
        |_path| -> Result<String, &'static str> {
            file_loads += 1;
            Ok("unexpected".to_owned())
        },
    );
    assert_eq!(missing, ResolvedIcon::Named(FALLBACK_ICON_NAME.to_owned()));
    assert_eq!(theme_queries, 2);

    // FALLBACK_ICON_NAME itself short-circuits directly without unnecessary theme failure handling.
    let fallback_direct = cache.resolve(
        &IconSpec::Named(FALLBACK_ICON_NAME.to_owned()),
        |_| {
            theme_queries += 1;
            false
        },
        |_path| -> Result<String, &'static str> {
            file_loads += 1;
            Ok("unexpected".to_owned())
        },
    );
    assert_eq!(
        fallback_direct,
        ResolvedIcon::Named(FALLBACK_ICON_NAME.to_owned())
    );
    assert_eq!(theme_queries, 2);

    // Valid file icon decodes once and serves subsequent lookups from cache.
    let valid_path = PathBuf::from("/tmp/valid-icon.png");
    let first_valid = cache.resolve(
        &IconSpec::File(valid_path.clone()),
        |_| false,
        |path| -> Result<String, &'static str> {
            file_loads += 1;
            Ok(format!("tex:{}", path.display()))
        },
    );
    assert_eq!(
        first_valid,
        ResolvedIcon::Texture("tex:/tmp/valid-icon.png".to_owned())
    );
    assert_eq!(file_loads, 1);

    let second_valid = cache.resolve(
        &IconSpec::File(valid_path.clone()),
        |_| false,
        |_path| -> Result<String, &'static str> {
            file_loads += 1;
            Ok("should-not-reload".to_owned())
        },
    );
    assert_eq!(
        second_valid,
        ResolvedIcon::Texture("tex:/tmp/valid-icon.png".to_owned())
    );
    assert_eq!(file_loads, 1);

    // Undecodable image file fails once, caches None, and returns FALLBACK_ICON_NAME on repeats without reloading.
    let bad_path = PathBuf::from("/tmp/not-an-image.png");
    let first_bad = cache.resolve(
        &IconSpec::File(bad_path.clone()),
        |_| false,
        |_path| -> Result<String, &'static str> {
            file_loads += 1;
            Err("invalid image header")
        },
    );
    assert_eq!(
        first_bad,
        ResolvedIcon::Named(FALLBACK_ICON_NAME.to_owned())
    );
    assert_eq!(file_loads, 2);

    let second_bad = cache.resolve(
        &IconSpec::File(bad_path.clone()),
        |_| false,
        |_path| -> Result<String, &'static str> {
            file_loads += 1;
            Ok("should-stay-cached-none".to_owned())
        },
    );
    assert_eq!(
        second_bad,
        ResolvedIcon::Named(FALLBACK_ICON_NAME.to_owned())
    );
    assert_eq!(file_loads, 2);

    // Clearing cache on reload allows replaced icon files to be decoded again.
    cache.clear();
    let recovered = cache.resolve(
        &IconSpec::File(bad_path),
        |_| false,
        |path| -> Result<String, &'static str> {
            file_loads += 1;
            Ok(format!("fixed:{}", path.display()))
        },
    );
    assert_eq!(
        recovered,
        ResolvedIcon::Texture("fixed:/tmp/not-an-image.png".to_owned())
    );
    assert_eq!(file_loads, 3);
}

#[test]
fn test_load_dock_texture_decodes_valid_png_and_falls_back_on_corrupt_file() {
    // 1x1 RGBA PNG generated with valid CRC chunks.
    const VALID_1X1_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xa8,
        0x5a, 0xf4, 0xfd, 0x3f, 0x00, 0x06, 0xc0, 0x03, 0x13, 0xcf, 0xe3, 0x70, 0x2a, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    let dir = TempDir::new().expect("create tempdir");
    let valid_png = dir.path().join("valid.png");
    let corrupt_png = dir.path().join("not-an-image.png");
    fs::write(&valid_png, VALID_1X1_PNG).expect("write valid png");
    fs::write(&corrupt_png, b"definitely not an image").expect("write corrupt png");

    let mut cache = DockIconCache::new();
    let mut decode_calls = 0usize;

    let decoded = cache.resolve(
        &IconSpec::File(valid_png.clone()),
        |_| false,
        |path| {
            decode_calls += 1;
            load_dock_texture(path)
        },
    );
    assert!(
        matches!(decoded, ResolvedIcon::Texture(_)),
        "expected valid PNG to decode into GDK texture, got {decoded:?}"
    );
    assert_eq!(decode_calls, 1);

    let failed = cache.resolve(
        &IconSpec::File(corrupt_png.clone()),
        |_| false,
        |path| {
            decode_calls += 1;
            load_dock_texture(path)
        },
    );
    assert_eq!(failed, ResolvedIcon::Named(FALLBACK_ICON_NAME.to_owned()));
    assert_eq!(decode_calls, 2);

    // Second lookup of the corrupt file hits cached None without invoking GTK decoder again.
    let cached_failed = cache.resolve(
        &IconSpec::File(corrupt_png.clone()),
        |_| false,
        |path| {
            decode_calls += 1;
            load_dock_texture(path)
        },
    );
    assert_eq!(
        cached_failed,
        ResolvedIcon::Named(FALLBACK_ICON_NAME.to_owned())
    );
    assert_eq!(decode_calls, 2);

    // Replacing corrupt file and clearing cache (on reload) decodes the new PNG cleanly.
    fs::write(&corrupt_png, VALID_1X1_PNG).expect("replace corrupt png with valid png");
    cache.clear();
    let refreshed = cache.resolve(
        &IconSpec::File(corrupt_png),
        |_| false,
        |path| {
            decode_calls += 1;
            load_dock_texture(path)
        },
    );
    assert!(matches!(refreshed, ResolvedIcon::Texture(_)));
    assert_eq!(decode_calls, 3);
}

#[test]
fn test_project_status_icons_hides_absent_battery_and_formats_compact_indicators() {
    // Desktop without battery, Bluetooth, or audio backend.
    let desktop = ServicesState::default();
    let desktop_view = project_status_icons(&desktop);
    assert_eq!(desktop_view.battery_icon, None);
    assert_eq!(desktop_view.battery_label, None);
    assert_eq!(desktop_view.battery_tooltip, None);
    assert!(!desktop_view.battery_charging);
    assert!(!desktop_view.battery_warning);
    assert!(!desktop_view.battery_critical);
    assert_eq!(desktop_view.bluetooth_icon, None);
    assert_eq!(desktop_view.bluetooth_tooltip, None);
    assert!(!desktop_view.bluetooth_powered);
    assert!(!desktop_view.bluetooth_connected);
    assert_eq!(desktop_view.audio_icon, "audio-volume-muted-symbolic");
    assert!(desktop_view.audio_muted);
    assert_eq!(desktop_view.audio_volume_percent, None);
    assert_eq!(desktop_view.network_icon, "network-offline-symbolic");
    assert!(!desktop_view.network_connected);
    assert!(!desktop_view.caffeine_active);
    assert!(!desktop_view.lid_awake_active);

    // Laptop with 100% charging battery, muted audio, strong Wi-Fi, active Bluetooth, and inhibitors.
    let laptop = ServicesState {
        audio: Some(AudioState {
            default_sink: "alsa_output.0".to_owned(),
            volume_percent: 75,
            muted: true,
            mic_muted: Some(false),
            sinks: Vec::new(),
            streams: Vec::new(),
        }),
        battery: Some(BatteryState {
            percent: 100,
            status: BatteryStatus::Charging,
            time_to_empty_secs: None,
            time_to_full_secs: None,
            energy_rate_milliwatts: None,
        }),
        network: NetworkState {
            available: true,
            kind: NetworkKind::Wifi,
            wifi_enabled: true,
            ssid: Some("HomeWiFi".to_owned()),
            strength: Some(85),
        },
        bluetooth: Some(BluetoothState {
            powered: true,
            adapter_name: Some("hci0".to_owned()),
            connected_devices: vec![BluetoothDevice {
                name: "Headphones".to_owned(),
                battery_percent: None,
                kind: BluetoothDeviceKind::Headset,
            }],
        }),
        inhibitors: InhibitorState {
            caffeine_profile_only: false,
            caffeine_until: None,
            caffeine: true,
            lid_awake: true,
        },
        ..ServicesState::default()
    };
    let laptop_view = project_status_icons(&laptop);
    assert_eq!(laptop_view.battery_label.as_deref(), Some("100"));
    assert!(
        laptop_view
            .battery_label
            .as_deref()
            .is_some_and(|s| s.len() <= 3)
    );
    assert_eq!(
        laptop_view.battery_icon.as_deref(),
        Some("battery-level-100-charged-symbolic")
    );
    assert!(laptop_view.battery_charging);
    assert!(!laptop_view.battery_warning);
    assert!(!laptop_view.battery_critical);
    assert_eq!(laptop_view.audio_icon, "audio-volume-muted-symbolic");
    assert!(laptop_view.audio_muted);
    assert_eq!(laptop_view.audio_volume_percent, Some(75));
    assert_eq!(
        laptop_view.network_icon,
        "network-wireless-signal-excellent-symbolic"
    );
    assert!(laptop_view.network_connected);
    assert!(laptop_view.network_tooltip.contains("HomeWiFi"));
    assert!(laptop_view.network_tooltip.contains("85%"));
    assert_eq!(
        laptop_view.bluetooth_icon.as_deref(),
        Some("bluetooth-active-symbolic")
    );
    assert!(laptop_view.bluetooth_powered);
    assert!(laptop_view.bluetooth_connected);
    assert!(laptop_view.caffeine_active);
    assert!(laptop_view.lid_awake_active);

    // Volume level buckets when unmuted.
    for (vol, expected_icon) in [
        (0, "audio-volume-muted-symbolic"),
        (20, "audio-volume-low-symbolic"),
        (50, "audio-volume-medium-symbolic"),
        (85, "audio-volume-high-symbolic"),
        (120, "audio-volume-overamplified-symbolic"),
    ] {
        let st = ServicesState {
            audio: Some(AudioState {
                volume_percent: vol,
                muted: false,
                ..AudioState::default()
            }),
            ..ServicesState::default()
        };
        let view = project_status_icons(&st);
        assert_eq!(view.audio_icon, expected_icon, "volume {vol}%");
        assert!(!view.audio_muted);
    }

    // Network kinds and Wi-Fi strength tiers.
    let wifi_cases = [
        (Some(90), "network-wireless-signal-excellent-symbolic"),
        (Some(65), "network-wireless-signal-good-symbolic"),
        (Some(40), "network-wireless-signal-ok-symbolic"),
        (Some(15), "network-wireless-signal-weak-symbolic"),
        (Some(0), "network-wireless-signal-none-symbolic"),
        (None, "network-wireless-symbolic"),
    ];
    for (strength, expected_icon) in wifi_cases {
        let st = ServicesState {
            network: NetworkState {
                available: true,
                kind: NetworkKind::Wifi,
                wifi_enabled: true,
                ssid: Some("Office".to_owned()),
                strength,
            },
            ..ServicesState::default()
        };
        assert_eq!(
            project_status_icons(&st).network_icon,
            expected_icon,
            "wifi strength {strength:?}"
        );
    }

    let wired = ServicesState {
        network: NetworkState {
            available: true,
            kind: NetworkKind::Ethernet,
            wifi_enabled: false,
            ssid: None,
            strength: None,
        },
        ..ServicesState::default()
    };
    let wired_view = project_status_icons(&wired);
    assert_eq!(wired_view.network_icon, "network-wired-symbolic");
    assert!(wired_view.network_connected);

    let wifi_off = ServicesState {
        network: NetworkState {
            available: true,
            kind: NetworkKind::Disconnected,
            wifi_enabled: false,
            ssid: None,
            strength: None,
        },
        ..ServicesState::default()
    };
    assert_eq!(
        project_status_icons(&wifi_off).network_icon,
        "network-wireless-disabled-symbolic"
    );

    // Battery discharging warning/critical thresholds & clamping.
    let bat_warn = ServicesState {
        battery: Some(BatteryState {
            percent: 18,
            status: BatteryStatus::Discharging,
            time_to_empty_secs: Some(3_900),
            time_to_full_secs: None,
            energy_rate_milliwatts: Some(11_450),
        }),
        ..ServicesState::default()
    };
    let warn_view = project_status_icons(&bat_warn);
    assert_eq!(warn_view.battery_label.as_deref(), Some("18"));
    assert_eq!(
        warn_view.battery_icon.as_deref(),
        Some("battery-level-20-symbolic")
    );
    assert!(warn_view.battery_warning);
    assert!(!warn_view.battery_critical);
    assert!(
        warn_view
            .battery_tooltip
            .as_deref()
            .is_some_and(|t| t.contains("1h 5m") && t.contains("11.5 W"))
    );

    let bat_crit = ServicesState {
        battery: Some(BatteryState {
            percent: 7,
            status: BatteryStatus::Discharging,
            time_to_empty_secs: Some(600),
            time_to_full_secs: None,
            energy_rate_milliwatts: None,
        }),
        ..ServicesState::default()
    };
    let crit_view = project_status_icons(&bat_crit);
    assert_eq!(crit_view.battery_label.as_deref(), Some("7"));
    assert_eq!(
        crit_view.battery_icon.as_deref(),
        Some("battery-level-10-symbolic")
    );
    assert!(!crit_view.battery_warning);
    assert!(crit_view.battery_critical);

    let bat_clamped = ServicesState {
        battery: Some(BatteryState {
            percent: 150,
            status: BatteryStatus::Full,
            time_to_empty_secs: None,
            time_to_full_secs: None,
            energy_rate_milliwatts: None,
        }),
        ..ServicesState::default()
    };
    let clamped_view = project_status_icons(&bat_clamped);
    assert_eq!(clamped_view.battery_label.as_deref(), Some("100"));
    assert_eq!(
        clamped_view.battery_icon.as_deref(),
        Some("battery-level-100-charged-symbolic")
    );

    // Charging below 100% (including 96%) uses the 90-charging icon rather than 100-charged.
    let bat_96_charging = ServicesState {
        battery: Some(BatteryState {
            percent: 96,
            status: BatteryStatus::Charging,
            time_to_empty_secs: None,
            time_to_full_secs: Some(300),
            energy_rate_milliwatts: None,
        }),
        ..ServicesState::default()
    };
    let bat_96_view = project_status_icons(&bat_96_charging);
    assert_eq!(bat_96_view.battery_label.as_deref(), Some("96"));
    assert_eq!(
        bat_96_view.battery_icon.as_deref(),
        Some("battery-level-90-charging-symbolic")
    );
    assert!(
        bat_96_view
            .battery_tooltip
            .as_deref()
            .is_some_and(|t| t.contains("5m to full"))
    );

    // Bluetooth off vs on without connected devices.
    let bt_off = ServicesState {
        bluetooth: Some(BluetoothState {
            powered: false,
            adapter_name: Some("hci0".to_owned()),
            connected_devices: Vec::new(),
        }),
        ..ServicesState::default()
    };
    let bt_off_view = project_status_icons(&bt_off);
    assert_eq!(
        bt_off_view.bluetooth_icon.as_deref(),
        Some("bluetooth-disabled-symbolic")
    );
    assert!(!bt_off_view.bluetooth_powered);
    assert!(!bt_off_view.bluetooth_connected);

    let bt_idle = ServicesState {
        bluetooth: Some(BluetoothState {
            powered: true,
            adapter_name: Some("hci0".to_owned()),
            connected_devices: Vec::new(),
        }),
        ..ServicesState::default()
    };
    let bt_idle_view = project_status_icons(&bt_idle);
    assert_eq!(
        bt_idle_view.bluetooth_icon.as_deref(),
        Some("bluetooth-symbolic")
    );
    assert!(bt_idle_view.bluetooth_powered);
    assert!(!bt_idle_view.bluetooth_connected);
    assert_eq!(bt_idle_view.bluetooth_battery_label, None);
    assert!(!bt_idle_view.bluetooth_battery_warning);
    assert!(!bt_idle_view.bluetooth_battery_critical);
}

#[test]
fn test_project_status_icons_headset_charge_distinguishes_unknown_zero_and_peripherals() {
    let make_bt = |powered: bool, connected_devices: Vec<BluetoothDevice>| ServicesState {
        bluetooth: Some(BluetoothState {
            powered,
            adapter_name: Some("hci0".to_owned()),
            connected_devices,
        }),
        ..ServicesState::default()
    };

    // 1. Connected headset without battery support: NO label, NO warning/critical, NO "0%".
    let no_bat = make_bt(
        true,
        vec![BluetoothDevice {
            name: "Studio Headset".to_owned(),
            battery_percent: None,
            kind: BluetoothDeviceKind::Headset,
        }],
    );
    let no_bat_view = project_status_icons(&no_bat);
    assert!(no_bat_view.bluetooth_connected);
    assert_eq!(no_bat_view.bluetooth_battery_label, None);
    assert!(!no_bat_view.bluetooth_battery_warning);
    assert!(!no_bat_view.bluetooth_battery_critical);
    assert_eq!(
        no_bat_view.bluetooth_tooltip.as_deref(),
        Some("Bluetooth: Studio Headset")
    );

    // 2. Connected headset genuinely reporting 0%: explicit "0" label and critical flag.
    let zero_bat = make_bt(
        true,
        vec![BluetoothDevice {
            name: "Studio Headset".to_owned(),
            battery_percent: Some(0),
            kind: BluetoothDeviceKind::Headset,
        }],
    );
    let zero_view = project_status_icons(&zero_bat);
    assert_eq!(zero_view.bluetooth_battery_label.as_deref(), Some("0"));
    assert!(!zero_view.bluetooth_battery_warning);
    assert!(zero_view.bluetooth_battery_critical);
    assert_eq!(
        zero_view.bluetooth_tooltip.as_deref(),
        Some("Bluetooth: Studio Headset (0%)")
    );

    // 3. Low (15%) -> warning, Normal (84%) -> neither warning nor critical.
    let low_view = project_status_icons(&make_bt(
        true,
        vec![BluetoothDevice {
            name: "WH-1000XM5".to_owned(),
            battery_percent: Some(15),
            kind: BluetoothDeviceKind::Headset,
        }],
    ));
    assert_eq!(low_view.bluetooth_battery_label.as_deref(), Some("15"));
    assert!(low_view.bluetooth_battery_warning);
    assert!(!low_view.bluetooth_battery_critical);

    let normal_view = project_status_icons(&make_bt(
        true,
        vec![BluetoothDevice {
            name: "WH-1000XM5".to_owned(),
            battery_percent: Some(84),
            kind: BluetoothDeviceKind::Headset,
        }],
    ));
    assert_eq!(normal_view.bluetooth_battery_label.as_deref(), Some("84"));
    assert!(!normal_view.bluetooth_battery_warning);
    assert!(!normal_view.bluetooth_battery_critical);
    assert_eq!(
        normal_view.bluetooth_tooltip.as_deref(),
        Some("Bluetooth: WH-1000XM5 (84%)")
    );

    // 4. Headset + mouse: headset battery wins for compact badge, both shown in summary.
    let mixed_devices = vec![
        BluetoothDevice {
            name: "WH-1000XM5".to_owned(),
            battery_percent: Some(65),
            kind: BluetoothDeviceKind::Headset,
        },
        BluetoothDevice {
            name: "Old Buds".to_owned(),
            battery_percent: None,
            kind: BluetoothDeviceKind::Headset,
        },
        BluetoothDevice {
            name: "MX Master".to_owned(),
            battery_percent: Some(90),
            kind: BluetoothDeviceKind::Other,
        },
    ];
    assert_eq!(
        primary_headset_battery(&mixed_devices).map(|d| d.name.as_str()),
        Some("WH-1000XM5")
    );
    assert_eq!(
        format_bluetooth_devices_summary(&mixed_devices),
        "WH-1000XM5 (65%), Old Buds, MX Master (90%)"
    );
    // Keep charge before the name so ellipsizing the narrow toggle cannot hide it.
    assert_eq!(
        rusti_ui::model::bluetooth_toggle_label(&mixed_devices),
        "65% · WH-1000XM5"
    );
    assert_eq!(
        rusti_ui::model::bluetooth_toggle_label(&mixed_devices[1..2]),
        "Old Buds"
    );
    let mixed_view = project_status_icons(&make_bt(true, mixed_devices));
    assert_eq!(mixed_view.bluetooth_battery_label.as_deref(), Some("65"));

    // 5. Two headsets with battery: picks the lower (more urgent) charge.
    let dual_headset_view = project_status_icons(&make_bt(
        true,
        vec![
            BluetoothDevice {
                name: "Desk Cans".to_owned(),
                battery_percent: Some(80),
                kind: BluetoothDeviceKind::Headset,
            },
            BluetoothDevice {
                name: "Travel Buds".to_owned(),
                battery_percent: Some(18),
                kind: BluetoothDeviceKind::Headset,
            },
        ],
    ));
    assert_eq!(
        dual_headset_view.bluetooth_battery_label.as_deref(),
        Some("18")
    );
    assert!(dual_headset_view.bluetooth_battery_warning);

    // 6. Mouse ONLY (Other): no headset bar badge, tooltip still formats device battery cleanly.
    let mouse_only_view = project_status_icons(&make_bt(
        true,
        vec![BluetoothDevice {
            name: "MX Master".to_owned(),
            battery_percent: Some(90),
            kind: BluetoothDeviceKind::Other,
        }],
    ));
    assert_eq!(mouse_only_view.bluetooth_battery_label, None);
    assert_eq!(
        mouse_only_view.bluetooth_tooltip.as_deref(),
        Some("Bluetooth: MX Master (90%)")
    );

    // 7. Never present an unidentified peripheral's battery as an unsupported headset's.
    let unknown = BluetoothDevice {
        name: "Other device".to_owned(),
        battery_percent: Some(0),
        kind: BluetoothDeviceKind::Unknown,
    };
    for devices in [
        vec![unknown.clone()],
        vec![
            BluetoothDevice {
                name: "Headphones".to_owned(),
                battery_percent: None,
                kind: BluetoothDeviceKind::Headset,
            },
            unknown,
        ],
    ] {
        let view = project_status_icons(&make_bt(true, devices));
        assert_eq!(view.bluetooth_battery_label, None);
        assert!(!view.bluetooth_battery_critical && !view.bluetooth_battery_warning);
        assert!(
            view.bluetooth_tooltip
                .expect("connected device tooltip")
                .contains("Other device (0%)")
        );
    }

    // A malformed snapshot must never turn an invalid BlueZ value into a full battery.
    let invalid = vec![BluetoothDevice {
        name: "Invalid".to_owned(),
        kind: BluetoothDeviceKind::Headset,
        battery_percent: Some(255),
    }];
    assert_eq!(rusti_ui::model::bluetooth_toggle_label(&invalid), "Invalid");
    assert_eq!(
        project_status_icons(&make_bt(true, invalid)).bluetooth_battery_label,
        None
    );

    // 8. Adapter powered OFF never shows stale headset charge or low-battery styling.
    let off_stale_view = project_status_icons(&make_bt(
        false,
        vec![BluetoothDevice {
            name: "WH-1000XM5".to_owned(),
            battery_percent: Some(5),
            kind: BluetoothDeviceKind::Headset,
        }],
    ));
    assert_eq!(off_stale_view.bluetooth_battery_label, None);
    assert!(!off_stale_view.bluetooth_battery_warning);
    assert!(!off_stale_view.bluetooth_battery_critical);
    assert_eq!(
        off_stale_view.bluetooth_tooltip.as_deref(),
        Some("Bluetooth: off")
    );
}

#[test]
fn test_project_system_metrics_formats_compact_cpu_ram_percentages() {
    let normal = ServicesState {
        metrics: SystemMetrics {
            cpu_percent: 8,
            mem_percent: 64,
            ..Default::default()
        },
        ..ServicesState::default()
    };
    let view = project_system_metrics(&normal);
    assert_eq!(view.cpu_percent, 8);
    assert_eq!(view.mem_percent, 64);
    assert_eq!(view.cpu_label, "08");
    assert_eq!(view.mem_label, "64");
    assert!((2..=3).contains(&view.cpu_label.len()));
    assert!((2..=3).contains(&view.mem_label.len()));
    assert!(view.tooltip.contains("8%"));
    assert!(view.tooltip.contains("64%"));

    let bounds = ServicesState {
        metrics: SystemMetrics {
            cpu_percent: 0,
            mem_percent: 100,
            ..Default::default()
        },
        ..ServicesState::default()
    };
    let bounds_view = project_system_metrics(&bounds);
    assert_eq!(bounds_view.cpu_label, "00");
    assert_eq!(bounds_view.mem_label, "100");

    let overflow = ServicesState {
        metrics: SystemMetrics {
            cpu_percent: 145,
            mem_percent: 255,
            ..Default::default()
        },
        ..ServicesState::default()
    };
    let overflow_view = project_system_metrics(&overflow);
    assert_eq!(overflow_view.cpu_percent, 100);
    assert_eq!(overflow_view.mem_percent, 100);
    assert_eq!(overflow_view.cpu_label, "100");
    assert_eq!(overflow_view.mem_label, "100");
}

#[test]
fn test_collapsible_group_state_tracks_metrics_visibility() {
    let bar_collapsed_group = BarConfig {
        start: vec![ModuleId::Clock, ModuleId::Workspaces],
        center: vec![ModuleId::Dock],
        end: vec![ModuleId::Group("extra".to_owned()), ModuleId::Status],
        groups: vec![GroupConfig {
            id: "extra".to_owned(),
            modules: vec![ModuleId::Tray, ModuleId::System],
            collapsed: true,
        }],
        ..BarConfig::default()
    };

    // Unseeded map falls back to `!group.collapsed` (false).
    let mut expanded: HashMap<String, bool> = HashMap::new();
    assert!(!any_metrics_visible(&bar_collapsed_group, &expanded));

    // Seeding from config keeps collapsed=true -> expanded=false.
    sync_group_expanded_state(&mut expanded, None, &bar_collapsed_group.groups);
    assert_eq!(expanded.get("extra"), Some(&false));
    assert!(!any_metrics_visible(&bar_collapsed_group, &expanded));

    // Expanding the group containing ModuleId::System turns visibility on.
    expanded.insert("extra".to_owned(), true);
    assert!(any_metrics_visible(&bar_collapsed_group, &expanded));

    // Re-syncing after config reload preserves the user's expanded state when `collapsed`
    // did not change, seeds newly added groups, and prunes removed groups.
    let reloaded_groups = vec![
        GroupConfig {
            id: "extra".to_owned(),
            modules: vec![ModuleId::System],
            collapsed: true,
        },
        GroupConfig {
            id: "tools".to_owned(),
            modules: vec![ModuleId::Caffeine],
            collapsed: false,
        },
    ];
    expanded.insert("removed".to_owned(), true);
    sync_group_expanded_state(
        &mut expanded,
        Some(&bar_collapsed_group.groups),
        &reloaded_groups,
    );
    assert_eq!(expanded.get("extra"), Some(&true));
    assert_eq!(expanded.get("tools"), Some(&true));
    assert!(!expanded.contains_key("removed"));

    // Top-level ModuleId::System is always visible even when all groups are collapsed.
    let bar_top_level = BarConfig {
        end: vec![
            ModuleId::Group("extra".to_owned()),
            ModuleId::System,
            ModuleId::Status,
        ],
        groups: vec![GroupConfig {
            id: "extra".to_owned(),
            modules: vec![ModuleId::Tray],
            collapsed: true,
        }],
        ..BarConfig::default()
    };
    let all_collapsed = HashMap::from([("extra".to_owned(), false)]);
    assert!(any_metrics_visible(&bar_top_level, &all_collapsed));

    // Unknown or nested (depth > 1) groups must not count as visible metrics.
    let bar_nested_only = BarConfig {
        end: vec![
            ModuleId::Group("missing".to_owned()),
            ModuleId::Group("outer".to_owned()),
        ],
        groups: vec![
            GroupConfig {
                id: "outer".to_owned(),
                modules: vec![ModuleId::Group("inner".to_owned())],
                collapsed: false,
            },
            GroupConfig {
                id: "inner".to_owned(),
                modules: vec![ModuleId::System],
                collapsed: false,
            },
        ],
        ..BarConfig::default()
    };
    let all_expanded = HashMap::from([("outer".to_owned(), true), ("inner".to_owned(), true)]);
    assert!(!any_metrics_visible(&bar_nested_only, &all_expanded));
}

#[test]
fn test_sync_group_expanded_state_honors_collapsed_config_changes_and_preserves_manual_toggles() {
    let initial_bar = BarConfig {
        end: vec![ModuleId::Group("extra".to_owned()), ModuleId::Status],
        groups: vec![GroupConfig {
            id: "extra".to_owned(),
            modules: vec![ModuleId::Tray, ModuleId::System],
            collapsed: true,
        }],
        ..BarConfig::default()
    };

    // 1. Seeded with `collapsed = true`, then config reloads with `collapsed = false`:
    //    the map entry must reset to `true` and flip `any_metrics_visible` from false -> true.
    let mut expanded = HashMap::new();
    sync_group_expanded_state(&mut expanded, None, &initial_bar.groups);
    assert_eq!(expanded.get("extra"), Some(&false));
    assert!(!any_metrics_visible(&initial_bar, &expanded));

    let expanded_by_config_bar = BarConfig {
        groups: vec![GroupConfig {
            id: "extra".to_owned(),
            modules: vec![ModuleId::Tray, ModuleId::System],
            collapsed: false,
        }],
        ..initial_bar.clone()
    };
    sync_group_expanded_state(
        &mut expanded,
        Some(&initial_bar.groups),
        &expanded_by_config_bar.groups,
    );
    assert_eq!(expanded.get("extra"), Some(&true));
    assert!(any_metrics_visible(&expanded_by_config_bar, &expanded));

    // Reloading back to `collapsed = true` also takes effect immediately.
    sync_group_expanded_state(
        &mut expanded,
        Some(&expanded_by_config_bar.groups),
        &initial_bar.groups,
    );
    assert_eq!(expanded.get("extra"), Some(&false));
    assert!(!any_metrics_visible(&initial_bar, &expanded));

    // 2. User manually expands a `collapsed = true` group, then reloads an unrelated
    //    config change where `collapsed` is still `true`: manual toggle state must survive.
    expanded.insert("extra".to_owned(), true);
    assert!(any_metrics_visible(&initial_bar, &expanded));

    let unrelated_reload_bar = BarConfig {
        width: 40,
        groups: vec![GroupConfig {
            id: "extra".to_owned(),
            modules: vec![ModuleId::Tray, ModuleId::System, ModuleId::Caffeine],
            collapsed: true,
        }],
        ..initial_bar.clone()
    };
    sync_group_expanded_state(
        &mut expanded,
        Some(&initial_bar.groups),
        &unrelated_reload_bar.groups,
    );
    assert_eq!(expanded.get("extra"), Some(&true));
    assert!(any_metrics_visible(&unrelated_reload_bar, &expanded));
}

#[test]
fn test_project_tray_items_preserves_valid_pixmap_sanitizes_invalid_and_keeps_plain_tooltips() {
    let valid_pixmap = TrayPixmap {
        width: 2,
        height: 2,
        rgba: vec![255; 16],
    };
    let corrupt_pixmap = TrayPixmap {
        width: 4,
        height: 4,
        rgba: vec![0; 5],
    };
    let oversized_pixmap = TrayPixmap {
        width: 1024,
        height: 1024,
        rgba: vec![0; 1024 * 1024 * 4],
    };

    let items = vec![
        TrayItem {
            id: " :1.42/StatusNotifierItem ".to_owned(),
            service: ":1.42".to_owned(),
            object_path: "/StatusNotifierItem".to_owned(),
            title: "Nextcloud".to_owned(),
            tooltip: "<b>Nextcloud</b> &amp; synced".to_owned(),
            icon_name: Some("nextcloud".to_owned()),
            icon_theme_path: Some("/usr/share/nextcloud/icons".to_owned()),
            pixmap: Some(valid_pixmap.clone()),
            menu_path: Some("/MenuBar".to_owned()),
            item_is_menu: false,
        },
        TrayItem {
            id: "app-bad-pixmap".to_owned(),
            service: ":1.55".to_owned(),
            object_path: "/Item".to_owned(),
            title: "Broken Pixmap App".to_owned(),
            tooltip: "   ".to_owned(),
            icon_name: Some("network-vpn-symbolic".to_owned()),
            icon_theme_path: Some("   ".to_owned()),
            pixmap: Some(corrupt_pixmap),
            menu_path: Some("  ".to_owned()),
            item_is_menu: true,
        },
        TrayItem {
            id: "app-fallback".to_owned(),
            service: ":1.77".to_owned(),
            object_path: "/Item".to_owned(),
            title: String::new(),
            tooltip: String::new(),
            icon_name: None,
            icon_theme_path: None,
            pixmap: Some(oversized_pixmap),
            menu_path: None,
            item_is_menu: false,
        },
        TrayItem {
            id: "   ".to_owned(),
            service: ":1.99".to_owned(),
            object_path: "/Empty".to_owned(),
            title: "Ignored".to_owned(),
            tooltip: String::new(),
            icon_name: None,
            icon_theme_path: None,
            pixmap: None,
            menu_path: None,
            item_is_menu: false,
        },
    ];

    let views = project_tray_items(&items);
    assert_eq!(views.len(), 3);

    assert_eq!(views[0].id, ":1.42/StatusNotifierItem");
    assert_eq!(views[0].tooltip, "<b>Nextcloud</b> &amp; synced");
    assert_eq!(views[0].pixmap, Some(valid_pixmap));
    assert_eq!(views[0].icon_name, "nextcloud");
    assert_eq!(
        views[0].icon_theme_path.as_deref(),
        Some("/usr/share/nextcloud/icons")
    );
    assert!(views[0].has_menu);
    assert!(!views[0].item_is_menu);

    assert_eq!(views[1].id, "app-bad-pixmap");
    assert_eq!(views[1].tooltip, "Broken Pixmap App");
    assert_eq!(views[1].pixmap, None);
    assert_eq!(views[1].icon_name, "network-vpn-symbolic");
    assert_eq!(views[1].icon_theme_path, None);
    assert!(!views[1].has_menu);
    assert!(views[1].item_is_menu);

    assert_eq!(views[2].id, "app-fallback");
    assert_eq!(views[2].tooltip, "app-fallback");
    assert_eq!(views[2].pixmap, None);
    assert_eq!(views[2].icon_name, FALLBACK_ICON_NAME);
    assert!(!views[2].has_menu);
}

#[test]
fn test_resolve_section_entries_preserves_groups_and_skips_invalid() {
    let groups = vec![
        GroupConfig {
            id: "extra".to_owned(),
            modules: vec![
                ModuleId::Tray,
                ModuleId::Group("extra".to_owned()),
                ModuleId::System,
            ],
            collapsed: true,
        },
        GroupConfig {
            id: "empty".to_owned(),
            modules: vec![ModuleId::Group("extra".to_owned())],
            collapsed: false,
        },
    ];

    let entries = resolve_section_entries(
        &[
            ModuleId::Group("unknown".to_owned()),
            ModuleId::Group("empty".to_owned()),
            ModuleId::Group("extra".to_owned()),
            ModuleId::LidAwake,
            ModuleId::Caffeine,
            ModuleId::Status,
        ],
        &groups,
    );

    assert_eq!(
        entries,
        vec![
            SectionEntry::Group {
                id: "extra".to_owned(),
                collapsed_default: true,
                modules: vec![ModuleId::Tray, ModuleId::System],
            },
            SectionEntry::Leaf(ModuleId::LidAwake),
            SectionEntry::Leaf(ModuleId::Caffeine),
            SectionEntry::Leaf(ModuleId::Status),
        ]
    );
}

#[test]
fn test_project_audio_panel_distinguishes_active_sink_unplugged_outputs_and_non_default_streams() {
    // 1. Unavailable audio backend.
    let unavailable = project_audio_panel(None, 100);
    assert!(!unavailable.available);
    assert!(!unavailable.has_output);
    assert_eq!(unavailable.active_sink_label, "Audio unavailable");
    assert!(unavailable.sinks.is_empty());
    assert!(unavailable.streams.is_empty());

    // 2. Backend present, all outputs unplugged.
    let unplugged = project_audio_panel(Some(&AudioState::default()), 100);
    assert!(unplugged.available);
    assert!(!unplugged.has_output);
    assert_eq!(unplugged.active_sink_label, "No output device");
    assert!(unplugged.sinks.is_empty());

    // 3. Multiple sinks + active Bluetooth headset + per-app streams (including non-default route).
    let audio = AudioState {
        default_sink: "bluez_output.AA_BB.1".to_owned(),
        volume_percent: 60,
        muted: false,
        mic_muted: Some(false),
        sinks: vec![
            AudioSink {
                index: 54,
                name: "alsa_output.pci-0.analog-stereo".to_owned(),
                description: "Built-in Audio Analog Stereo".to_owned(),
                is_default: false,
            },
            AudioSink {
                index: 61,
                name: "bluez_output.AA_BB.1".to_owned(),
                description: "Studio Headset".to_owned(),
                is_default: true,
            },
        ],
        streams: vec![
            AudioStream {
                index: 77,
                app_name: "Firefox".to_owned(),
                media_name: Some("Video".to_owned()),
                sink_index: Some(61),
                volume_percent: 140,
                muted: false,
            },
            AudioStream {
                index: 88,
                app_name: "Spotify".to_owned(),
                media_name: None,
                sink_index: Some(54), // still on speakers, not auto-moved!
                volume_percent: 50,
                muted: true,
            },
        ],
    };

    let view = project_audio_panel(Some(&audio), 120);
    assert!(view.available);
    assert!(view.has_output);
    assert_eq!(view.active_sink_label, "Studio Headset");
    assert_eq!(view.active_sink_icon, "audio-headset-symbolic");
    assert_eq!(view.sinks.len(), 2);
    assert!(!view.sinks[0].is_active);
    assert_eq!(view.sinks[0].icon_name, "audio-speakers-symbolic");
    assert!(view.sinks[1].is_active);
    assert_eq!(view.sinks[1].icon_name, "audio-headset-symbolic");

    assert_eq!(view.streams.len(), 2);
    // Stream on active default sink omits redundant route suffix and clamps volume to 120%.
    assert_eq!(view.streams[0].title, "Firefox");
    assert_eq!(view.streams[0].subtitle.as_deref(), Some("Video"));
    assert_eq!(view.streams[0].volume_percent, 120);
    assert_eq!(view.streams[0].value_text, "120%");
    assert_eq!(
        view.streams[0].mute_icon,
        "audio-volume-overamplified-symbolic"
    );

    // Stream on non-default sink makes its actual output explicit and marks Muted cleanly.
    assert_eq!(view.streams[1].title, "Spotify");
    assert_eq!(
        view.streams[1].subtitle.as_deref(),
        Some("on Built-in Audio Analog Stereo")
    );
    assert!(view.streams[1].muted);
    assert_eq!(view.streams[1].value_text, "Muted");
    assert_eq!(view.streams[1].mute_icon, "audio-volume-muted-symbolic");
}

#[test]
fn test_osd_payload_for_audio_and_brightness_clamps_and_handles_missing_backlight() {
    // Normal audio level at 50% with max 100%.
    let mut state = ServicesState {
        audio: Some(AudioState {
            default_sink: "alsa_output.main".to_owned(),
            volume_percent: 50,
            muted: false,
            mic_muted: Some(false),
            sinks: Vec::new(),
            streams: Vec::new(),
        }),
        backlight: Some(BacklightState {
            device: "intel_backlight".to_owned(),
            raw: 650,
            max: 1000,
            percent: 65,
        }),
        ..ServicesState::default()
    };

    let vol_mid = project_osd_payload(OsdAction::VolumeUp, &state, 100);
    assert_eq!(
        vol_mid,
        OsdPayload {
            icon_name: "audio-volume-medium-symbolic".to_owned(),
            label: "50%".to_owned(),
            fraction: Some(0.5),
            muted: false,
        }
    );

    // Overamplified volume clamps progress fraction to 1.0 against max_volume_percent = 100.
    state.audio.as_mut().expect("audio present").volume_percent = 140;
    let vol_clamped = project_osd_payload(OsdAction::VolumeUp, &state, 100);
    assert_eq!(vol_clamped.icon_name, "audio-volume-overamplified-symbolic");
    assert_eq!(vol_clamped.label, "140%");
    assert_eq!(vol_clamped.fraction, Some(1.0));
    assert!(!vol_clamped.muted);

    // Custom max_volume_percent = 150 scales fraction proportionally.
    state.audio.as_mut().expect("audio present").volume_percent = 75;
    let vol_scaled = project_osd_payload(OsdAction::VolumeDown, &state, 150);
    assert_eq!(vol_scaled.icon_name, "audio-volume-high-symbolic");
    assert_eq!(vol_scaled.label, "75%");
    assert_eq!(vol_scaled.fraction, Some(0.5));
    assert!(!vol_scaled.muted);

    // Muted volume shows muted icon, label, zero fraction, and muted styling.
    state.audio.as_mut().expect("audio present").muted = true;
    let vol_muted = project_osd_payload(OsdAction::VolumeMute, &state, 100);
    assert_eq!(
        vol_muted,
        OsdPayload {
            icon_name: "audio-volume-muted-symbolic".to_owned(),
            label: "Muted".to_owned(),
            fraction: Some(0.0),
            muted: true,
        }
    );

    // Mic mute active vs muted.
    let mic_active = project_osd_payload(OsdAction::MicMute, &state, 100);
    assert_eq!(
        mic_active,
        OsdPayload {
            icon_name: "audio-input-microphone-symbolic".to_owned(),
            label: "Mic unmuted".to_owned(),
            fraction: None,
            muted: false,
        }
    );
    state.audio.as_mut().expect("audio present").mic_muted = Some(true);
    let mic_muted = project_osd_payload(OsdAction::MicMute, &state, 100);
    assert_eq!(
        mic_muted,
        OsdPayload {
            icon_name: "microphone-sensitivity-muted-symbolic".to_owned(),
            label: "Mic muted".to_owned(),
            fraction: None,
            muted: true,
        }
    );

    // A working output does not imply a known or unmuted microphone.
    state.audio.as_mut().expect("audio present").mic_muted = None;
    assert_eq!(
        project_osd_payload(OsdAction::MicMute, &state, 100).label,
        "Audio unavailable"
    );

    // Missing audio backend degrades gracefully without panicking.
    state.audio = None;
    let audio_missing = project_osd_payload(OsdAction::VolumeUp, &state, 100);
    assert_eq!(audio_missing.icon_name, "audio-volume-muted-symbolic");
    assert_eq!(audio_missing.label, "Audio unavailable");
    assert_eq!(audio_missing.fraction, None);
    assert!(audio_missing.muted);

    // Brightness present and clamped above 100%.
    let br_ok = project_osd_payload(OsdAction::BrightnessUp, &state, 100);
    assert_eq!(
        br_ok,
        OsdPayload {
            icon_name: "display-brightness-symbolic".to_owned(),
            label: "65%".to_owned(),
            fraction: Some(0.65),
            muted: false,
        }
    );
    state.backlight.as_mut().expect("backlight present").percent = 140;
    let br_clamped = project_osd_payload(OsdAction::BrightnessDown, &state, 100);
    assert_eq!(br_clamped.label, "100%");
    assert_eq!(br_clamped.fraction, Some(1.0));
    assert!(!br_clamped.muted);

    // Missing backlight hardware returns a graceful message and hides the progress bar.
    state.backlight = None;
    let br_missing = project_osd_payload(OsdAction::BrightnessUp, &state, 100);
    assert_eq!(
        br_missing,
        OsdPayload {
            icon_name: "display-brightness-symbolic".to_owned(),
            label: "No backlight".to_owned(),
            fraction: None,
            muted: true,
        }
    );

    // OSD action -> ServiceCommand mapping clamps step sizes cleanly.
    assert_eq!(
        osd_action_to_service_command(OsdAction::VolumeUp, 5, 10),
        ServiceCommand::AdjustVolume(5)
    );
    assert_eq!(
        osd_action_to_service_command(OsdAction::VolumeDown, 0, 10),
        ServiceCommand::AdjustVolume(-1)
    );
    assert_eq!(
        osd_action_to_service_command(OsdAction::VolumeMute, 5, 10),
        ServiceCommand::ToggleMute
    );
    assert_eq!(
        osd_action_to_service_command(OsdAction::MicMute, 5, 10),
        ServiceCommand::ToggleMicMute
    );
    assert_eq!(
        osd_action_to_service_command(OsdAction::BrightnessUp, 5, 100),
        ServiceCommand::AdjustBrightness(50)
    );
    assert_eq!(
        osd_action_to_service_command(OsdAction::BrightnessDown, 5, 7),
        ServiceCommand::AdjustBrightness(-7)
    );
}

#[test]
fn confirm_guard_ignores_fast_clicks_without_restarting_the_window() {
    for action in [
        SessionAction::Logout,
        SessionAction::Reboot,
        SessionAction::PowerOff,
    ] {
        let mut guard = ConfirmGuard::default();
        let start = Instant::now();
        assert_eq!(guard.click_at(action, start), ConfirmOutcome::Armed);
        for ms in [0, 100, 499] {
            let now = start + Duration::from_millis(ms);
            assert_eq!(guard.click_at(action, now), ConfirmOutcome::Armed);
            assert_eq!(guard.armed_action_at(now), Some(action));
        }
        let threshold = start + Duration::from_millis(500);
        assert_eq!(guard.click_at(action, threshold), ConfirmOutcome::Confirmed);
        assert_eq!(guard.armed_action_at(threshold), None);
    }
}

#[test]
fn confirm_guard_switches_targets_without_carrying_over_elapsed_time() {
    let mut guard = ConfirmGuard::default();
    let start = Instant::now();
    let switched = start + Duration::from_secs(1);
    assert_eq!(
        guard.click_at(SessionAction::Reboot, start),
        ConfirmOutcome::Armed
    );
    assert_eq!(
        guard.click_at(SessionAction::PowerOff, switched),
        ConfirmOutcome::Armed
    );
    let fast = switched + Duration::from_millis(100);
    assert_eq!(
        guard.click_at(SessionAction::PowerOff, fast),
        ConfirmOutcome::Armed
    );
    assert_eq!(
        guard.armed_action_at(switched + Duration::from_millis(4001)),
        None
    );
}

#[test]
fn test_confirm_guard_requires_second_click_within_window_for_reboot_poweroff() {
    assert!(!ConfirmGuard::requires_confirmation(SessionAction::Lock));
    assert!(!ConfirmGuard::requires_confirmation(SessionAction::Suspend));
    assert!(ConfirmGuard::requires_confirmation(SessionAction::Logout));
    assert!(ConfirmGuard::requires_confirmation(SessionAction::Reboot));
    assert!(ConfirmGuard::requires_confirmation(SessionAction::PowerOff));

    let window = Duration::from_secs(4);
    let mut guard = ConfirmGuard::new(window);
    let t0 = Instant::now();

    // Non-destructive actions confirm immediately without arming.
    assert_eq!(
        guard.click_at(SessionAction::Lock, t0),
        ConfirmOutcome::Confirmed
    );
    assert_eq!(
        guard.click_at(SessionAction::Suspend, t0),
        ConfirmOutcome::Confirmed
    );
    assert_eq!(
        guard.click_at(SessionAction::Logout, t0),
        ConfirmOutcome::Armed
    );
    guard.disarm();
    assert_eq!(guard.armed_action_at(t0), None);

    // First click on Reboot arms it.
    assert_eq!(
        guard.click_at(SessionAction::Reboot, t0),
        ConfirmOutcome::Armed
    );
    assert_eq!(guard.armed_action_at(t0), Some(SessionAction::Reboot));

    // After timeout expires, armed state clears and clicking Reboot re-arms instead of confirming.
    let after_expiry = t0 + window + Duration::from_millis(1);
    assert_eq!(guard.armed_action_at(after_expiry), None);
    assert!(guard.prune_expired(after_expiry));
    assert_eq!(
        guard.click_at(SessionAction::Reboot, after_expiry),
        ConfirmOutcome::Armed
    );

    // Second click on Reboot within window confirms and disarms.
    let within_window = after_expiry + Duration::from_secs(2);
    assert_eq!(
        guard.click_at(SessionAction::Reboot, within_window),
        ConfirmOutcome::Confirmed
    );
    assert_eq!(guard.armed_action_at(within_window), None);

    // Switching from armed Reboot to PowerOff arms PowerOff rather than confirming it.
    assert_eq!(
        guard.click_at(SessionAction::Reboot, within_window),
        ConfirmOutcome::Armed
    );
    let switch_at = within_window + Duration::from_millis(500);
    assert_eq!(
        guard.click_at(SessionAction::PowerOff, switch_at),
        ConfirmOutcome::Armed
    );
    assert_eq!(
        guard.armed_action_at(switch_at),
        Some(SessionAction::PowerOff)
    );

    // Second click on PowerOff within window confirms.
    let confirm_poweroff = switch_at + Duration::from_secs(1);
    assert_eq!(
        guard.click_at(SessionAction::PowerOff, confirm_poweroff),
        ConfirmOutcome::Confirmed
    );
    assert_eq!(guard.armed_action_at(confirm_poweroff), None);

    // Explicit disarm cancels armed state cleanly.
    assert_eq!(
        guard.click_at(SessionAction::PowerOff, confirm_poweroff),
        ConfirmOutcome::Armed
    );
    guard.disarm();
    assert_eq!(guard.armed_action_at(confirm_poweroff), None);
}

#[test]
fn test_slider_sync_guard_blocks_programmatic_feedback_and_allows_user_changes() {
    let guard = SliderSyncGuard::new();
    let mut user_events = 0u32;

    assert!(!guard.is_syncing());
    assert!(guard.on_user_change(|| user_events += 1));
    assert_eq!(user_events, 1);

    // Programmatic update (including nested scope) suppresses callback feedback loops.
    guard.run_programmatic(|| {
        assert!(guard.is_syncing());
        assert!(!guard.on_user_change(|| user_events += 10));
        guard.run_programmatic(|| {
            assert!(guard.is_syncing());
            assert!(!guard.on_user_change(|| user_events += 100));
        });
        assert!(guard.is_syncing());
    });

    assert!(!guard.is_syncing());
    assert_eq!(user_events, 1);

    // Guard restores cleanly even after an unwound panic inside programmatic update.
    let guard_for_panic = guard.clone();
    let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        guard_for_panic.run_programmatic(|| {
            panic!("simulated widget update panic");
        });
    }));
    assert!(panic_res.is_err());
    assert!(!guard.is_syncing());
    assert!(guard.on_user_change(|| user_events += 1));
    assert_eq!(user_events, 2);
}

#[test]
fn test_strip_dbusmenu_mnemonic_unescapes_double_and_strips_single_underscores() {
    assert_eq!(strip_dbusmenu_mnemonic("_Quit"), "Quit");
    assert_eq!(strip_dbusmenu_mnemonic("Show _Window"), "Show Window");
    assert_eq!(strip_dbusmenu_mnemonic("foo__bar"), "foo_bar");
    assert_eq!(strip_dbusmenu_mnemonic("__Open _File"), "_Open File");
    assert_eq!(strip_dbusmenu_mnemonic("trailing_"), "trailing");
    assert_eq!(strip_dbusmenu_mnemonic("a___b"), "a_b");
    assert_eq!(strip_dbusmenu_mnemonic("a____b"), "a__b");
    assert_eq!(
        strip_dbusmenu_mnemonic("Plain <b>Label</b> & Text"),
        "Plain <b>Label</b> & Text"
    );
}

#[test]
fn test_calendar_date_sync_preserves_browsed_month_on_same_day_tick_and_resets_on_rollover() {
    let mut sync = CalendarDateSync::new();
    assert_eq!(sync.last_rendered_date(), None);

    // Explicit open / "Today" click records today and resets the calendar selection.
    sync.reset_to_today((2026, 12, 14));
    assert_eq!(sync.last_rendered_date(), Some((2026, 12, 14)));

    // Same-day 60-second clock ticks must NOT snap a user browsing another month back to today.
    assert!(!sync.on_clock_tick((2026, 12, 14)));
    assert!(!sync.on_clock_tick((2026, 12, 14)));
    assert_eq!(sync.last_rendered_date(), Some((2026, 12, 14)));

    // Midnight rollover triggers a calendar reset to the new date.
    assert!(sync.on_clock_tick((2026, 12, 15)));
    assert_eq!(sync.last_rendered_date(), Some((2026, 12, 15)));

    // Subsequent ticks on the new day again leave user browsing undisturbed.
    assert!(!sync.on_clock_tick((2026, 12, 15)));

    // Resume from sleep across a month/year boundary triggers a reset.
    assert!(sync.on_clock_tick((2027, 1, 1)));
    assert_eq!(sync.last_rendered_date(), Some((2027, 1, 1)));

    // A fresh CalendarDateSync without prior reset triggers on the first tick, then settles.
    let mut fresh = CalendarDateSync::new();
    assert!(fresh.on_clock_tick((2026, 12, 14)));
    assert!(!fresh.on_clock_tick((2026, 12, 14)));
}

#[test]
fn test_slider_sync_guard_defers_external_updates_during_drag_and_flushes_latest_on_release() {
    let guard = SliderSyncGuard::new();
    let mut slider_value = 0.0_f64;
    let mut apply_calls = 0_u32;
    let mut feedback_emitted = 0_u32;

    assert!(!guard.is_dragging());
    assert_eq!(guard.pending_value(), None);

    // Outside a drag, external snapshots apply immediately under the programmatic guard.
    let applied = guard.apply_external_value(42.0, |v| {
        assert!(guard.is_syncing());
        slider_value = v;
        apply_calls += 1;
        // Simulated GTK value-changed signal during set_value must be suppressed.
        if guard.on_user_change(|| feedback_emitted += 1) {
            panic!("external slider sync must suppress user-change feedback");
        }
    });
    assert!(applied);
    assert_eq!(slider_value, 42.0);
    assert_eq!(apply_calls, 1);
    assert_eq!(feedback_emitted, 0);

    // Begin user drag: genuine user changes pass through, external snapshots are deferred.
    guard.begin_drag();
    assert!(guard.is_dragging());
    assert!(guard.on_user_change(|| {
        slider_value = 70.0;
        feedback_emitted += 1;
    }));
    assert_eq!(slider_value, 70.0);
    assert_eq!(feedback_emitted, 1);

    for stale_snapshot in [35.0, 50.0, 62.0] {
        let applied_now = guard.apply_external_value(stale_snapshot, |_| {
            panic!("external snapshot must not rubber-band slider while dragging");
        });
        assert!(!applied_now);
    }
    assert_eq!(slider_value, 70.0);
    assert_eq!(guard.pending_value(), Some(62.0));

    // Releasing drag flushes ONLY the latest deferred snapshot under the programmatic guard.
    let flushed = guard.end_drag(|v| {
        assert!(guard.is_syncing());
        slider_value = v;
        apply_calls += 1;
        assert!(!guard.on_user_change(|| feedback_emitted += 10));
    });
    assert_eq!(flushed, Some(62.0));
    assert!(!guard.is_dragging());
    assert_eq!(guard.pending_value(), None);
    assert_eq!(slider_value, 62.0);
    assert_eq!(apply_calls, 2);
    assert_eq!(feedback_emitted, 1);

    // Idempotent second end_drag (e.g. GestureClick::stopped after released) does nothing.
    let flushed_again = guard.end_drag(|_| {
        panic!("idempotent end_drag must not invoke callback when nothing is pending");
    });
    assert_eq!(flushed_again, None);

    // Drag with no incoming external snapshots leaves the user's dragged value untouched.
    guard.begin_drag();
    slider_value = 88.0;
    let no_flush = guard.end_drag(|_| {
        panic!("end_drag without deferred snapshot must not overwrite user value");
    });
    assert_eq!(no_flush, None);
    assert_eq!(slider_value, 88.0);
}

#[test]
fn test_slider_sync_guard_tracks_dragging_css_class_transitions_without_dropping_pending() {
    let guard = SliderSyncGuard::new();
    let mut slider_value = 40.0_f64;
    let mut flushes = Vec::new();

    // Unrelated css-classes notify while idle (false -> false) is a no-op.
    assert_eq!(
        guard.sync_dragging_class(false, |_| panic!("idle false->false must not flush")),
        None
    );
    assert!(!guard.is_dragging());

    // GtkRange adds "dragging" on press (false -> true): enters drag mode.
    assert_eq!(
        guard.sync_dragging_class(true, |_| panic!("drag start must not flush")),
        None
    );
    assert!(guard.is_dragging());

    // Stale async snapshots arrive mid-drag and are deferred.
    assert!(!guard.apply_external_value(30.0, |_| panic!("must defer during drag")));
    assert!(!guard.apply_external_value(55.0, |_| panic!("must defer during drag")));
    assert_eq!(guard.pending_value(), Some(55.0));

    // Unrelated css-classes notify while still dragging (true -> true) must NOT reset pending!
    assert_eq!(
        guard.sync_dragging_class(true, |_| panic!("true->true must not flush")),
        None
    );
    assert!(guard.is_dragging());
    assert_eq!(guard.pending_value(), Some(55.0));

    // GtkRange removes "dragging" on release (true -> false): ends drag and flushes latest value.
    let flushed = guard.sync_dragging_class(false, |v| {
        assert!(guard.is_syncing());
        slider_value = v;
        flushes.push(v);
    });
    assert_eq!(flushed, Some(55.0));
    assert!(!guard.is_dragging());
    assert_eq!(guard.pending_value(), None);
    assert_eq!(slider_value, 55.0);
    assert_eq!(flushes, vec![55.0]);
}

#[test]
fn test_project_power_profiles_panel_hides_absent_and_disables_unsupported_profiles() {
    // Absent power-profiles-daemon hides the section cleanly.
    let absent = project_power_profiles_panel(None);
    assert!(!absent.visible);
    assert_eq!(absent.active, None);
    assert_eq!(absent.degraded_note, None);
    assert!(absent.buttons.is_empty());

    // Empty advertised profile list also hides the section rather than showing dead controls.
    let empty = project_power_profiles_panel(Some(&PowerProfilesState::default()));
    assert!(!empty.visible);
    assert!(empty.buttons.is_empty());

    // Device supporting only power-saver & balanced disables Performance and reflects active state.
    let partial = project_power_profiles_panel(Some(&PowerProfilesState {
        active: Some(PowerProfile::Balanced),
        available: vec![PowerProfile::PowerSaver, PowerProfile::Balanced],
        performance_degraded: None,
    }));
    assert!(partial.visible);
    assert_eq!(partial.active, Some(PowerProfile::Balanced));
    assert_eq!(partial.degraded_note, None);
    assert_eq!(partial.buttons.len(), 3);

    assert_eq!(partial.buttons[0].profile, PowerProfile::PowerSaver);
    assert_eq!(partial.buttons[0].label, "Saver");
    assert!(partial.buttons[0].supported);
    assert!(!partial.buttons[0].active);
    assert!(partial.buttons[0].tooltip.contains("Switch to Power Saver"));

    assert_eq!(partial.buttons[1].profile, PowerProfile::Balanced);
    assert_eq!(partial.buttons[1].label, "Balanced");
    assert!(partial.buttons[1].supported);
    assert!(partial.buttons[1].active);
    assert!(partial.buttons[1].tooltip.contains("active"));

    assert_eq!(partial.buttons[2].profile, PowerProfile::Performance);
    assert_eq!(partial.buttons[2].label, "Perf");
    assert!(!partial.buttons[2].supported);
    assert!(!partial.buttons[2].active);
    assert!(partial.buttons[2].tooltip.contains("unsupported"));

    // External switch to Performance with thermal degradation shows note and active degraded tooltip.
    let degraded = project_power_profiles_panel(Some(&PowerProfilesState {
        active: Some(PowerProfile::Performance),
        available: vec![
            PowerProfile::PowerSaver,
            PowerProfile::Balanced,
            PowerProfile::Performance,
        ],
        performance_degraded: Some("high-operating-temperature".to_owned()),
    }));
    assert!(degraded.visible);
    assert_eq!(degraded.active, Some(PowerProfile::Performance));
    assert_eq!(
        degraded.degraded_note.as_deref(),
        Some("Performance limited: high-operating-temperature")
    );
    assert!(degraded.buttons[2].active);
    assert!(degraded.buttons[2].supported);
    assert!(
        degraded.buttons[2]
            .tooltip
            .contains("active, degraded: high-operating-temperature")
    );

    // Non-active degraded Performance shows "(degraded: ...)" tooltip, and out-of-range active
    // or degraded reason when Performance is unsupported is ignored cleanly.
    let non_active_degraded = project_power_profiles_panel(Some(&PowerProfilesState {
        active: Some(PowerProfile::Balanced),
        available: vec![
            PowerProfile::PowerSaver,
            PowerProfile::Balanced,
            PowerProfile::Performance,
        ],
        performance_degraded: Some("lap-detected".to_owned()),
    }));
    assert_eq!(
        non_active_degraded.degraded_note.as_deref(),
        Some("Performance limited: lap-detected")
    );
    assert!(!non_active_degraded.buttons[2].active);
    assert_eq!(
        non_active_degraded.buttons[2].tooltip,
        "Performance (degraded: lap-detected)"
    );

    let out_of_range = project_power_profiles_panel(Some(&PowerProfilesState {
        active: Some(PowerProfile::Performance),
        available: vec![PowerProfile::PowerSaver, PowerProfile::Balanced],
        performance_degraded: Some("high-operating-temperature".to_owned()),
    }));
    assert!(out_of_range.visible);
    assert_eq!(out_of_range.active, None);
    assert_eq!(out_of_range.degraded_note, None);
    assert!(!out_of_range.buttons[2].supported);
    assert!(!out_of_range.buttons[2].active);
    assert!(out_of_range.buttons[2].tooltip.contains("unsupported"));
}

#[test]
fn test_project_media_controls_enforces_capabilities_and_player_disappearance() {
    // Disappeared / absent player hides the section and disables all controls.
    let absent = project_media_controls(None);
    assert!(!absent.visible);
    assert!(!absent.can_previous);
    assert!(!absent.can_play_pause);
    assert!(!absent.can_next);

    // Player with CanControl == false disables every action even if individual flags are true.
    let locked = project_media_controls(Some(&MediaState {
        art_url: None,
        player_name: "org.mpris.MediaPlayer2.browser".to_owned(),
        title: String::new(),
        artist: String::new(),
        status: PlaybackStatus::Playing,
        can_control: false,
        can_play_pause: true,
        can_go_next: true,
        can_go_previous: true,
    }));
    assert!(locked.visible);
    assert_eq!(locked.title, "browser");
    assert_eq!(locked.artist, None);
    assert_eq!(locked.play_icon, "media-playback-pause-symbolic");
    assert!(!locked.can_previous);
    assert!(!locked.can_play_pause);
    assert!(!locked.can_next);
    assert!(locked.prev_tooltip.contains("unsupported"));
    assert!(locked.play_tooltip.contains("unsupported"));
    assert!(locked.next_tooltip.contains("unsupported"));

    // Partial capabilities: only play/pause supported while paused; previous & next disabled.
    let partial = project_media_controls(Some(&MediaState {
        art_url: None,
        player_name: "org.mpris.MediaPlayer2.mpv".to_owned(),
        title: "Episode 1".to_owned(),
        artist: "Podcast Host".to_owned(),
        status: PlaybackStatus::Paused,
        can_control: true,
        can_play_pause: true,
        can_go_next: false,
        can_go_previous: false,
    }));
    assert!(partial.visible);
    assert_eq!(partial.title, "Episode 1");
    assert_eq!(partial.artist.as_deref(), Some("Podcast Host"));
    assert_eq!(partial.play_icon, "media-playback-start-symbolic");
    assert_eq!(partial.play_tooltip, "Play");
    assert!(partial.can_play_pause);
    assert!(!partial.can_previous);
    assert!(!partial.can_next);
    assert!(partial.prev_tooltip.contains("unsupported"));
    assert!(partial.next_tooltip.contains("unsupported"));

    // Playing stream where CanPause is false disables pause with honest tooltip; Stopped with
    // CanPlay true offers Play with start icon.
    let unpausable_playing = project_media_controls(Some(&MediaState {
        art_url: None,
        player_name: "org.mpris.MediaPlayer2.radio".to_owned(),
        title: "Live Radio".to_owned(),
        artist: String::new(),
        status: PlaybackStatus::Playing,
        can_control: true,
        can_play_pause: false,
        can_go_next: true,
        can_go_previous: false,
    }));
    assert_eq!(
        unpausable_playing.play_icon,
        "media-playback-pause-symbolic"
    );
    assert!(!unpausable_playing.can_play_pause);
    assert_eq!(
        unpausable_playing.play_tooltip,
        "Pause (unsupported by player)"
    );
    assert!(unpausable_playing.can_next);

    let stopped_playable = project_media_controls(Some(&MediaState {
        art_url: None,
        player_name: "org.mpris.MediaPlayer2.vlc".to_owned(),
        title: "Track 1".to_owned(),
        artist: String::new(),
        status: PlaybackStatus::Stopped,
        can_control: true,
        can_play_pause: true,
        can_go_next: true,
        can_go_previous: true,
    }));
    assert_eq!(stopped_playable.play_icon, "media-playback-start-symbolic");
    assert!(stopped_playable.can_play_pause);
    assert_eq!(stopped_playable.play_tooltip, "Play");
    assert!(stopped_playable.can_previous);
    assert!(stopped_playable.can_next);
    assert!(
        !stopped_playable.visible,
        "idle players must not occupy the overview"
    );
    assert!(
        project_media_controls(Some(&MediaState {
            status: PlaybackStatus::Paused,
            ..MediaState::default()
        }))
        .visible,
        "paused playback must remain resumable"
    );
}

#[test]
fn test_docking_profile_and_laptop_controls_honest_estimates_and_charge_limit_gating() {
    use rusti_services::ChargeLimitState;
    use rusti_ui::{DockingProfile, project_docking_profile, project_laptop_controls};
    use rusti_umbriel::Output;

    let mk_out = |name: &str, enabled: bool, powered: bool| Output {
        name: name.to_owned(),
        enabled,
        powered,
        ..Output::default()
    };

    // 1. Docking profile classification across physical, internal, clamshell, virtual, and empty outputs.
    assert_eq!(project_docking_profile(&[]), DockingProfile::Unavailable);
    for virtual_name in [
        "HEADLESS-1",
        "WL-1",
        "X11-1",
        "Wayland-1",
        "Virtual-1",
        "Writeback-1",
    ] {
        assert_eq!(
            project_docking_profile(&[mk_out(virtual_name, true, true)]),
            DockingProfile::Unavailable,
            "virtual output {virtual_name} must not look like a physical display"
        );
    }
    for internal_name in ["eDP-1", "LVDS-1", "DSI-1"] {
        assert_eq!(
            project_docking_profile(&[mk_out(internal_name, true, true)]),
            DockingProfile::Mobile,
            "internal panel {internal_name} alone must classify as Mobile"
        );
    }
    assert_eq!(
        project_docking_profile(&[
            mk_out("eDP-1", true, true),
            mk_out("DP-2", true, true),
            mk_out("Virtual-1", true, true),
        ]),
        DockingProfile::Docked { external_count: 1 }
    );
    assert_eq!(
        project_docking_profile(&[
            mk_out("eDP-1", true, false),
            mk_out("DP-1", true, true),
            mk_out("HDMI-A-1", true, true),
        ]),
        DockingProfile::Clamshell { external_count: 2 }
    );
    assert_eq!(
        project_docking_profile(&[mk_out("DP-1", true, true)]),
        DockingProfile::ExternalOnly { external_count: 1 }
    );

    // 2. Desktop without battery or charge-limit hardware hides section and offers no presets.
    let desktop = project_laptop_controls(&ServicesState::default(), &[mk_out("DP-1", true, true)]);
    assert!(!desktop.visible);
    assert!(desktop.charge_limit_presets.is_empty());

    // 3. Laptop with missing time/power estimates and unsupported charge limits reports honestly.
    let laptop_no_estimates = ServicesState {
        battery: Some(BatteryState {
            percent: 64,
            status: BatteryStatus::Discharging,
            time_to_empty_secs: None,
            time_to_full_secs: None,
            energy_rate_milliwatts: None,
        }),
        charge_limit: None,
        ..ServicesState::default()
    };
    let honest_view = project_laptop_controls(&laptop_no_estimates, &[]);
    assert!(honest_view.visible);
    assert_eq!(
        honest_view.battery_summary.as_deref(),
        Some("64% · Discharging")
    );
    assert_eq!(
        honest_view.time_estimate.as_deref(),
        Some("Time remaining unavailable")
    );
    assert_eq!(
        honest_view.power_draw.as_deref(),
        Some("Power draw unavailable")
    );
    assert_eq!(honest_view.docking_profile, DockingProfile::Unavailable);
    assert_eq!(honest_view.docking_label, "Docking: Profile unavailable");
    assert_eq!(
        honest_view.charge_limit_label,
        "Charge limit: Not supported on this hardware"
    );
    assert!(honest_view.charge_limit_presets.is_empty());

    // 4. Supported read-only charge limit shows current level honestly with ZERO clickable presets.
    let laptop_ro = ServicesState {
        battery: Some(BatteryState {
            percent: 78,
            status: BatteryStatus::Charging,
            time_to_empty_secs: None,
            time_to_full_secs: None,
            energy_rate_milliwatts: Some(24_600),
        }),
        charge_limit: Some(ChargeLimitState {
            device: "BAT0".to_owned(),
            end_threshold_percent: 80,
            start_threshold_percent: Some(75),
            writable: false,
        }),
        ..ServicesState::default()
    };
    let ro_view = project_laptop_controls(
        &laptop_ro,
        &[mk_out("eDP-1", true, true), mk_out("DP-3", true, true)],
    );
    assert_eq!(
        ro_view.time_estimate.as_deref(),
        Some("Time to full unavailable")
    );
    assert_eq!(ro_view.power_draw.as_deref(), Some("Charging at 24.6 W"));
    assert_eq!(
        ro_view.docking_label,
        "Docking: Docked (internal + 1 external)"
    );
    assert_eq!(
        ro_view.charge_limit_label,
        "Charge limit: 80% (start 75%, read-only)"
    );
    assert!(
        ro_view.charge_limit_presets.is_empty(),
        "read-only charge limits must never expose clickable presets"
    );

    // 5. Round-trip sysfs read_charge_limit_state -> project_laptop_controls when start >= end
    //    and when no preset differs from the active limit (ThinkPad start=96, end=100).
    let sysfs = tempfile::TempDir::new().expect("sysfs tempdir");
    let bat_dir = sysfs.path().join("BAT0");
    std::fs::create_dir(&bat_dir).expect("create BAT0");
    std::fs::write(bat_dir.join("type"), "Battery\n").expect("write type");
    let end_path = bat_dir.join("charge_control_end_threshold");
    let start_path = bat_dir.join("charge_control_start_threshold");
    std::fs::write(&end_path, "80\n").expect("write end 80");
    std::fs::write(&start_path, "80\n").expect("write start 80");
    let dev = rusti_services::power::discover_charge_limit_in(sysfs.path()).expect("discover BAT0");
    let state_eq = rusti_services::power::read_charge_limit_state(&dev).expect("read start==end");
    assert_eq!(state_eq.start_threshold_percent, Some(80));
    let rw_eq_view = project_laptop_controls(
        &ServicesState {
            battery: laptop_ro.battery,
            charge_limit: Some(state_eq),
            ..ServicesState::default()
        },
        &[mk_out("eDP-1", true, true)],
    );
    assert_eq!(
        rw_eq_view.charge_limit_label,
        "Charge limit: 80% (start 80%)"
    );
    assert_eq!(rw_eq_view.charge_limit_current, Some(80));
    assert_eq!(
        rw_eq_view.charge_limit_presets,
        vec![100],
        "presets at or below start_threshold_percent must be filtered out while keeping actionable 100%"
    );

    // ThinkPad-style start=96, end=100: only [100] survives filter and already equals current -> hide presets.
    std::fs::write(&end_path, "100\n").expect("write end 100");
    std::fs::write(&start_path, "96\n").expect("write start 96");
    let state_tp = rusti_services::power::read_charge_limit_state(&dev).expect("read thinkpad");
    assert_eq!(state_tp.start_threshold_percent, Some(96));
    let tp_view = project_laptop_controls(
        &ServicesState {
            battery: laptop_ro.battery,
            charge_limit: Some(state_tp),
            ..ServicesState::default()
        },
        &[mk_out("eDP-1", true, true)],
    );
    assert_eq!(tp_view.charge_limit_label, "Charge limit: 100% (start 96%)");
    assert_eq!(tp_view.charge_limit_current, Some(100));
    assert!(
        tp_view.charge_limit_presets.is_empty(),
        "redundant single already-active preset must be hidden"
    );

    // 6. Small positive milliwatt values never format as "0.0 W" (render "<0.1 W").
    for small_mw in [0u32, 20u32, 49u32] {
        let tiny_state = ServicesState {
            battery: Some(BatteryState {
                percent: 50,
                status: BatteryStatus::Discharging,
                time_to_empty_secs: Some(600),
                time_to_full_secs: None,
                energy_rate_milliwatts: Some(small_mw),
            }),
            ..ServicesState::default()
        };
        let tiny_view = project_laptop_controls(&tiny_state, &[]);
        assert_eq!(tiny_view.power_draw.as_deref(), Some("Drawing <0.1 W"));
        let status_view = project_status_icons(&tiny_state);
        assert!(
            status_view
                .battery_tooltip
                .as_deref()
                .is_some_and(|t| t.contains("<0.1 W") && !t.contains("0.0 W")),
            "tooltip must render <0.1 W instead of 0.0 W for {small_mw} mW"
        );
    }

    // 7. All BatteryStatus variants project cleanly without panics or misleading strings.
    let status_cases = [
        (
            BatteryStatus::Charging,
            Some(0),
            Some(3600),
            "1h to full",
            "Charging at 10.0 W",
        ),
        (
            BatteryStatus::Discharging,
            Some(3660),
            None,
            "1h 1m remaining",
            "Drawing 10.0 W",
        ),
        (
            BatteryStatus::Empty,
            None,
            None,
            "Battery empty",
            "Power rate: 10.0 W",
        ),
        (
            BatteryStatus::Full,
            None,
            None,
            "Fully charged",
            "Power rate: 10.0 W",
        ),
        (
            BatteryStatus::PendingCharge,
            None,
            Some(120),
            "2m to full",
            "Power rate: 10.0 W",
        ),
        (
            BatteryStatus::PendingDischarge,
            Some(30),
            None,
            "<1m remaining",
            "Power rate: 10.0 W",
        ),
        (
            BatteryStatus::Unknown,
            None,
            None,
            "Time estimate unavailable",
            "Power rate: 10.0 W",
        ),
    ];
    for (status, tte, ttf, expected_time, expected_power) in status_cases {
        let st = ServicesState {
            battery: Some(BatteryState {
                percent: 55,
                status,
                time_to_empty_secs: tte,
                time_to_full_secs: ttf,
                energy_rate_milliwatts: Some(10_000),
            }),
            ..ServicesState::default()
        };
        let v = project_laptop_controls(&st, &[]);
        assert_eq!(
            v.time_estimate.as_deref(),
            Some(expected_time),
            "{status:?}"
        );
        assert_eq!(v.power_draw.as_deref(), Some(expected_power), "{status:?}");
    }

    // 8. Charge limit present without UPower battery snapshot still shows hardware section cleanly.
    let charge_only = project_laptop_controls(
        &ServicesState {
            battery: None,
            charge_limit: Some(ChargeLimitState {
                device: "BAT0".to_owned(),
                end_threshold_percent: 80,
                start_threshold_percent: None,
                writable: true,
            }),
            ..ServicesState::default()
        },
        &[mk_out("LVDS-1", true, true)],
    );
    assert!(charge_only.visible);
    assert_eq!(charge_only.battery_summary, None);
    assert_eq!(charge_only.time_estimate, None);
    assert_eq!(charge_only.power_draw, None);
    assert_eq!(charge_only.docking_profile, DockingProfile::Mobile);
    assert_eq!(charge_only.charge_limit_label, "Charge limit: 80%");
    assert_eq!(charge_only.charge_limit_presets, vec![80, 100]);
}

#[test]
fn laptop_filters_stale_upower_estimates_in_both_views() {
    use rusti_services::power::project_upower_battery_with_rate;
    use rusti_ui::project_laptop_controls;

    // A docked laptop reported 283 days at 11.4 mW while already full.
    let stale = 283 * 86_400;
    for (state, estimate) in [
        (4, "Fully charged"),
        (2, "Time remaining unavailable"),
        (1, "Time to full unavailable"),
    ] {
        let services = ServicesState {
            battery: project_upower_battery_with_rate(
                true,
                100.0,
                state,
                stale,
                stale,
                Some(0.0114),
            ),
            ..ServicesState::default()
        };
        let view = project_laptop_controls(&services, &[]);
        assert_eq!(view.power_draw.as_deref(), Some("Power draw unavailable"));
        assert_eq!(view.time_estimate.as_deref(), Some(estimate));
        let tooltip = project_status_icons(&services)
            .battery_tooltip
            .expect("battery");
        assert!(
            !tooltip.contains(" left") && !tooltip.contains(" to full") && !tooltip.contains(" W")
        );
    }
}
