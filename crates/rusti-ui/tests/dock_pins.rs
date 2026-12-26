use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use rusti_core::config::DockConfig;
use rusti_ui::desktop::DesktopIndex;
use rusti_ui::dock::{
    DRAG_THRESHOLD_PX, DockAction, DockInteractionGuard, DockPinStore, DropIndicator, SlotSpan,
    build_dock_menu_model, compute_drop_target,
};
use rusti_ui::model::project_dock;
use rusti_umbriel::{CompositorState, UmbrielEvent, Window, Workspace};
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
    write_desktop_entry(&dir, "zed", "Zed", "zed %F", None);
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

#[test]
fn dock_pins_persist_chosen_order_and_pin_unpin_across_restart() {
    let (_desktop_dir, index) = fixture_index();
    let state_dir = TempDir::new().expect("create state tempdir");
    let state_path = state_dir.path().join("rusti").join("dock-pins.json");
    let config_pinned = vec!["foot".to_owned(), "helium".to_owned()];

    let mut store = DockPinStore::load(state_path.clone(), &config_pinned, &index);
    assert_eq!(store.pinned(), &["foot", "helium"]);
    assert!(!store.has_override());

    assert!(store.pin("zed", &index).expect("pin zed"));
    assert_eq!(store.pinned(), &["foot", "helium", "zed"]);
    assert!(store.has_override());
    // Idempotent duplicate pin.
    assert!(!store.pin("zed", &index).expect("duplicate pin is no-op"));

    // Drag zed to top.
    assert!(store.move_pinned("zed", 0, &index).expect("move zed to 0"));
    assert_eq!(store.pinned(), &["zed", "foot", "helium"]);

    // Shift foot down by one via context menu.
    assert!(
        store
            .shift_pinned("foot", 1, &index)
            .expect("shift foot down")
    );
    assert_eq!(store.pinned(), &["zed", "helium", "foot"]);
    // Shifting past end is a no-op.
    assert!(
        !store
            .shift_pinned("foot", 1, &index)
            .expect("edge shift no-op")
    );

    // Unpin helium.
    assert!(store.unpin("helium", &index).expect("unpin helium"));
    assert_eq!(store.pinned(), &["zed", "foot"]);

    // State file must be private (0600).
    let meta = fs::symlink_metadata(&state_path).expect("state file metadata");
    assert!(meta.is_file());
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);

    // Restart with same config.toml keeps the user's chosen pins and order.
    let reloaded = DockPinStore::load(state_path, &config_pinned, &index);
    assert_eq!(reloaded.pinned(), &["zed", "foot"]);
    assert!(reloaded.has_override());
}

#[test]
fn dock_pins_preserve_empty_list_across_restart_and_reset_restores_config() {
    let (_desktop_dir, index) = fixture_index();
    let state_dir = TempDir::new().expect("create state tempdir");
    let state_path = state_dir.path().join("rusti").join("dock-pins.json");
    let config_pinned = vec!["foot".to_owned()];

    let mut store = DockPinStore::load(state_path.clone(), &config_pinned, &index);
    assert!(store.unpin("foot", &index).expect("unpin only app"));
    assert!(store.pinned().is_empty());
    assert!(store.has_override());

    // Restart must preserve the intentionally empty pinned list.
    let mut reloaded = DockPinStore::load(state_path.clone(), &config_pinned, &index);
    assert!(reloaded.pinned().is_empty());
    assert!(reloaded.has_override());

    // Explicit reset restores config.toml pins and clears state file.
    assert!(reloaded.reset(&index).expect("reset pins"));
    assert_eq!(reloaded.pinned(), &["foot"]);
    assert!(!reloaded.has_override());
    assert!(!state_path.exists());
}

#[test]
fn dock_pins_sync_config_preserves_override_until_config_pins_change() {
    let (_desktop_dir, index) = fixture_index();
    let state_dir = TempDir::new().expect("create state tempdir");
    let state_path = state_dir.path().join("rusti").join("dock-pins.json");
    let initial_cfg = vec!["foot".to_owned(), "helium".to_owned()];

    let mut store = DockPinStore::load(state_path.clone(), &initial_cfg, &index);
    assert!(store.move_pinned("helium", 0, &index).expect("reorder"));
    assert_eq!(store.pinned(), &["helium", "foot"]);

    // Unrelated config reload (same dock.pinned) keeps user's dock order.
    assert!(!store.sync_config(&initial_cfg, &index));
    assert_eq!(store.pinned(), &["helium", "foot"]);
    assert!(store.has_override());

    // Editing [dock].pinned in config.toml supersedes the old override.
    let edited_cfg = vec!["foot".to_owned(), "zed".to_owned()];
    assert!(store.sync_config(&edited_cfg, &index));
    assert_eq!(store.pinned(), &["foot", "zed"]);
    assert!(!store.has_override());
    assert!(!state_path.exists());
}

