use std::fs;
use std::path::PathBuf;

use rusti_core::config::{
    BarConfig, ClockConfig, Config, ConfigError, ConfigPaths, ConfigStore, DockConfig, GroupConfig,
    ModuleId, ServicesConfig, ThemeConfig,
};
use rusti_core::theme::generate_theme_css;
use tempfile::TempDir;

#[test]
fn color_profiles_are_reversible_and_keep_theme_typography() {
    let dir = TempDir::new().expect("tempdir");
    let paths = ConfigPaths::from_dir(dir.path());
    let source = "accent = \"#ffbbee\"\nradius = 14\nfont_ui = 'Serif'\n";
    fs::write(&paths.theme_file, source).expect("seed theme");
    let mut store = ConfigStore::load_or_default(&paths);
    let custom = store.theme().clone();
    for (profile, accent) in [
        ("mist", "#99c5f5"),
        ("ink", "#b3a5ff"),
        ("sage", "#92d7b4"),
        ("ember", "#ffb486"),
    ] {
        let set = format!("[appearance]\nprofile = '{profile}'\n");
        fs::write(&paths.config_file, set).expect("save profile");
        assert!(store.reload().expect("apply preset"));
        assert_eq!(store.theme().accent, accent);
        assert_ne!(store.theme().surface, custom.surface);
        assert_eq!(store.theme().font_ui, "Serif");
        assert_eq!(store.theme().radius, 14);
        assert_eq!(ConfigStore::load_or_default(&paths).theme(), store.theme());
        fs::write(&paths.config_file, "[appearance]\nprofile = 'typo'")
            .expect("write invalid profile");
        assert!(store.reload().is_err());
        assert_eq!(store.theme().accent, accent);
    }
    fs::write(&paths.config_file, "[appearance]\nprofile = 'custom'").expect("select custom");
    assert!(store.reload().expect("restore custom"));
    assert_eq!(store.theme(), &custom);
    assert_eq!(
        fs::read_to_string(paths.theme_file).expect("read original theme"),
        source
    );
}

#[test]
fn motion_settings_round_trip_and_reject_out_of_range_values() {
    let input = "[animations]\nenabled = false\nduration_ms = 115\nintensity = 45";
    let cfg: Config = toml::from_str(input).expect("motion settings");
    let table = toml::Table::try_from(cfg).expect("serialize");
    assert_eq!(
        table.get("animations"),
        input
            .parse::<toml::Table>()
            .expect("table")
            .get("animations")
    );
    for invalid in ["duration_ms = 0", "duration_ms = 201", "intensity = 101"] {
        assert!(toml::from_str::<Config>(&format!("[animations]\n{invalid}")).is_err());
    }
}

#[test]
fn pre_launcher_config_uses_default_launcher_settings() {
    let cfg: Config = toml::from_str("[bar]\nwidth = 38\n").expect("legacy configuration");
    assert_eq!(cfg.bar.width, 38);
    assert_eq!(cfg.launcher, Default::default());
}

#[test]
fn test_default_config_matches_minimal_left_bar_spec() {
    let cfg = Config::default();
    let theme = ThemeConfig::default();

    assert_eq!(cfg.bar.width, 36);
    assert!((cfg.bar.opacity - 0.75).abs() < f64::EPSILON);
    assert!(cfg.bar.start.contains(&ModuleId::Clock));
    assert!(cfg.bar.start.contains(&ModuleId::Workspaces));
    assert!(cfg.bar.center.contains(&ModuleId::Dock));
    assert_eq!(cfg.clock.format_hour, "%H");
    assert_eq!(cfg.clock.format_minute, "%M");
    assert_eq!(cfg.clock.tooltip_format, "%A, %d %B %Y");
    assert!(cfg.dock.pinned.is_empty());
    assert_eq!(cfg.dock.icon_size, 18);
    assert_eq!(theme.radius, 10);
    assert_eq!(theme.font_clock, "EB Garamond");
    assert_eq!(theme.font_ui, "Adwaita Sans");

    // Ensure default constructors exist and match top-level Config fields.
    assert_eq!(cfg.bar, BarConfig::default());
    assert_eq!(cfg.clock, ClockConfig::default());
    assert_eq!(cfg.dock, DockConfig::default());
}

#[test]
fn test_config_store_preserves_last_valid_on_malformed_reload() {
    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());

    fs::write(&paths.config_file, "[bar]\nwidth = 40\n").expect("write initial valid config");

    let mut store = ConfigStore::load_or_default(&paths);
    assert_eq!(store.config().bar.width, 40);
    assert!(store.last_error().is_none());

    // Unchanged reload returns Ok(false).
    let unchanged = store.reload().expect("unchanged reload should succeed");
    assert!(!unchanged);

    // Malformed truncated TOML must fail and preserve last valid state.
    fs::write(&paths.config_file, "[bar\nwidth = ").expect("write malformed config");
    let err = store
        .reload()
        .expect_err("malformed TOML reload must return Err");
    assert!(matches!(err, ConfigError::Parse { .. }));
    assert_eq!(store.config().bar.width, 40);
    assert!(store.last_error().is_some());

    // Restoring valid TOML with a new width returns Ok(true) and clears last_error.
    fs::write(&paths.config_file, "[bar]\nwidth = 34\n").expect("write recovered config");
    let changed = store.reload().expect("recovered reload should succeed");
    assert!(changed);
    assert_eq!(store.config().bar.width, 34);
    assert!(store.last_error().is_none());
}

