use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use rusti_core::{ThemeConfig, theme::export_umbriel_colors};

#[test]
fn colors_follow_active_theme_including_alpha_and_overview() {
    let dir = tempfile::tempdir().expect("temporary config");
    let theme = ThemeConfig {
        accent: "#1234".into(),
        border: "#ABCDEF".into(),
        surface: "#f00".into(),
        bg: "#1212127f".into(),
        ..ThemeConfig::default()
    };
    export_umbriel_colors(dir.path(), &theme).expect("export");
    let dest = dir.path().join("umbriel-colors.toml");
    let doc: toml::Value = toml::from_str(&fs::read_to_string(&dest).expect("read")).expect("TOML");
    let colors = &doc["colors"];
    assert_eq!(colors["border"]["focused"].as_str(), Some("#11223344"));
    assert_eq!(colors["border"]["unfocused"].as_str(), Some("#abcdefff"));
    assert_eq!(
        colors["overview"]["workspace_background"].as_str(),
        Some("#ff0000ff")
    );
    assert_eq!(colors["background"].as_str(), Some("#1212127f"));
    assert_eq!(
        fs::metadata(&dest).expect("stat").permissions().mode() & 0o077,
        0
    );
}

#[test]
fn failed_export_keeps_the_existing_include_and_leaves_no_temporary_files() {
    let dir = tempfile::tempdir().expect("temporary config");
    let dest = dir.path().join("umbriel-colors.toml");
    fs::write(&dest, "previous").expect("seed");
    for value in ["red", "#12345", "#ff00gg", "#000000\n[general]", "#éfff"] {
        let theme = ThemeConfig {
            accent: value.into(),
            ..ThemeConfig::default()
        };
        assert!(export_umbriel_colors(dir.path(), &theme).is_err());
        assert_eq!(fs::read_to_string(&dest).expect("read"), "previous");
        assert_eq!(fs::read_dir(dir.path()).expect("list").count(), 1);
    }
    export_umbriel_colors(dir.path(), &ThemeConfig::default()).expect("replace");
    assert!(
        fs::read_to_string(dest)
            .expect("read")
            .contains("#7aa2f7ff")
    );
}

#[test]
fn never_follow_a_link_to_an_unrelated_file() {
    let dir = tempfile::tempdir().expect("temporary config");
    let target = dir.path().join("config.toml");
    fs::write(&target, "original").expect("seed");
    let dest = dir.path().join("umbriel-colors.toml");
    symlink(&target, &dest).expect("link");
    assert!(export_umbriel_colors(dir.path(), &ThemeConfig::default()).is_err());
    assert!(dest.is_symlink());
    assert_eq!(fs::read_to_string(target).expect("read"), "original");
}

#[test]
fn export_respects_busy_directory_and_preserves_previous_colors() {
    let dir = tempfile::tempdir().expect("dir");
    let file = dir.path().join("umbriel-colors.toml");
    fs::write(&file, "existing").expect("seed");
    let guard = fs::File::open(dir.path()).expect("open");
    guard.try_lock().expect("lock");
    assert!(export_umbriel_colors(dir.path(), &ThemeConfig::default()).is_err());
    assert_eq!(fs::read_to_string(&file).expect("read"), "existing");
    guard.unlock().expect("unlock");
    export_umbriel_colors(dir.path(), &ThemeConfig::default()).expect("export");
}

#[test]
fn export_waits_for_a_short_checkpoint() {
    let dir = tempfile::tempdir().expect("dir");
    let guard = fs::File::open(dir.path()).expect("open");
    guard.try_lock().expect("lock");
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(32));
        guard.unlock().expect("unlock");
    });
    export_umbriel_colors(dir.path(), &ThemeConfig::default()).expect("export after unlock");
    release.join().expect("release");
    assert!(dir.path().join("umbriel-colors.toml").is_file());
}