#[test]
fn dock_pins_handle_missing_desktop_entries_and_wmclass_aliases() {
    let (_desktop_dir, index) = fixture_index();
    let state_dir = TempDir::new().expect("create state tempdir");
    let state_path = state_dir.path().join("rusti").join("dock-pins.json");
    let config_pinned = vec![
        "foot".to_owned(),
        "removed-app".to_owned(),
        "com.nousresearch.hermes".to_owned(),
    ];

    // Check DockEntry projection marks missing desktop entries honestly.
    let mut compositor = CompositorState::new();
    compositor.apply_event(UmbrielEvent::Workspaces(vec![Workspace {
        id: "ws-1".into(),
        index: 1,
        output: "eDP-1".into(),
        active: true,
        focused: true,
        ..Workspace::default()
    }]));
    compositor.apply_event(UmbrielEvent::Windows(vec![Window {
        id: "win-1".into(),
        app_id: "unregistered-bin".into(),
        title: "Custom".into(),
        workspace: "ws-1".into(),
        output: "eDP-1".into(),
        focused: true,
        ..Window::default()
    }]));

    let mut store = DockPinStore::load(state_path.clone(), &config_pinned, &index);
    let entries = project_dock(
        &compositor,
        &DockConfig {
            live_previews: true,
            pinned: store.pinned().to_vec(),
            icon_size: 18,
        },
        &index,
    );
    assert_eq!(entries.len(), 4);
    assert!(entries[0].has_desktop_entry); // foot
    assert!(!entries[1].has_desktop_entry); // removed-app (pinned, missing desktop)
    assert!(entries[2].has_desktop_entry); // hermes (resolved from StartupWMClass)
    assert!(!entries[3].has_desktop_entry); // unregistered-bin (running, missing desktop)

    // Pinning an app with no desktop entry is rejected without mutating state.
    assert!(store.pin("unregistered-bin", &index).is_err());
    assert_eq!(store.pinned().len(), 3);

    // Reordering a pinned app whose desktop entry is missing succeeds and persists.
    assert!(
        store
            .move_pinned("removed-app", 0, &index)
            .expect("move missing app")
    );
    assert_eq!(store.pinned()[0], "removed-app");

    // Unpinning via canonical desktop_id removes a StartupWMClass-configured pin.
    assert!(store.unpin("hermes", &index).expect("unpin hermes alias"));
    // Unpinning a missing desktop entry succeeds cleanly.
    assert!(
        store
            .unpin("removed-app", &index)
            .expect("unpin missing app")
    );
    assert_eq!(store.pinned(), &["foot"]);

    let reloaded = DockPinStore::load(state_path, &config_pinned, &index);
    assert_eq!(reloaded.pinned(), &["foot"]);
}

#[test]
fn dock_pins_reject_symlinks_malformed_json_and_oversized_files() {
    let (_desktop_dir, index) = fixture_index();
    let dir = TempDir::new().expect("create tempdir");
    let config_pinned = vec!["foot".to_owned(), "helium".to_owned()];

    // Symlink target must never be read or overwritten.
    let target = dir.path().join("outside.json");
    fs::write(
        &target,
        b"{\"version\":1,\"config_pinned\":[\"foot\",\"helium\"],\"pinned\":[\"zed\"]}",
    )
    .expect("write outside");
    let linked = dir.path().join("dock-pins.json");
    symlink(&target, &linked).expect("create symlink");

    let mut store = DockPinStore::load(linked.clone(), &config_pinned, &index);
    assert_eq!(store.pinned(), &["foot", "helium"]);
    assert!(!store.has_override());
    assert!(store.pin("zed", &index).is_err());
    assert_eq!(store.pinned(), &["foot", "helium"]);
    assert!(
        fs::read_to_string(&target)
            .expect("read target")
            .contains("\"zed\"")
    );

    // Malformed JSON falls back safely to config.
    let bad = dir.path().join("bad.json");
    fs::write(&bad, b"{not json").expect("write bad json");
    let fallback = DockPinStore::load(bad, &config_pinned, &index);
    assert_eq!(fallback.pinned(), &["foot", "helium"]);
    assert!(!fallback.has_override());

    // Wrong schema version falls back safely.
    let wrong_ver = dir.path().join("ver.json");
    fs::write(
        &wrong_ver,
        b"{\"version\":99,\"config_pinned\":[\"foot\",\"helium\"],\"pinned\":[\"zed\"]}",
    )
    .expect("write wrong version");
    let fallback_ver = DockPinStore::load(wrong_ver, &config_pinned, &index);
    assert_eq!(fallback_ver.pinned(), &["foot", "helium"]);

    // Oversized file (> 64 KiB) falls back safely.
    let big = dir.path().join("big.json");
    fs::write(&big, vec![b' '; 70 * 1024]).expect("write big file");
    let fallback_big = DockPinStore::load(big, &config_pinned, &index);
    assert_eq!(fallback_big.pinned(), &["foot", "helium"]);
}