#[test]
fn test_config_store_preserves_last_valid_on_malformed_theme_reload() {
    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());

    fs::write(&paths.config_file, "[bar]\nwidth = 42\n").expect("write valid config");
    fs::write(&paths.theme_file, "accent = \"#88c0d0\"\nradius = 12\n").expect("write valid theme");

    let mut store = ConfigStore::load_or_default(&paths);
    assert_eq!(store.config().bar.width, 42);
    assert_eq!(store.theme().accent, "#88c0d0");
    assert_eq!(store.theme().radius, 12);
    assert!(store.last_error().is_none());

    // Change config.toml validly, but break theme.toml: neither should partially apply.
    fs::write(&paths.config_file, "[bar]\nwidth = 50\n").expect("write updated config");
    fs::write(&paths.theme_file, "accent = [unterminated").expect("write malformed theme");

    assert!(store.reload().is_err());
    assert_eq!(store.config().bar.width, 42);
    assert_eq!(store.theme().accent, "#88c0d0");
    assert!(store.last_error().is_some());

    // Fixing theme.toml applies both updates atomically and clears last_error.
    fs::write(&paths.theme_file, "accent = \"#a3be8c\"\n").expect("write fixed theme");
    let changed = store.reload().expect("fixed theme reload should succeed");
    assert!(changed);
    assert_eq!(store.config().bar.width, 50);
    assert_eq!(store.theme().accent, "#a3be8c");
    assert_eq!(store.theme().radius, 10);
    assert!(store.last_error().is_none());
}

#[test]
fn test_config_store_missing_files_fall_back_to_defaults_without_error() {
    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());

    let mut store = ConfigStore::load_or_default(&paths);
    assert_eq!(*store.config(), Config::default());
    assert_eq!(*store.theme(), ThemeConfig::default());
    assert!(store.last_error().is_none());

    let changed = store
        .reload()
        .expect("reload with missing files should succeed");
    assert!(!changed);
    assert!(store.last_error().is_none());
}

#[test]
fn test_generate_theme_css_emits_expected_gtk_define_color_tokens() {
    let theme = ThemeConfig::default();
    let css = generate_theme_css(&theme);

    for token in [
        "@define-color rusti_bg ",
        "@define-color rusti_surface ",
        "@define-color rusti_surface_hover ",
        "@define-color rusti_fg ",
        "@define-color rusti_muted ",
        "@define-color rusti_accent ",
        "@define-color rusti_warning ",
        "@define-color rusti_error ",
        "@define-color rusti_border ",
    ] {
        assert!(css.contains(token), "missing token: {token}");
    }

    assert!(css.contains("EB Garamond"), "missing clock font rule");
    assert!(css.contains("Adwaita Sans"), "missing UI font rule");
    assert!(css.contains("10px"), "missing radius rule");
}

#[test]
fn test_module_id_serde_roundtrip_and_group_syntax() {
    let modules = vec![
        ModuleId::Clock,
        ModuleId::Workspaces,
        ModuleId::Dock,
        ModuleId::Notifications,
        ModuleId::Tray,
        ModuleId::System,
        ModuleId::Status,
        ModuleId::Agents,
        ModuleId::Group("system".to_owned()),
        ModuleId::Group("tray-extra".to_owned()),
    ];

    let cfg = Config {
        bar: BarConfig {
            end: modules.clone(),
            groups: vec![GroupConfig {
                id: "system".to_owned(),
                modules: vec![ModuleId::System, ModuleId::Tray],
                collapsed: true,
            }],
            ..BarConfig::default()
        },
        ..Config::default()
    };

    let serialized = toml::to_string(&cfg).expect("serialize config with all module variants");
    for expected in [
        "\"clock\"",
        "\"workspaces\"",
        "\"dock\"",
        "\"notifications\"",
        "\"tray\"",
        "\"system\"",
        "\"status\"",
        "\"agents\"",
        "\"group:system\"",
        "\"group:tray-extra\"",
    ] {
        assert!(
            serialized.contains(expected),
            "serialized TOML missing {expected}:\n{serialized}"
        );
    }

    let roundtripped: Config = toml::from_str(&serialized).expect("deserialize roundtripped TOML");
    assert_eq!(roundtripped.bar.end, modules);
    assert_eq!(roundtripped.bar.groups.len(), 1);
    assert_eq!(roundtripped.bar.groups[0].id, "system");
    assert!(roundtripped.bar.groups[0].collapsed);

    // Invalid module ids and empty group ids must be rejected.
    let invalid_module = "[bar]\nend = [\"not-a-module\"]\n";
    assert!(toml::from_str::<Config>(invalid_module).is_err());

    let empty_group = "[bar]\nend = [\"group:\"]\n";
    assert!(toml::from_str::<Config>(empty_group).is_err());
}

#[test]
fn test_bar_width_is_clamped_to_24_through_96() {
    let below_zero: Config = toml::from_str("[bar]\nwidth = 0\n").expect("parse width = 0");
    assert_eq!(below_zero.bar.width, 24);

    let below_min: Config = toml::from_str("[bar]\nwidth = 12\n").expect("parse width = 12");
    assert_eq!(below_min.bar.width, 24);

    let at_min: Config = toml::from_str("[bar]\nwidth = 24\n").expect("parse width = 24");
    assert_eq!(at_min.bar.width, 24);

    let in_range: Config = toml::from_str("[bar]\nwidth = 48\n").expect("parse width = 48");
    assert_eq!(in_range.bar.width, 48);

    let at_max: Config = toml::from_str("[bar]\nwidth = 96\n").expect("parse width = 96");
    assert_eq!(at_max.bar.width, 96);

    let above_max: Config = toml::from_str("[bar]\nwidth = 240\n").expect("parse width = 240");
    assert_eq!(above_max.bar.width, 96);
}

