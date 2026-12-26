use super::*;

#[tokio::test]
async fn shutdown_waits_for_an_in_flight_display_rollback() {
    let rollback = SESSION.lock().await;
    let drain = finish_pending();
    tokio::pin!(drain);
    tokio::select! {
        biased;
        () = &mut drain => panic!("shutdown would cancel the active rollback"),
        () = tokio::task::yield_now() => {}
    }
    drop(rollback);
    timeout(Duration::from_secs(1), drain)
        .await
        .expect("idle session");
}

#[test]
fn exact_millihertz_without_float_rounding() {
    assert_eq!(mode_text(1920, 1080, 179998), "1920x1080@179.998");
    assert_eq!(mode_text(1280, 720, 60000), "1280x720@60");
    assert_eq!(mode_text(1280, 720, 0), "1280x720");
}
fn fixture() -> Value {
    let mut dock = json!({"name":"DP-1", "enabled":true,"powered":true,
        "config_name":"Acme Inc. Panel", "position":{"x":0,"y":-720},
        "logical_size":{"width":1280,"height":720},
        "modes":[{"current":false,"width":1920,"height":1080,"refresh_mhz":60000},
                 {"current":true,"width":1920,"height":1080,"refresh_mhz":179998}]});
    let mut laptop = dock.clone();
    laptop["name"] = json!("eDP-1");
    laptop["config_name"] = Value::Null;
    laptop["position"]["y"] = json!(0);
    laptop["logical_size"] = json!({"width":1920,"height":1080});
    dock["serial"] = json!("not-for-display");
    json!([laptop, dock])
}

#[test]
fn layout_uses_logical_pixels_and_literal_config_key() {
    let config = json!({"Acme Inc. Panel":{"position":[0,-720]}});
    let screens = parse(&fixture(), &config).expect("valid pair");
    assert_eq!(screens[0].name, "DP-1");
    assert_eq!(screens[0].key, "Acme Inc. Panel");
    assert_eq!(screens[0].modes, ["1920x1080@179.998", "1920x1080@60"]);
    assert_eq!(
        placements(&screens),
        [[0, -720], [0, 1080], [-1280, 0], [1920, 0]]
    );
}
#[test]
fn rejects_ambiguous_pairs_and_invalid_connectors() {
    for name in ["eDP-2", "DP-1\n", "", "--all", "DP-1;echo"] {
        let mut raw = fixture();
        raw[1]["name"] = json!(name);
        assert!(parse(&raw, &json!({})).is_none());
    }
    let mut raw = fixture();
    raw[1]["config_name"] = json!("eDP-1");
    assert!(parse(&raw, &json!({"eDP-1":{}})).is_none());
    raw[1]["modes"][0]["current"] = json!(true);
    assert!(parse(&raw, &json!({})).is_none());
}

#[test]
fn refuses_invalid_settings_before_writing_an_override() {
    for config in [
        json!({"DP-1":"not a table"}),
        json!({"DP-1":{"position":[0]}}),
        json!({"DP-1":{"mode":false}}),
    ] {
        assert!(parse(&fixture(), &config).is_none());
    }
}

#[test]
fn accepted_config_is_not_proof_of_applied_mode() {
    let config = json!({"Acme Inc. Panel":{"mode":"1920x1080@179.998"}});
    let before = Layout {
        screens: parse(&fixture(), &config).expect("valid pair"),
        config,
    };
    let edits = [Edit {
        output: 0,
        field: "mode",
        value: json!("1920x1080@60"),
    }];
    let mut after = before.clone();
    after.config["Acme Inc. Panel"]["mode"] = edits[0].value.clone();
    assert!(!after.matches(&before, &edits));
    after.screens[0].modes.swap(0, 1);
    assert!(after.matches(&before, &edits));
    after.screens[1].pos = [0, 5];
    assert!(!after.matches(&before, &edits));
    after.screens.pop();
    assert!(!after.matches(&before, &edits));
}

#[test]
fn profiles_recheck_live_modes_and_position() {
    let config = json!({});
    let layout = Layout {
        screens: parse(&fixture(), &config).expect("pair"),
        config,
    };
    let mut profiles = Layouts::new();
    let modes = layout.screens.iter().map(|s| s.modes[0].clone()).collect();
    profiles.insert(layout.identity(), (modes, Some(3)));
    assert_eq!(layout.lookup(&profiles), Some(vec![0, 0, 3]));
    let mut changed = layout.clone();
    changed.screens[0].modes.swap(0, 1);
    assert_eq!(changed.lookup(&profiles), Some(vec![1, 0, 3]));
    changed.screens[0].modes.pop();
    assert_eq!(changed.lookup(&profiles), None);
    changed.screens[0].identity = "other".into();
    assert_eq!(changed.lookup(&profiles), None);
}

#[test]
fn display_profile_waits_for_desk_and_preserves_a_busy_selection() {
    let dir = tempfile::tempdir().expect("dir");
    let file = std::fs::File::open(dir.path()).expect("open dir");
    let config = json!({});
    let layout = Layout {
        screens: parse(&fixture(), &config).expect("pair"),
        config,
    };
    let picks = [0, 0, 3];
    file.try_lock().expect("Desk writer");
    assert_eq!(layout.save_in(dir.path(), &picks), Err(PROFILE_BUSY));
    assert!(load_profiles(&file).expect("empty").is_empty());
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(32));
        file.unlock().expect("unlock");
    });
    layout.save_in(dir.path(), &picks).expect("retry");
    release.join().expect("writer");
    assert_eq!(layout.save_in(dir.path(), &[0, 0, 4]), Err(PROFILE_INVALID));
    let file = std::fs::File::open(dir.path()).expect("dir");
    assert_eq!(
        layout.lookup(&load_profiles(&file).expect("profiles")),
        Some(picks.to_vec())
    );
}