#[test]
fn dock_menu_model_covers_pinned_unpinned_missing_desktop_and_reorder_bounds() {
    let (_desktop_dir, index) = fixture_index();
    let mut compositor = CompositorState::new();
    compositor.apply_event(UmbrielEvent::Workspaces(vec![Workspace {
        id: "ws-1".into(),
        index: 1,
        output: "eDP-1".into(),
        active: true,
        focused: true,
        ..Workspace::default()
    }]));
    compositor.apply_event(UmbrielEvent::Windows(vec![
        Window {
            id: "w1".into(),
            app_id: "zed".into(),
            title: "Zed".into(),
            workspace: "ws-1".into(),
            output: "eDP-1".into(),
            focused: false,
            ..Window::default()
        },
        Window {
            id: "w2".into(),
            app_id: "orphan-app".into(),
            title: "Orphan".into(),
            workspace: "ws-1".into(),
            output: "eDP-1".into(),
            focused: true,
            ..Window::default()
        },
    ]));

    let entries = project_dock(
        &compositor,
        &DockConfig {
            live_previews: true,
            pinned: vec!["foot".into(), "missing-pin".into(), "helium".into()],
            icon_size: 18,
        },
        &index,
    );

    // First pinned item (0 of 3): Move up disabled, Move down enabled, Unpin enabled.
    let first = build_dock_menu_model(&entries[0], Some((0, 3)), false);
    assert_eq!(first.title, "Foot");
    assert!(first.subtitle.is_none());
    assert_eq!(first.primary_items.len(), 2);
    assert!(!first.primary_items[0].enabled);
    assert_eq!(
        first.primary_items[0].action,
        DockAction::ShiftPinned {
            app_id: "foot".into(),
            delta: -1
        }
    );
    assert!(first.primary_items[1].enabled);
    assert!(first.pin_item.enabled);
    assert_eq!(
        first.pin_item.action,
        DockAction::Unpin {
            app_id: "foot".into()
        }
    );
    assert!(first.reset_item.is_none());

    // Middle pinned item with missing desktop entry (1 of 3): subtitle shown, both moves & unpin enabled.
    let missing_pin = build_dock_menu_model(&entries[1], Some((1, 3)), true);
    assert!(missing_pin.subtitle.is_some());
    assert!(missing_pin.primary_items[0].enabled);
    assert!(missing_pin.primary_items[1].enabled);
    assert!(missing_pin.pin_item.enabled);
    assert_eq!(
        missing_pin.pin_item.action,
        DockAction::Unpin {
            app_id: "missing-pin".into()
        }
    );
    assert!(matches!(
        missing_pin.reset_item.as_ref().map(|i| &i.action),
        Some(DockAction::ResetPinned)
    ));

    // Last pinned item (2 of 3): Move up enabled, Move down disabled.
    let last = build_dock_menu_model(&entries[2], Some((2, 3)), false);
    assert!(last.primary_items[0].enabled);
    assert!(!last.primary_items[1].enabled);

    // Single pinned item (0 of 1): no Move up/down clutter.
    let single = build_dock_menu_model(&entries[0], Some((0, 1)), false);
    assert!(single.primary_items.is_empty());
    assert!(single.pin_item.enabled);

    // Unpinned running app WITH desktop entry (zed): Pin enabled.
    let zed = entries
        .iter()
        .find(|e| e.app_id == "zed")
        .expect("zed entry");
    let zed_menu = build_dock_menu_model(zed, None, false);
    assert!(zed_menu.subtitle.is_none());
    assert!(zed_menu.primary_items.is_empty());
    assert!(zed_menu.pin_item.enabled);
    assert_eq!(
        zed_menu.pin_item.action,
        DockAction::Pin {
            app_id: "zed".into()
        }
    );

    // Unpinned running app WITHOUT desktop entry (orphan-app): Pin disabled + explanation.
    let orphan = entries
        .iter()
        .find(|e| e.app_id == "orphan-app")
        .expect("orphan entry");
    let orphan_menu = build_dock_menu_model(orphan, None, false);
    assert!(orphan_menu.subtitle.is_some());
    assert!(!orphan_menu.pin_item.enabled);
    assert!(orphan_menu.pin_item.tooltip.is_some());
}