#[test]
fn test_config_paths_resolution_precedence() {
    let explicit = ConfigPaths::resolve_from_env(
        Some("/tmp/custom-rusti"),
        Some("/tmp/xdg"),
        Some("/home/tester"),
    );
    assert_eq!(explicit.dir, PathBuf::from("/tmp/custom-rusti"));
    assert_eq!(
        explicit.config_file,
        PathBuf::from("/tmp/custom-rusti/config.toml")
    );
    assert_eq!(
        explicit.theme_file,
        PathBuf::from("/tmp/custom-rusti/theme.toml")
    );
    assert_eq!(
        explicit.style_file,
        PathBuf::from("/tmp/custom-rusti/style.css")
    );

    let xdg = ConfigPaths::resolve_from_env(Some(""), Some("/tmp/xdg"), Some("/home/tester"));
    assert_eq!(xdg.dir, PathBuf::from("/tmp/xdg/rusti"));

    let home = ConfigPaths::resolve_from_env(None, Some(""), Some("/home/tester"));
    assert_eq!(home.dir, PathBuf::from("/home/tester/.config/rusti"));

    // Resolve against the real environment without panicking.
    let resolved = ConfigPaths::resolve();
    assert_eq!(resolved.config_file, resolved.dir.join("config.toml"));
    assert_eq!(resolved.theme_file, resolved.dir.join("theme.toml"));
    assert_eq!(resolved.style_file, resolved.dir.join("style.css"));
}

#[test]
fn startup_privacy_guard_survives_errors_until_valid_load_even_with_default_values() {
    let dir = TempDir::new().expect("tempdir");
    let paths = ConfigPaths::from_dir(dir.path());
    assert!(!ConfigStore::load_or_default(&paths).using_fallback());
    let future = "[dock]\nlive_previews = false\n[control_center]\nfuture_layout = true\n";
    fs::write(&paths.config_file, future).expect("future config");
    let mut store = ConfigStore::load_or_default(&paths);
    assert!(store.using_fallback() && store.last_error().is_some());
    assert!(store.reload().is_err() && store.using_fallback());
    fs::write(&paths.config_file, "[dock]\n").expect("repair");
    fs::write(&paths.theme_file, "broken = [").expect("broken theme");
    assert!(store.reload().is_err() && store.using_fallback());
    fs::write(&paths.theme_file, "").expect("repair");
    assert!(store.reload().expect("privacy transition"));
    assert!(!store.using_fallback());
    fs::write(&paths.config_file, "[dock]\nlive_previews = false\n").expect("opt out");
    store.reload().expect("load policy");
    fs::write(&paths.config_file, future).expect("malformed edit");
    assert!(store.reload().is_err());
    assert!(!store.using_fallback() && !store.config().dock.live_previews);
}

#[test]
fn test_config_store_initial_malformed_and_io_error_resilience() {
    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());

    // Initial malformed config.toml falls back to defaults and records last_error.
    fs::write(&paths.config_file, "[bar\nwidth = ").expect("write broken initial config");
    let mut store = ConfigStore::load_or_default(&paths);
    assert_eq!(*store.config(), Config::default());
    assert!(store.last_error().is_some());

    // Valid config loads cleanly and clears last_error.
    fs::write(&paths.config_file, "[bar]\nwidth = 44\n").expect("write valid config");
    let changed = store.reload().expect("valid reload should succeed");
    assert!(changed);
    assert_eq!(store.config().bar.width, 44);
    assert!(store.last_error().is_none());

    // Replacing config.toml with a directory triggers ConfigError::Read and preserves state.
    fs::remove_file(&paths.config_file).expect("remove config file");
    fs::create_dir(&paths.config_file).expect("create dir at config path");
    let err = store
        .reload()
        .expect_err("reading a directory as config must fail");
    assert!(matches!(err, ConfigError::Read { .. }));
    assert_eq!(store.config().bar.width, 44);
    assert!(store.last_error().is_some());
}

#[test]
fn test_bar_opacity_is_clamped_and_sanitizes_non_finite() {
    let negative: Config = toml::from_str("[bar]\nopacity = -0.5\n").expect("parse negative");
    assert!((negative.bar.opacity - 0.0).abs() < f64::EPSILON);

    let above_one: Config = toml::from_str("[bar]\nopacity = 1.5\n").expect("parse > 1");
    assert!((above_one.bar.opacity - 1.0).abs() < f64::EPSILON);

    let nan_val: Config = toml::from_str("[bar]\nopacity = nan\n").expect("parse nan");
    assert!((nan_val.bar.opacity - BarConfig::DEFAULT_OPACITY).abs() < f64::EPSILON);
}