#[test]
fn drag_drop_target_and_interaction_guard_prevent_accidental_launches() {
    let slots = [
        SlotSpan {
            top: 0.0,
            bottom: 30.0,
        },
        SlotSpan {
            top: 32.0,
            bottom: 62.0,
        },
        SlotSpan {
            top: 64.0,
            bottom: 94.0,
        },
    ];

    // Dragging slot 0 downward.
    assert_eq!(compute_drop_target(0, 14.0, &slots), Some((0, None)));
    assert_eq!(
        compute_drop_target(0, 46.0, &slots),
        Some((1, Some(DropIndicator::After(1))))
    );
    assert_eq!(
        compute_drop_target(0, 120.0, &slots),
        Some((2, Some(DropIndicator::After(2))))
    );

    // Dragging slot 2 upward.
    assert_eq!(compute_drop_target(2, 80.0, &slots), Some((2, None)));
    assert_eq!(
        compute_drop_target(2, 48.0, &slots),
        Some((1, Some(DropIndicator::Before(1))))
    );
    assert_eq!(
        compute_drop_target(2, -10.0, &slots),
        Some((0, Some(DropIndicator::Before(0))))
    );

    // Invalid inputs degrade safely.
    assert_eq!(compute_drop_target(0, 15.0, &slots[..1]), None);
    assert_eq!(compute_drop_target(5, 15.0, &slots), None);
    assert_eq!(compute_drop_target(0, f64::NAN, &slots), None);
    const { assert!(DRAG_THRESHOLD_PX >= 4.0) };

    // Interaction guard: normal click allowed.
    let mut guard = DockInteractionGuard::default();
    assert!(guard.allow_launch_click());

    // Dragging (even if dropped back on the same slot) suppresses click on release.
    guard.begin_drag();
    assert!(!guard.allow_launch_click()); // mid-drag click blocked
    guard.end_drag();
    assert!(!guard.allow_launch_click()); // post-drag click suppressed once
    assert!(guard.allow_launch_click()); // subsequent fresh click allowed

    // Cancelled drag also suppresses release click.
    guard.begin_drag();
    guard.cancel_drag();
    assert!(!guard.allow_launch_click());
    assert!(guard.allow_launch_click());

    // Opening context menu suppresses launch click.
    guard.note_context_menu_opened();
    assert!(!guard.allow_launch_click());
    assert!(guard.allow_launch_click());

    // Explicit clear allows fresh press after idle.
    guard.note_context_menu_opened();
    guard.clear_click_suppression();
    assert!(guard.allow_launch_click());
}

#[test]
fn dock_pins_refuse_symlinked_parent_dir_and_symlink_reset() {
    let (_desktop_dir, index) = fixture_index();
    let root = TempDir::new().expect("create tempdir");
    let outside = root.path().join("outside");
    fs::create_dir(&outside).expect("create outside dir");
    fs::write(
        outside.join("dock-pins.json"),
        b"{\"version\":1,\"config_pinned\":[\"foot\"],\"pinned\":[\"zed\"]}",
    )
    .expect("write outside state");

    let linked_parent = root.path().join("rusti");
    symlink(&outside, &linked_parent).expect("symlink parent dir");
    let state_through_link = linked_parent.join("dock-pins.json");
    let config_pinned = vec!["foot".to_owned()];

    let mut store = DockPinStore::load(state_through_link.clone(), &config_pinned, &index);
    assert_eq!(store.pinned(), &["foot"]);
    assert!(!store.has_override());
    assert!(store.pin("zed", &index).is_err());
    assert!(store.reset(&index).is_err());
    assert!(outside.join("dock-pins.json").exists());

    // Reset must also refuse removing a symlinked state file inside a real directory.
    let real_dir = root.path().join("real");
    fs::create_dir(&real_dir).expect("create real dir");
    let linked_file = real_dir.join("dock-pins.json");
    symlink(outside.join("dock-pins.json"), &linked_file).expect("symlink file");
    let mut store_file_link = DockPinStore::load(linked_file, &config_pinned, &index);
    assert!(store_file_link.reset(&index).is_err());
    assert!(outside.join("dock-pins.json").exists());
}