#[test]
fn test_config_store_reload_rejects_empty_and_whitespace_only_files() {
    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());

    fs::write(
        &paths.config_file,
        "[bar]\nwidth = 40\nstart = [\"dock\"]\n\n[dock]\npinned = [\"foot\"]\n",
    )
    .expect("write valid config");
    fs::write(&paths.theme_file, "accent = \"#88c0d0\"\n").expect("write valid theme");

    let mut store = ConfigStore::load_or_default(&paths);
    assert_eq!(store.config().bar.width, 40);
    assert_eq!(store.config().bar.start, vec![ModuleId::Dock]);
    assert_eq!(store.config().dock.pinned, vec!["foot".to_owned()]);
    assert_eq!(store.theme().accent, "#88c0d0");
    assert!(store.last_error().is_none());

    // Truncating config.toml to empty must fail and preserve previous valid state.
    fs::write(&paths.config_file, "").expect("truncate config");
    let err = store
        .reload()
        .expect_err("empty config.toml on reload must return Err");
    assert!(matches!(err, ConfigError::Empty { .. }));
    assert_eq!(store.config().bar.width, 40);
    assert_eq!(store.config().bar.start, vec![ModuleId::Dock]);
    assert_eq!(store.config().dock.pinned, vec!["foot".to_owned()]);
    assert!(store.last_error().is_some());

    // Whitespace-only config.toml must also fail and preserve previous valid state.
    fs::write(&paths.config_file, "   \n\t  \n").expect("write whitespace-only config");
    let err = store
        .reload()
        .expect_err("whitespace-only config.toml on reload must return Err");
    assert!(matches!(err, ConfigError::Empty { .. }));
    assert_eq!(store.config().bar.width, 40);
    assert_eq!(store.config().bar.start, vec![ModuleId::Dock]);
    assert_eq!(store.config().dock.pinned, vec!["foot".to_owned()]);
    assert!(store.last_error().is_some());

    // Restoring valid config.toml recovers cleanly.
    fs::write(&paths.config_file, "[bar]\nwidth = 34\n").expect("restore valid config");
    let changed = store
        .reload()
        .expect("restored config should reload cleanly");
    assert!(changed);
    assert_eq!(store.config().bar.width, 34);
    assert!(store.last_error().is_none());

    // Truncating theme.toml to empty must fail and preserve previous valid theme.
    fs::write(&paths.theme_file, "").expect("truncate theme");
    let err = store
        .reload()
        .expect_err("empty theme.toml on reload must return Err");
    assert!(matches!(err, ConfigError::Empty { .. }));
    assert_eq!(store.theme().accent, "#88c0d0");
    assert!(store.last_error().is_some());
}

#[test]
fn test_config_store_reload_rejects_vanished_file_but_allows_never_existing() {
    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());

    // Start with valid config.toml and no theme.toml.
    fs::write(
        &paths.config_file,
        "[bar]\nwidth = 40\nstart = [\"dock\"]\n\n[dock]\npinned = [\"foot\"]\n",
    )
    .expect("write valid config");

    let mut store = ConfigStore::load_or_default(&paths);
    assert_eq!(store.config().bar.width, 40);
    assert_eq!(store.config().bar.start, vec![ModuleId::Dock]);
    assert_eq!(store.config().dock.pinned, vec!["foot".to_owned()]);
    assert_eq!(*store.theme(), ThemeConfig::default());
    assert!(store.last_error().is_none());

    // theme.toml never existed, so unchanged reload still returns Ok(false).
    let changed = store
        .reload()
        .expect("reload with never-existing theme.toml should succeed");
    assert!(!changed);
    assert!(store.last_error().is_none());

    // Deleting previously existing config.toml must fail and preserve previous valid state.
    fs::remove_file(&paths.config_file).expect("delete config.toml");
    let err = store
        .reload()
        .expect_err("vanished config.toml on reload must return Err");
    assert!(matches!(err, ConfigError::Missing { .. }));
    assert_eq!(store.config().bar.width, 40);
    assert_eq!(store.config().bar.start, vec![ModuleId::Dock]);
    assert_eq!(store.config().dock.pinned, vec!["foot".to_owned()]);
    assert!(store.last_error().is_some());

    // Restoring config.toml clears last_error.
    fs::write(
        &paths.config_file,
        "[bar]\nwidth = 40\nstart = [\"dock\"]\n\n[dock]\npinned = [\"foot\"]\n",
    )
    .expect("restore config.toml");
    let changed = store
        .reload()
        .expect("reload after restoring config.toml should succeed");
    assert!(!changed);
    assert!(store.last_error().is_none());

    // Creating theme.toml and then deleting it must fail and preserve previous valid theme.
    fs::write(&paths.theme_file, "accent = \"#88c0d0\"\n").expect("create theme.toml");
    assert!(store.reload().expect("load newly created theme.toml"));
    assert_eq!(store.theme().accent, "#88c0d0");

    fs::remove_file(&paths.theme_file).expect("delete theme.toml");
    let err = store
        .reload()
        .expect_err("vanished theme.toml on reload must return Err");
    assert!(matches!(err, ConfigError::Missing { .. }));
    assert_eq!(store.theme().accent, "#88c0d0");
    assert!(store.last_error().is_some());
}

#[test]
fn test_theme_color_validation_rejects_unsafe_values_and_preserves_last_valid() {
    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());

    fs::write(
        &paths.theme_file,
        "bg = \"#12151c\"\naccent = \"rgba(122, 162, 247, 0.9)\"\n",
    )
    .expect("write valid theme");

    let mut store = ConfigStore::load_or_default(&paths);
    assert_eq!(store.theme().bg, "#12151c");
    assert_eq!(store.theme().accent, "rgba(122, 162, 247, 0.9)");
    assert!(store.last_error().is_none());

    for invalid_toml in [
        "bg = \"\"\n",
        "bg = \"   \"\n",
        "bg = \"#111 /*\"\n",
        "surface = \"#111 */\"\n",
        "accent = \"#111; color: red\"\n",
        "border = \"#111 { }\"\n",
        "fg = \"#111\\n#222\"\n",
    ] {
        fs::write(&paths.theme_file, invalid_toml).expect("write invalid theme color");
        let err = store
            .reload()
            .expect_err(&format!("invalid theme must fail reload: {invalid_toml}"));
        assert!(matches!(err, ConfigError::Parse { .. }));
        assert_eq!(store.theme().bg, "#12151c");
        assert_eq!(store.theme().accent, "rgba(122, 162, 247, 0.9)");
        assert!(store.last_error().is_some());
    }

    // Verify all nine color fields enforce validation during deserialization.
    for field in [
        "bg",
        "surface",
        "surface_hover",
        "fg",
        "muted",
        "accent",
        "warning",
        "error",
        "border",
    ] {
        let toml_empty = format!("{field} = \"\"\n");
        assert!(
            toml::from_str::<ThemeConfig>(&toml_empty).is_err(),
            "field `{field}` must reject empty string"
        );
    }

    // Restoring valid theme.toml succeeds and clears last_error.
    fs::write(&paths.theme_file, "bg = \"#181c24\"\n").expect("write recovered theme");
    let changed = store.reload().expect("valid theme reload should succeed");
    assert!(changed);
    assert_eq!(store.theme().bg, "#181c24");
    assert!(store.last_error().is_none());
}

#[test]
fn test_generate_theme_css_escapes_font_strings_with_quotes_backslashes_and_newlines() {
    let theme = ThemeConfig {
        font_clock: "EB \"Garamond\"\\Pro\nRegular".to_owned(),
        font_ui: "Adwaita\\Sans \"UI\"\r\nNext".to_owned(),
        ..ThemeConfig::default()
    };

    let css = generate_theme_css(&theme);

    assert!(
        css.contains("font-family: \"EB \\\"Garamond\\\"\\\\Pro Regular\", serif;"),
        "clock font was not properly escaped:\n{css}"
    );
    assert!(
        css.contains("font-family: \"Adwaita\\\\Sans \\\"UI\\\"  Next\", sans-serif;"),
        "UI font was not properly escaped:\n{css}"
    );
}

#[test]
fn test_config_store_startup_empty_files_allow_reloads_while_non_empty_to_empty_fails() {
    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());

    // Initially empty config.toml and theme.toml at startup must not poison future reloads.
    fs::write(&paths.config_file, "").expect("write empty initial config.toml");
    fs::write(&paths.theme_file, "   \n").expect("write whitespace initial theme.toml");

    let mut store = ConfigStore::load_or_default(&paths);
    assert_eq!(*store.config(), Config::default());
    assert_eq!(*store.theme(), ThemeConfig::default());
    assert!(store.last_error().is_none());

    // Editing theme.toml while config.toml remains startup-empty must succeed.
    fs::write(&paths.theme_file, "accent = \"#a6e3a1\"\n").expect("write valid theme.toml");
    let changed = store
        .reload()
        .expect("theme reload with startup-empty config.toml must succeed");
    assert!(changed);
    assert_eq!(store.theme().accent, "#a6e3a1");
    assert_eq!(*store.config(), Config::default());
    assert!(store.last_error().is_none());

    // Removing a config.toml that was never non-empty must also not block reload.
    fs::remove_file(&paths.config_file).expect("remove empty config.toml");
    let changed = store
        .reload()
        .expect("removing never-non-empty config.toml must succeed");
    assert!(!changed);
    assert!(store.last_error().is_none());

    // Touching an empty config.toml later still does not poison reloads.
    fs::write(&paths.config_file, "").expect("touch empty config.toml");
    let changed = store
        .reload()
        .expect("reloading newly touched empty config.toml must succeed");
    assert!(!changed);
    assert!(store.last_error().is_none());

    // Once theme.toml has loaded non-empty content, truncating it to empty MUST fail and preserve state.
    fs::write(&paths.theme_file, "").expect("truncate non-empty theme.toml");
    let err = store
        .reload()
        .expect_err("truncating previously non-empty theme.toml must fail with Empty");
    assert!(matches!(err, ConfigError::Empty { .. }));
    assert_eq!(store.theme().accent, "#a6e3a1");
    assert!(store.last_error().is_some());

    // Restoring theme.toml and populating config.toml works, then truncating config.toml fails.
    fs::write(&paths.theme_file, "accent = \"#a6e3a1\"\n").expect("restore theme.toml");
    fs::write(&paths.config_file, "[bar]\nwidth = 40\n").expect("write non-empty config.toml");
    assert!(store.reload().expect("reload populated config.toml"));
    assert_eq!(store.config().bar.width, 40);
    assert!(store.last_error().is_none());

    fs::write(&paths.config_file, " \t\n").expect("truncate non-empty config.toml");
    let err = store
        .reload()
        .expect_err("truncating previously non-empty config.toml must fail with Empty");
    assert!(matches!(err, ConfigError::Empty { .. }));
    assert_eq!(store.config().bar.width, 40);
    assert!(store.last_error().is_some());
}