#[test]
fn dock_pins_enforce_bounds_reject_control_chars_and_clean_stale_offline_edits() {
    let (_desktop_dir, index) = fixture_index();
    let state_dir = TempDir::new().expect("create state tempdir");
    let state_path = state_dir.path().join("rusti").join("dock-pins.json");
    let old_cfg = vec!["foot".to_owned(), "helium".to_owned()];

    let mut store = DockPinStore::load(state_path.clone(), &old_cfg, &index);
    assert!(store.move_pinned("helium", 0, &index).expect("reorder"));
    assert!(state_path.exists());

    // Offline edit to [dock].pinned removes the stale state file so a later revert
    // to old_cfg does not resurrect the old override.
    let new_cfg = vec!["foot".to_owned(), "zed".to_owned()];
    let after_edit = DockPinStore::load(state_path.clone(), &new_cfg, &index);
    assert_eq!(after_edit.pinned(), &["foot", "zed"]);
    assert!(!after_edit.has_override());
    assert!(!state_path.exists());
    let after_revert = DockPinStore::load(state_path.clone(), &old_cfg, &index);
    assert_eq!(after_revert.pinned(), &["foot", "helium"]);
    assert!(!after_revert.has_override());

    // Reject control characters, overly long IDs, and enforce the 128-entry cap.
    assert!(store.pin("foot\nnewline", &index).is_err());
    assert!(store.pin(&"a".repeat(257), &index).is_err());

    let many: Vec<String> = (0..135).map(|i| format!("app-{i}")).collect();
    let cap_store_path = state_dir.path().join("rusti").join("cap-pins.json");
    let mut cap_store = DockPinStore::load(cap_store_path, &many, &index);
    assert_eq!(cap_store.pinned().len(), 128);
    assert!(cap_store.pin("foot", &index).is_err());

    // Case-folded move and unpin on missing desktop entries + newly installed desktop canonicalization.
    let mixed_path = state_dir.path().join("rusti").join("mixed-pins.json");
    let mixed_cfg = vec!["Ghost-App".to_owned(), "foot".to_owned()];
    let mut mixed = DockPinStore::load(mixed_path, &mixed_cfg, &index);
    assert!(
        mixed
            .move_pinned("ghost-app", 1, &index)
            .expect("case-folded move")
    );
    assert_eq!(mixed.pinned(), &["foot", "Ghost-App"]);

    let dynamic_dir = TempDir::new().expect("create dynamic desktop dir");
    write_desktop_entry(&dynamic_dir, "ghost-app", "Ghost App", "ghost-app", None);
    let refreshed_index = DesktopIndex::scan_dirs(&[dynamic_dir.path().to_path_buf()]);
    assert!(mixed.sync_config(&mixed_cfg, &refreshed_index));
    assert_eq!(mixed.pinned(), &["foot", "ghost-app"]);
    assert!(
        mixed
            .unpin("GHOST-APP", &refreshed_index)
            .expect("case-folded unpin")
    );
    assert_eq!(mixed.pinned(), &["foot"]);
}

#[test]
fn dock_pins_respect_busy_directory_and_reject_stale_writes() {
    let (_apps, index) = fixture_index();
    let dir = TempDir::new().expect("dir");
    let file = dir.path().join("pins.json");
    let mut store = DockPinStore::load(file.clone(), &[], &index);
    let mut stale = store.clone();
    let guard = fs::File::open(dir.path()).expect("open");
    guard.try_lock().expect("lock");
    assert!(store.pin("foot", &index).is_err());
    assert!(!file.exists());
    guard.unlock().expect("unlock");
    assert!(store.pin("foot", &index).expect("pin"));
    assert!(stale.pin("zed", &index).is_err());
    assert!(stale.reset(&index).is_err());
    assert_eq!(DockPinStore::load(file, &[], &index).pinned(), &["foot"]);
}