#[test]
fn test_services_config_defaults_and_lid_awake_caffeine_module_ids() {
    let cfg = Config::default();
    let defaults = ServicesConfig::default();

    assert_eq!(cfg.services, defaults);
    assert_eq!(cfg.services.metrics_interval_secs, 4);
    assert_eq!(cfg.services.osd_timeout_ms, 1800);
    assert_eq!(cfg.services.audio_step_percent, 5);
    assert_eq!(cfg.services.brightness_step_percent, 5);
    assert_eq!(cfg.services.max_volume_percent, 100);
    assert_eq!(cfg.services.lock_command, "swaylock -f");

    // Partial [services] table should keep defaults for omitted fields.
    let partial: Config = toml::from_str(
        "[services]\n\
         metrics_interval_secs = 2\n\
         max_volume_percent = 120\n\
         lock_command = \"hyprlock\"\n",
    )
    .expect("parse partial [services] config");
    assert_eq!(partial.services.metrics_interval_secs, 2);
    assert_eq!(partial.services.osd_timeout_ms, 1800);
    assert_eq!(partial.services.audio_step_percent, 5);
    assert_eq!(partial.services.brightness_step_percent, 5);
    assert_eq!(partial.services.max_volume_percent, 120);
    assert_eq!(partial.services.lock_command, "hyprlock");

    // ModuleId::LidAwake and ModuleId::Caffeine Display, FromStr, and TOML serde round-trip.
    assert_eq!(ModuleId::LidAwake.to_string(), "lid-awake");
    assert_eq!(ModuleId::Caffeine.to_string(), "caffeine");
    assert_eq!(
        "lid-awake".parse::<ModuleId>().expect("parse lid-awake"),
        ModuleId::LidAwake
    );
    assert_eq!(
        "caffeine".parse::<ModuleId>().expect("parse caffeine"),
        ModuleId::Caffeine
    );

    let cfg_with_m2_modules = Config {
        bar: BarConfig {
            end: vec![ModuleId::LidAwake, ModuleId::Caffeine, ModuleId::Status],
            ..BarConfig::default()
        },
        ..Config::default()
    };
    let serialized =
        toml::to_string(&cfg_with_m2_modules).expect("serialize config with M2 module ids");
    assert!(
        serialized.contains("\"lid-awake\""),
        "serialized TOML missing lid-awake:\n{serialized}"
    );
    assert!(
        serialized.contains("\"caffeine\""),
        "serialized TOML missing caffeine:\n{serialized}"
    );
    let roundtripped: Config =
        toml::from_str(&serialized).expect("deserialize roundtripped config with M2 module ids");
    assert_eq!(
        roundtripped.bar.end,
        vec![ModuleId::LidAwake, ModuleId::Caffeine, ModuleId::Status]
    );
}

#[test]
fn wallpaper_rotation_config_defaults_and_validation() {
    let defaults = Config::default();
    assert_eq!(defaults.launcher.wallpaper_rotation_secs, 0);
    assert_eq!(
        defaults.launcher.wallpaper_rotation_collection,
        rusti_core::WallpaperCollection::All
    );

    let parsed: Config = toml::from_str(
        r#"
[launcher]
wallpaper_rotation_secs = 300
wallpaper_rotation_collection = "favorites"
"#,
    )
    .expect("parse valid rotation config");
    assert_eq!(parsed.launcher.wallpaper_rotation_secs, 300);
    assert_eq!(
        parsed.launcher.wallpaper_rotation_collection,
        rusti_core::WallpaperCollection::Favorites
    );

    // 0 (disabled) and boundary values 10 and 86400 succeed.
    for valid in [0u64, 10, 86_400] {
        let cfg: Config =
            toml::from_str(&format!("[launcher]\nwallpaper_rotation_secs = {valid}\n"))
                .expect("boundary rotation interval should parse");
        assert_eq!(cfg.launcher.wallpaper_rotation_secs, valid);
    }

    // Sub-10s (non-zero) and > 86400s intervals are rejected to prevent busy loops.
    for invalid in [1u64, 9, 86_401] {
        assert!(
            toml::from_str::<Config>(&format!(
                "[launcher]\nwallpaper_rotation_secs = {invalid}\n"
            ))
            .is_err(),
            "interval {invalid} must be rejected"
        );
    }

    assert!(
        toml::from_str::<Config>("[launcher]\nwallpaper_rotation_collection = \"random\"\n")
            .is_err()
    );
}

#[test]
fn test_launcher_projects_config_validation() {
    let valid: Config = toml::from_str(
        r#"
[[launcher.projects]]
name = "Rusti"
path = "/home/user/src/rusti"
command = ["foot", "-e", "nvim"]

[[launcher.projects]]
name = "Scratch"
command = ["foot"]

[[launcher.projects]]
name = "Root"
path = "/"
command = ["foot"]
"#,
    )
    .expect("valid launcher.projects must parse");
    assert_eq!(valid.launcher.projects.len(), 3);
    assert_eq!(valid.launcher.projects[0].name, "Rusti");
    assert_eq!(
        valid.launcher.projects[0].path,
        PathBuf::from("/home/user/src/rusti")
    );
    assert_eq!(valid.launcher.projects[1].path, PathBuf::new());
    assert_eq!(valid.launcher.projects[2].path, PathBuf::from("/"));

    let long_name = format!(
        "[[launcher.projects]]\nname = \"{}\"\ncommand = [\"foot\"]\n",
        "a".repeat(129)
    );
    let long_path = format!(
        "[[launcher.projects]]\nname = \"LongPath\"\npath = \"/{}\"\ncommand = [\"foot\"]\n",
        "a".repeat(4096)
    );
    let long_arg = format!(
        "[[launcher.projects]]\nname = \"LongArg\"\ncommand = [\"foot\", \"{}\"]\n",
        "a".repeat(4097)
    );
    let too_many_args = format!(
        "[[launcher.projects]]\nname = \"ManyArgs\"\ncommand = [{}]\n",
        (0..17)
            .map(|i| format!("\"arg{i}\""))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let too_many_entries: String = (0..65)
        .map(|i| format!("[[launcher.projects]]\nname = \"P{i}\"\ncommand = [\"foot\"]\n"))
        .collect();

    for invalid_toml in [
        // Empty name
        "[[launcher.projects]]\nname = \"  \"\ncommand = [\"foot\"]\n",
        // Newline in name
        "[[launcher.projects]]\nname = \"a\\nb\"\ncommand = [\"foot\"]\n",
        // Relative path
        "[[launcher.projects]]\nname = \"Rel\"\npath = \"relative/dir\"\ncommand = [\"foot\"]\n",
        // Trailing slash on non-root path
        "[[launcher.projects]]\nname = \"Trail\"\npath = \"/home/user/\"\ncommand = [\"foot\"]\n",
        // Parent traversal in path
        "[[launcher.projects]]\nname = \"DotDot\"\npath = \"/home/user/../etc\"\ncommand = [\"foot\"]\n",
        // Dot segment or double slash in path
        "[[launcher.projects]]\nname = \"Dot\"\npath = \"/home/./user\"\ncommand = [\"foot\"]\n",
        "[[launcher.projects]]\nname = \"DoubleSlash\"\npath = \"/home//user\"\ncommand = [\"foot\"]\n",
        // Empty command
        "[[launcher.projects]]\nname = \"EmptyCmd\"\ncommand = []\n",
        // Blank executable or GNU env special operands
        "[[launcher.projects]]\nname = \"BlankProg\"\ncommand = [\"  \"]\n",
        "[[launcher.projects]]\nname = \"DashProg\"\ncommand = [\"-\"]\n",
        "[[launcher.projects]]\nname = \"EnvAssign\"\ncommand = [\"FOO=bar\"]\n",
        // Control character in command argument
        "[[launcher.projects]]\nname = \"Ctrl\"\ncommand = [\"foot\", \"ok\\nrm\"]\n",
        // Unknown field rejected by deny_unknown_fields
        "[[launcher.projects]]\nname = \"Extra\"\ncommand = [\"foot\"]\nshell = true\n",
        long_name.as_str(),
        long_path.as_str(),
        long_arg.as_str(),
        too_many_args.as_str(),
        too_many_entries.as_str(),
    ] {
        assert!(
            toml::from_str::<Config>(invalid_toml).is_err(),
            "invalid launcher.projects config must be rejected:\n{invalid_toml}"
        );
    }
}

#[test]
fn project_workspaces_are_optional_and_bounded() {
    let project = |extra: &str| {
        toml::from_str::<Config>(&format!(
            "[[launcher.projects]]\nname = \"P\"\ncommand = [\"foot\"]\n{extra}\n"
        ))
    };
    let plain = project("").expect("existing shortcut").launcher.projects;
    assert!(plain[0].workspace.is_empty() && plain[0].apps.is_empty());

    let apps = |count: usize| format!("apps = [{}]", vec!["[\"foot\"]"; count].join(", "));
    let full = project(&format!("workspace = \"my work\"\n{}", apps(8)))
        .expect("workspace with eight apps")
        .launcher
        .projects;
    assert_eq!(full[0].workspace, "my work");
    assert_eq!(full[0].apps.len(), 8);

    for invalid in [
        apps(9),
        "apps = [[]]".into(),
        "apps = [[\"-\"]]".into(),
        "apps = [[\"A=b\"]]".into(),
        "apps = [[\"foot\", \"a\\nb\"]]".into(),
        "workspace = \" \"".into(),
        "workspace = \"a\\nb\"".into(),
        "workspace = 2".into(),
        format!("workspace = \"{}\"", "w".repeat(65)),
    ] {
        assert!(project(&invalid).is_err(), "{invalid}");
    }
    let error = project("apps = [\"https://private.example\"]")
        .expect_err("flat array")
        .message()
        .to_owned();
    assert!(!error.contains("private.example"), "{error}");
}

#[test]
fn file_dirs_are_validated_without_quoting_a_private_folder() {
    let default = Config::default().launcher;
    assert!(default.file_dirs.is_empty() && !default.file_hidden);
    let cfg: Config = toml::from_str(
        "[launcher]\nfile_dirs = [\"/home/user/docs\", \"/srv/x\"]\nfile_hidden = true\n",
    )
    .expect("valid");
    assert_eq!(cfg.launcher.file_dirs.len(), 2);
    assert!(cfg.launcher.file_hidden);
    for invalid in [
        "\"/private-dir\"",
        "[\"/\"]",
        "[\"~/private-dir\"]",
        "[\"/private-dir/\"]",
        "[\"/a/../private-dir\"]",
        "[\"/private-dir\", \"/private-dir\"]",
    ] {
        let error = toml::from_str::<Config>(&format!("[launcher]\nfile_dirs = {invalid}\n"))
            .expect_err(invalid)
            .message()
            .to_owned();
        assert!(
            error.contains("file_dirs") && !error.contains("private-dir"),
            "{error}"
        );
    }
}

#[test]
fn malformed_note_dirs_does_not_expose_a_private_folder_in_errors() {
    let dir = TempDir::new().expect("tempdir");
    let paths = ConfigPaths::from_dir(dir.path());
    fs::write(
        &paths.config_file,
        "[launcher]\nnote_dirs = \"/private/fixture-vault\"\n",
    )
    .expect("config");
    let store = ConfigStore::load_or_default(&paths);
    assert!(
        !store
            .last_error()
            .expect("wrong type")
            .contains("fixture-vault")
    );
}

#[test]
fn test_launcher_note_dirs_opt_in_and_validation() {
    // Opt-in by default: empty note_dirs.
    assert!(Config::default().launcher.note_dirs.is_empty());

    let valid: Config = toml::from_str(
        r#"
[launcher]
note_dirs = ["/home/user/notes", "/home/user/work/journal"]
"#,
    )
    .expect("valid note_dirs must parse");
    assert_eq!(
        valid.launcher.note_dirs,
        vec![
            PathBuf::from("/home/user/notes"),
            PathBuf::from("/home/user/work/journal"),
        ]
    );

    let too_many = format!(
        "[launcher]\nnote_dirs = [{}]\n",
        (0..17)
            .map(|i| format!("\"/home/user/n{i}\""))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let too_long = format!("[launcher]\nnote_dirs = [\"/{}\"]\n", "a".repeat(4096));

    for invalid_toml in [
        // Root `/` rejected
        "[launcher]\nnote_dirs = [\"/\"]\n",
        // Empty string
        "[launcher]\nnote_dirs = [\"\"]\n",
        // Relative path
        "[launcher]\nnote_dirs = [\"notes/work\"]\n",
        // Parent traversal, dot segment, double slash, trailing slash
        "[launcher]\nnote_dirs = [\"/home/user/../etc\"]\n",
        "[launcher]\nnote_dirs = [\"/home/./notes\"]\n",
        "[launcher]\nnote_dirs = [\"/home//notes\"]\n",
        "[launcher]\nnote_dirs = [\"/home/user/notes/\"]\n",
        // Control characters
        "[launcher]\nnote_dirs = [\"/home/user/no\\ntes\"]\n",
        // Duplicates
        "[launcher]\nnote_dirs = [\"/home/user/notes\", \"/home/user/notes\"]\n",
        too_many.as_str(),
        too_long.as_str(),
    ] {
        assert!(
            toml::from_str::<Config>(invalid_toml).is_err(),
            "invalid note_dirs config must be rejected:\n{invalid_toml}"
        );
    }

    // Privacy: parse errors on invalid note_dirs must never echo the configured folder path
    // into ConfigStore::last_error() (which flows into daemon logs and StatusReport.last_error).
    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());
    let private_sentinel = "super-secret-journal-folder";
    fs::write(
        &paths.config_file,
        format!("[launcher]\nnote_dirs = [\"/home/alice/{private_sentinel}/\"]\n"),
    )
    .expect("write invalid note_dirs config");
    let mut store = ConfigStore::load_or_default(&paths);
    let err_initial = store
        .last_error()
        .expect("invalid initial note_dirs must record last_error");
    assert!(
        !err_initial.contains(private_sentinel),
        "initial ConfigError leaked note_dirs path: {err_initial}"
    );
    let reload_err = store
        .reload()
        .expect_err("reloading invalid note_dirs must fail");
    let err_reload = reload_err.to_string();
    assert!(
        !err_reload.contains(private_sentinel),
        "reload ConfigError leaked note_dirs path: {err_reload}"
    );
    assert!(
        !store
            .last_error()
            .expect("last_error must remain set")
            .contains(private_sentinel),
        "store.last_error() leaked note_dirs path"
    );
}

#[test]
fn agents_errors_never_echo_the_configured_command() {
    for invalid in [
        "command = '/home/private-folder/herdr-core events'",
        "command = ['', 'private-folder']",
        "command = [\"private-folder\\n\"]",
        "focus = '/home/private-folder/herdr-app do'",
        "focus = [['private-folder']]",
    ] {
        let err = toml::from_str::<Config>(&format!("[agents]\n{invalid}"))
            .expect_err("invalid agents config");
        assert!(!err.message().contains("private-folder"), "{invalid}");
    }
}

#[test]
fn capture_defaults_work_and_errors_never_echo_private_values() {
    let default: Config = toml::from_str("").expect("default");
    assert_eq!(default.capture.card_timeout_ms, 6000);
    let shipped: Config =
        toml::from_str(include_str!("../../../config/config.toml")).expect("shipped config");
    assert_eq!(shipped.capture, default.capture);
    for invalid in [
        "screenshot_dir = 'private-folder'",
        "recording_dir = '/home/private-folder/../x'",
        "recording_dir = ['private-folder']",
        "editor = 'private-folder --open'",
        "editor = ['', 'private-folder']",
        "ocr = [\"private-folder\\n\"]",
        "card_timeout_ms = 5",
        "audio_source = 'private-folder'",
    ] {
        let err = toml::from_str::<Config>(&format!("[capture]\n{invalid}"))
            .expect_err("invalid capture config");
        assert!(!err.message().contains("private-folder"), "{invalid}");
    }
}

#[test]
fn ember_slim_is_explicit_and_preserves_sidebar_settings() {
    let old: Config = toml::from_str("[bar]\nwidth=39").expect("read existing config");
    assert!(!old.bar.ember());
    assert!(!old.bar.auto_hide);
    assert!(old.bar.weather.is_none());
    let configured: Config = toml::from_str(
        r#"[bar]
layout = "ember-slim"
auto_hide = true
width = 39
weather = { city = "Test", latitude = 12.35, longitude = -4.25 }
"#,
    )
    .expect("read optional bottom layout");
    assert!(configured.bar.ember());
    assert!(configured.bar.auto_hide);
    assert_eq!(configured.bar.clamped_width(), 39);
    let restored: Config = toml::from_str(&toml::to_string(&configured).expect("serialize layout"))
        .expect("roundtrip layout");
    assert_eq!(restored.bar, configured.bar);
    assert!(toml::from_str::<Config>("[bar]\nlayout='unknown'").is_err());
}
