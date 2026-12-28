use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use rusti_core::config::{ConfigPaths, ConfigStore, GroupConfig, ModuleId, ThemeConfig};
use rusti_ui::bar::{clamp_dock_icon_size, resolve_section_modules};
use rusti_ui::css::{
    DEFAULT_BAR_CSS, StyleManager, WATCH_DEBOUNCE_DURATION, load_style_bundle,
    native_blur_css_for_gtk_minor, run_config_watcher, run_trailing_debounce,
};
use rusti_ui::model::any_metrics_visible;
use tempfile::TempDir;
use tokio::sync::watch;

#[test]
fn test_style_bundle_combines_theme_and_user_css_and_handles_missing_user_css() {
    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());
    let theme = ThemeConfig {
        accent: "#89b4fa".to_owned(),
        ..ThemeConfig::default()
    };

    // Missing style.css must succeed using theme tokens + built-in minimal default stylesheet.
    let default_bundle =
        load_style_bundle(&paths, &theme).expect("missing style.css should fall back to defaults");
    assert!(!default_bundle.has_user_css());
    assert!(default_bundle.user_css().is_none());

    let default_css = default_bundle.combined_css();
    assert!(
        default_css.contains("@define-color rusti_bg "),
        "missing @define-color rusti_bg in default bundle"
    );
    assert!(
        default_css.contains("@define-color rusti_accent #89b4fa;"),
        "missing configured accent token in default bundle"
    );
    assert!(
        default_css.contains(".rusti-bar .workspace"),
        "missing built-in default workspace rules"
    );
    assert!(
        default_css.contains(".rusti-bar .dock-item"),
        "missing built-in default dock rules"
    );
    assert!(!DEFAULT_BAR_CSS.trim().is_empty());

    // Custom bar opacity rendering should reflect clamped opacity values.
    let custom_opacity_css = default_bundle.css_with_bar_opacity(0.9);
    assert!(
        custom_opacity_css.contains("alpha(@rusti_bg, 0.900)"),
        "expected opacity 0.900 in rendered CSS:\n{custom_opacity_css}"
    );

    // Present style.css must come strictly after the generated @define-color block and defaults.
    let user_css = "/* user-override */\n.rusti-bar .workspace.focused { color: @rusti_accent; }\n";
    fs::write(&paths.style_file, user_css).expect("write user style.css");

    let combined_bundle =
        load_style_bundle(&paths, &theme).expect("present style.css should load cleanly");
    assert!(combined_bundle.has_user_css());
    assert_eq!(combined_bundle.user_css(), Some(user_css));

    let combined = combined_bundle.combined_css();
    let define_pos = combined
        .find("@define-color rusti_bg")
        .expect("combined CSS must contain @define-color block");
    let user_pos = combined
        .find("/* user-override */")
        .expect("combined CSS must contain user style.css");
    assert!(
        define_pos < user_pos,
        "generated @define-color block must precede user style.css"
    );
}

#[test]
fn bar_requests_native_blur_before_user_overrides() {
    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());
    let disabled = ".rusti-bar .bar-root { backdrop-filter: none; }";
    fs::write(&paths.style_file, disabled).expect("write blur override");
    let bundle = load_style_bundle(&paths, &ThemeConfig::default()).expect("load style bundle");
    let css = bundle.css_with_bar_opacity(0.72);
    let rule = ".rusti-bar .bar-root { backdrop-filter: blur(12px); }";
    assert_eq!(css.contains(rule), gtk4::minor_version() >= 24);
    assert!(css.ends_with(disabled));
    assert!(css.contains("alpha(@rusti_bg, 0.720)"));
}

#[test]
fn test_default_bar_css_uses_equal_specificity_rusti_bar_selector() {
    assert!(
        !DEFAULT_BAR_CSS.contains("window.rusti-bar"),
        "DEFAULT_BAR_CSS must not use element-qualified window.rusti-bar selector"
    );
    assert!(
        DEFAULT_BAR_CSS.contains(".rusti-bar {"),
        "DEFAULT_BAR_CSS must use .rusti-bar selector so user .rusti-bar overrides win at equal specificity"
    );

    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());
    let theme = ThemeConfig::default();
    let user_override = ".rusti-bar { background-color: alpha(@rusti_bg, 0.72); }\n";
    fs::write(&paths.style_file, user_override).expect("write user override style.css");

    let bundle = load_style_bundle(&paths, &theme).expect("load style bundle");
    let combined = bundle.combined_css();
    let default_bar_pos = combined
        .find("background-color: alpha(@rusti_bg, 0.750);")
        .expect("default .rusti-bar background rule missing");
    let user_bar_pos = combined
        .find("background-color: alpha(@rusti_bg, 0.72);")
        .expect("user .rusti-bar background override missing");
    assert!(
        default_bar_pos < user_bar_pos,
        "built-in .rusti-bar rule must precede user .rusti-bar override"
    );
}

#[test]
fn test_style_reload_rejects_empty_and_whitespace_only_css_after_valid_file() {
    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());
    let theme = ThemeConfig::default();

    let initial_user_css = "/* valid-v1 */\n.rusti-bar { border-right-width: 2px; }\n";
    fs::write(&paths.style_file, initial_user_css).expect("write initial style.css");

    let mut manager = StyleManager::new(
        load_style_bundle(&paths, &theme).expect("load initial valid style bundle"),
    );
    let previous_css = manager.current_css().to_owned();

    // 0-byte truncated style.css on reload must return Err and preserve previous valid CSS.
    fs::write(&paths.style_file, "").expect("truncate style.css to 0 bytes");
    let empty_err = manager
        .reload(&paths, &theme)
        .expect_err("empty style.css on reload must fail");
    assert!(
        empty_err.contains("empty"),
        "expected empty-file error message, got: {empty_err}"
    );
    assert_eq!(manager.current_css(), previous_css);
    assert!(manager.last_error().is_some());

    // Whitespace-only style.css on reload must also return Err and preserve previous valid CSS.
    fs::write(&paths.style_file, "   \n\t  \n").expect("write whitespace-only style.css");
    let ws_err = manager
        .reload(&paths, &theme)
        .expect_err("whitespace-only style.css on reload must fail");
    assert!(
        ws_err.contains("empty"),
        "expected empty-file error message, got: {ws_err}"
    );
    assert_eq!(manager.current_css(), previous_css);
    assert!(manager.last_error().is_some());

    // Restoring valid CSS recovers cleanly and clears last_error.
    let recovered = "/* recovered-v2 */\n.rusti-bar { border-right-width: 3px; }\n";
    fs::write(&paths.style_file, recovered).expect("write recovered style.css");
    let changed = manager
        .reload(&paths, &theme)
        .expect("valid recovered style.css should reload");
    assert!(changed);
    assert!(manager.current_css().contains("/* recovered-v2 */"));
    assert!(manager.last_error().is_none());
}

#[test]
fn test_empty_style_css_at_startup_still_allows_theme_reloads_and_removal() {
    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());
    let initial_theme = ThemeConfig {
        accent: "#7aa2f7".to_owned(),
        ..ThemeConfig::default()
    };

    // Empty style.css present at daemon startup must not poison future theme reloads.
    fs::write(&paths.style_file, "").expect("create empty style.css");
    let mut manager = StyleManager::load_or_default(&paths, &initial_theme);
    assert!(manager.last_error().is_none());

    let updated_theme = ThemeConfig {
        accent: "#a6e3a1".to_owned(),
        ..ThemeConfig::default()
    };
    let changed = manager
        .reload(&paths, &updated_theme)
        .expect("theme reload with startup-empty style.css must succeed");
    assert!(changed);
    assert!(
        manager
            .current_css()
            .contains("@define-color rusti_accent #a6e3a1;")
    );
    assert!(manager.last_error().is_none());

    // Removing a style.css that never contained non-blank CSS must also not block reload.
    fs::remove_file(&paths.style_file).expect("remove empty style.css");
    let third_theme = ThemeConfig {
        accent: "#f9e2af".to_owned(),
        ..ThemeConfig::default()
    };
    let changed = manager
        .reload(&paths, &third_theme)
        .expect("removing never-non-blank style.css must allow theme reload");
    assert!(changed);
    assert!(
        manager
            .current_css()
            .contains("@define-color rusti_accent #f9e2af;")
    );
    assert!(manager.last_error().is_none());
}

#[test]
fn test_touching_empty_style_css_does_not_block_subsequent_theme_reloads() {
    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());
    let initial_theme = ThemeConfig {
        accent: "#7aa2f7".to_owned(),
        ..ThemeConfig::default()
    };

    // Start with no style.css at all.
    let mut manager = StyleManager::load_or_default(&paths, &initial_theme);
    assert!(manager.last_error().is_none());

    // Touch an empty style.css and reload once.
    fs::write(&paths.style_file, "").expect("touch empty style.css");
    let changed = manager
        .reload(&paths, &initial_theme)
        .expect("first reload after touching empty style.css should succeed");
    assert!(!changed);
    assert!(manager.last_error().is_none());

    // Subsequent theme change while style.css is still empty must succeed.
    let updated_theme = ThemeConfig {
        accent: "#cba6f7".to_owned(),
        ..ThemeConfig::default()
    };
    let changed = manager
        .reload(&paths, &updated_theme)
        .expect("theme reload after touching empty style.css must succeed");
    assert!(changed);
    assert!(
        manager
            .current_css()
            .contains("@define-color rusti_accent #cba6f7;")
    );
    assert!(manager.last_error().is_none());

    // Once real non-blank CSS is loaded, later truncation to empty IS rejected.
    fs::write(
        &paths.style_file,
        "/* real-override */\n.rusti-bar { padding: 4px; }\n",
    )
    .expect("write non-blank style.css");
    assert!(
        manager
            .reload(&paths, &updated_theme)
            .expect("loading non-blank style.css should succeed")
    );
    let active_with_user_css = manager.current_css().to_owned();

    fs::write(&paths.style_file, "   \n").expect("truncate non-blank style.css to whitespace");
    assert!(
        manager.reload(&paths, &updated_theme).is_err(),
        "truncating previously non-blank style.css must still fail reload"
    );
    assert_eq!(manager.current_css(), active_with_user_css);
    assert!(manager.last_error().is_some());
}

#[test]
fn test_style_reload_with_validator_preserves_previous_css_on_malformed_css() {
    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());
    let theme = ThemeConfig::default();

    let initial_user_css = "/* valid-initial */\n.rusti-bar { padding: 2px; }\n";
    fs::write(&paths.style_file, initial_user_css).expect("write initial style.css");

    let mut manager =
        StyleManager::new(load_style_bundle(&paths, &theme).expect("load initial style bundle"));
    let previous_css = manager.current_css().to_owned();

    let reject_broken_value = |css: &str| {
        if css.contains("background-color: ;") {
            Err("CSS parse error at line 1: expected valid color".to_owned())
        } else {
            Ok(())
        }
    };

    // Malformed CSS rejected by validator must return Err, record last_error, and keep previous CSS.
    fs::write(&paths.style_file, ".rusti-bar { background-color: ; }\n")
        .expect("write malformed style.css");
    let err = manager
        .reload_with_validator(&paths, &theme, reject_broken_value)
        .expect_err("malformed CSS must be rejected by validator");
    assert!(err.contains("CSS parse error"));
    assert_eq!(manager.current_css(), previous_css);
    assert_eq!(manager.last_error(), Some(err.as_str()));

    // Fixing style.css passes validation, updates active CSS, and clears last_error.
    fs::write(
        &paths.style_file,
        "/* valid-fixed */\n.rusti-bar { background-color: alpha(@rusti_bg, 0.72); }\n",
    )
    .expect("write fixed style.css");
    let changed = manager
        .reload_with_validator(&paths, &theme, reject_broken_value)
        .expect("valid CSS should pass validation and reload");
    assert!(changed);
    assert!(manager.current_css().contains("/* valid-fixed */"));
    assert!(manager.last_error().is_none());
}

#[test]
fn test_style_reload_keeps_previous_css_on_unreadable_file() {
    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());
    let theme = ThemeConfig::default();

    let initial_user_css = "/* initial-valid */\n.rusti-bar { border-right-width: 2px; }\n";
    fs::write(&paths.style_file, initial_user_css).expect("write initial style.css");

    let initial_bundle = load_style_bundle(&paths, &theme).expect("load initial style bundle");
    let mut manager = StyleManager::new(initial_bundle);
    let previous_css = manager.current_css().to_owned();
    assert!(previous_css.contains("/* initial-valid */"));
    assert!(manager.last_error().is_none());

    // Unchanged reload returns Ok(false).
    let changed = manager
        .reload(&paths, &theme)
        .expect("unchanged reload should succeed");
    assert!(!changed);
    assert_eq!(manager.current_css(), previous_css);
    assert!(manager.last_error().is_none());

    // Permission-denied style.css (mode 000) must fail reload and preserve previous CSS
    // when enforced by the OS (skipped only if running as root where mode 000 is readable).
    fs::set_permissions(&paths.style_file, fs::Permissions::from_mode(0o000))
        .expect("chmod 000 style.css");
    if fs::read_to_string(&paths.style_file).is_err() {
        assert!(
            manager.reload(&paths, &theme).is_err(),
            "unreadable mode-000 style.css must fail reload"
        );
        assert_eq!(manager.current_css(), previous_css);
        assert!(manager.last_error().is_some());
    }
    fs::set_permissions(&paths.style_file, fs::Permissions::from_mode(0o644))
        .expect("restore style.css permissions");

    // Invalid UTF-8 bytes make style.css unreadable as text -> must fail & preserve previous CSS.
    fs::write(&paths.style_file, [0xff_u8, 0xfe, 0xfd]).expect("write invalid UTF-8 style.css");
    assert!(
        manager.reload(&paths, &theme).is_err(),
        "invalid UTF-8 style.css must fail reload"
    );
    assert_eq!(manager.current_css(), previous_css);
    assert!(manager.last_error().is_some());

    // Replacing style.css with a directory is unreadable even under privileged users -> Err.
    fs::remove_file(&paths.style_file).expect("remove style.css");
    fs::create_dir(&paths.style_file).expect("create directory at style.css path");
    assert!(
        manager.reload(&paths, &theme).is_err(),
        "directory at style.css path must fail reload"
    );
    assert_eq!(manager.current_css(), previous_css);
    assert!(manager.last_error().is_some());

    // Removing previously loaded style.css entirely (missing-after-loaded) -> Err & preserve CSS.
    fs::remove_dir(&paths.style_file).expect("remove style.css directory");
    assert!(
        manager.reload(&paths, &theme).is_err(),
        "vanished previously loaded style.css must fail reload"
    );
    assert_eq!(manager.current_css(), previous_css);
    assert!(manager.last_error().is_some());

    // Invalid directory path after valid load -> Err & preserve previous CSS.
    let invalid_paths = ConfigPaths::from_dir(dir.path().join("does-not-exist"));
    assert!(
        manager.reload(&invalid_paths, &theme).is_err(),
        "missing style.css at invalid path must fail reload"
    );
    assert_eq!(manager.current_css(), previous_css);
    assert!(manager.last_error().is_some());

    // Restoring a valid updated style.css succeeds, updates CSS, and clears last_error.
    let updated_user_css = "/* recovered-valid */\n.rusti-bar { border-right-width: 3px; }\n";
    fs::write(&paths.style_file, updated_user_css).expect("write recovered style.css");
    let changed = manager
        .reload(&paths, &theme)
        .expect("recovered style.css reload should succeed");
    assert!(changed);
    assert!(manager.current_css().contains("/* recovered-valid */"));
    assert!(!manager.current_css().contains("/* initial-valid */"));
    assert!(manager.last_error().is_none());
}

#[tokio::test]
async fn test_trailing_debounce_coalesces_burst_and_waits_for_quiet_window() {
    let (raw_tx, raw_rx) = async_channel::bounded::<()>(16);
    let (out_tx, out_rx) = async_channel::bounded::<()>(16);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let debounce = Duration::from_millis(150);
    let task = tokio::spawn(run_trailing_debounce(raw_rx, out_tx, debounce, shutdown_rx));

    // Send 3 events spaced 40 ms apart; trailing edge should reset each time.
    raw_tx.send(()).await.expect("send tick 1");
    tokio::time::sleep(Duration::from_millis(40)).await;
    raw_tx.send(()).await.expect("send tick 2");
    tokio::time::sleep(Duration::from_millis(40)).await;
    let last_event_at = Instant::now();
    raw_tx.send(()).await.expect("send tick 3");

    // Must not fire prematurely before 150 ms after the final event.
    assert!(
        tokio::time::timeout(Duration::from_millis(80), out_rx.recv())
            .await
            .is_err(),
        "trailing debounce fired too early before quiet window elapsed"
    );

    // Must fire exactly once once the quiet window completes.
    tokio::time::timeout(Duration::from_millis(300), out_rx.recv())
        .await
        .expect("expected coalesced reload event after quiet window")
        .expect("output channel closed unexpectedly");
    assert!(
        last_event_at.elapsed() >= Duration::from_millis(135),
        "trailing debounce emitted earlier than quiet window ({:?})",
        last_event_at.elapsed()
    );

    // No duplicate emission should follow.
    assert!(
        tokio::time::timeout(Duration::from_millis(120), out_rx.recv())
            .await
            .is_err(),
        "burst should coalesce into a single reload emission"
    );

    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("debounce task should shut down promptly")
        .expect("debounce task panicked");
}

#[tokio::test]
async fn test_config_watcher_settles_truncate_then_write_and_ignores_unrelated_files() {
    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());

    fs::write(&paths.config_file, "[bar]\nwidth = 36\n").expect("write initial config.toml");
    fs::write(&paths.style_file, "/* v1 */\n.rusti-bar { opacity: 1; }\n")
        .expect("write initial style.css");

    let mut config_store = ConfigStore::load_or_default(&paths);
    let mut style_manager = StyleManager::new(
        load_style_bundle(&paths, config_store.theme()).expect("initial style bundle"),
    );

    let (reload_tx, reload_rx) = async_channel::bounded::<()>(16);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let watcher_paths = paths.clone();
    let watcher_task = tokio::spawn(async move {
        run_config_watcher(
            watcher_paths,
            reload_tx,
            WATCH_DEBOUNCE_DURATION,
            shutdown_rx,
        )
        .await
    });

    // Give inotify watch a brief moment to register before mutating files.
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Unrelated files in the config directory must not trigger reloads.
    fs::write(dir.path().join(".config.toml.swp"), "swap").expect("write swap file");
    fs::write(dir.path().join("README.md"), "ignored").expect("write unrelated file");
    assert!(
        tokio::time::timeout(Duration::from_millis(250), reload_rx.recv())
            .await
            .is_err(),
        "unrelated files must not trigger config reload"
    );

    // Simulate an editor truncate-then-write on config.toml and style.css within the 150ms window.
    {
        let file = OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&paths.config_file)
            .expect("truncate config.toml");
        file.sync_all().expect("sync truncated config.toml");
    }
    tokio::time::sleep(Duration::from_millis(40)).await;
    {
        let mut file = OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&paths.config_file)
            .expect("reopen config.toml for write");
        file.write_all(b"[bar]\nwidth = 44\n")
            .expect("write settled config.toml");
        file.flush().expect("flush config.toml");
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    fs::write(
        &paths.style_file,
        "/* v2-settled */\n.rusti-bar { opacity: 1; }\n",
    )
    .expect("write settled style.css");

    // Wait for the single settled trailing-edge reload notification.
    tokio::time::timeout(Duration::from_secs(2), reload_rx.recv())
        .await
        .expect("expected watcher reload signal after truncate-then-write settled")
        .expect("reload channel closed unexpectedly");

    let cfg_changed = config_store
        .reload()
        .expect("settled config.toml should reload without empty-file error");
    assert!(cfg_changed);
    assert_eq!(config_store.config().bar.width, 44);
    assert!(config_store.last_error().is_none());

    let css_changed = style_manager
        .reload(&paths, config_store.theme())
        .expect("settled style.css should reload cleanly");
    assert!(css_changed);
    assert!(style_manager.current_css().contains("/* v2-settled */"));
    assert!(style_manager.last_error().is_none());

    // No spurious follow-up tick should occur from reading our own files.
    assert!(
        tokio::time::timeout(Duration::from_millis(250), reload_rx.recv())
            .await
            .is_err(),
        "reading config files during reload must not retrigger watcher"
    );

    let _ = shutdown_tx.send(true);
    let watcher_res = tokio::time::timeout(Duration::from_secs(1), watcher_task)
        .await
        .expect("watcher task should stop promptly on shutdown")
        .expect("watcher task panicked");
    assert!(
        watcher_res.is_ok(),
        "watcher returned error: {watcher_res:?}"
    );
}

#[test]
fn test_bar_group_resolution_skips_unknown_and_recursive_groups_and_clamps_icon_size() {
    let groups = vec![
        GroupConfig {
            id: "self_loop".to_owned(),
            modules: vec![ModuleId::Group("self_loop".to_owned()), ModuleId::Clock],
            collapsed: false,
        },
        GroupConfig {
            id: "nested".to_owned(),
            modules: vec![
                ModuleId::Workspaces,
                ModuleId::Group("self_loop".to_owned()),
            ],
            collapsed: false,
        },
        GroupConfig {
            id: "valid".to_owned(),
            modules: vec![ModuleId::Dock, ModuleId::Status],
            collapsed: false,
        },
    ];

    let input = vec![
        ModuleId::Group("unknown".to_owned()),
        ModuleId::Group("self_loop".to_owned()),
        ModuleId::Group("nested".to_owned()),
        ModuleId::Group("valid".to_owned()),
        ModuleId::Tray,
    ];

    let resolved = resolve_section_modules(&input, &groups);
    assert_eq!(
        resolved,
        vec![
            ModuleId::Clock,
            ModuleId::Workspaces,
            ModuleId::Dock,
            ModuleId::Status,
            ModuleId::Tray,
        ]
    );

    assert_eq!(clamp_dock_icon_size(-10), 12);
    assert_eq!(clamp_dock_icon_size(0), 12);
    assert_eq!(clamp_dock_icon_size(12), 12);
    assert_eq!(clamp_dock_icon_size(18), 18);
    assert_eq!(clamp_dock_icon_size(64), 64);
    assert_eq!(clamp_dock_icon_size(200), 64);
}

#[test]
fn test_default_bar_css_and_repo_style_css_keep_width_stable_and_honor_config_tokens() {
    assert!(
        !DEFAULT_BAR_CSS.contains("border-left:") && !DEFAULT_BAR_CSS.contains("border-right:"),
        "DEFAULT_BAR_CSS must use inset box-shadow instead of horizontal borders that shift bar width"
    );
    assert!(
        DEFAULT_BAR_CSS.contains("box-shadow: inset -1px 0 0 alpha(@rusti_border, 0.85);"),
        "DEFAULT_BAR_CSS should draw the right bar edge via inset box-shadow"
    );
    assert!(
        DEFAULT_BAR_CSS.contains("box-shadow: inset 2px 0 0 @rusti_accent;"),
        "DEFAULT_BAR_CSS should draw the focused dock indicator via inset box-shadow"
    );

    let repo_config_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("config");
    let repo_paths = ConfigPaths::from_dir(&repo_config_dir);
    let repo_style =
        fs::read_to_string(&repo_paths.style_file).expect("read repo config/style.css");

    assert!(
        !repo_style.contains("border-left:") && !repo_style.contains("border-right:"),
        "config/style.css must not use horizontal borders that widen the bar or shift exclusive zone:\n{repo_style}"
    );
    assert!(
        repo_style.contains("box-shadow: inset -1px 0 0 alpha(@rusti_border, 0.85);"),
        "config/style.css should use inset box-shadow on .rusti-bar"
    );
    assert!(
        repo_style.contains("box-shadow: inset 2px 0 0 @rusti_accent;"),
        "config/style.css should use inset box-shadow on .dock-item.focused"
    );
    assert!(
        !repo_style.contains("background-color: alpha(@rusti_bg,"),
        "config/style.css must not hard-code .rusti-bar background-color over config.toml [bar] opacity"
    );
    assert!(
        !repo_style.contains("font-family:"),
        "config/style.css must not hard-code font-family over theme.toml font_clock/font_ui"
    );
    assert!(
        repo_style.contains("font-feature-settings: \"lnum\", \"tnum\";"),
        "config/style.css must keep lining/tabular clock numerals"
    );

    let store = ConfigStore::load_or_default(&repo_paths);
    assert!(store.last_error().is_none());
    assert!((store.config().bar.opacity - 0.72).abs() < f64::EPSILON);
    assert_eq!(store.theme().font_clock, "EB Garamond");

    let bundle = load_style_bundle(&repo_paths, store.theme()).expect("load repo style bundle");
    let rendered = bundle.css_with_bar_opacity(store.config().bar.opacity);
    assert!(rendered.contains("background-color: alpha(@rusti_bg, 0.720);"));
    assert!(rendered.contains("font-family: \"EB Garamond\", serif;"));

    // Customizing opacity in config.toml and font_clock in theme.toml takes effect without being overridden.
    let custom_theme = ThemeConfig {
        font_clock: "Newsreader".to_owned(),
        ..store.theme().clone()
    };
    let custom_bundle =
        load_style_bundle(&repo_paths, &custom_theme).expect("load custom theme bundle");
    let custom_rendered = custom_bundle.css_with_bar_opacity(0.55);
    assert!(custom_rendered.contains("background-color: alpha(@rusti_bg, 0.550);"));
    assert!(custom_rendered.contains("font-family: \"Newsreader\", serif;"));
    assert!(!custom_rendered.contains("EB Garamond"));
    assert!(custom_rendered.contains(".rusti-desktop-widgets .ext-time, .rusti-bar .clock {"));
}

#[test]
fn test_default_bar_css_includes_compact_m2_rules_without_invalid_gtk_properties() {
    for selector in [
        ".rusti-bar .clock-btn",
        ".rusti-bar .bar-group",
        ".rusti-bar .group-toggle",
        ".rusti-bar .status-module",
        ".rusti-bar .status-btn",
        ".rusti-bar .status-battery-label",
        ".rusti-bar .pill-btn",
        ".rusti-bar .pill-btn.pill-active",
        ".rusti-bar .tray",
        ".rusti-bar .tray-btn",
        ".rusti-bar .metrics-box",
        ".rusti-bar .metrics-label",
    ] {
        assert!(
            DEFAULT_BAR_CSS.contains(selector),
            "DEFAULT_BAR_CSS missing M2 selector: {selector}"
        );
    }

    assert!(
        !DEFAULT_BAR_CSS.contains("max-width:"),
        "DEFAULT_BAR_CSS must not use unsupported GTK4 CSS property `max-width`"
    );
    assert!(
        !DEFAULT_BAR_CSS.contains("border-left:") && !DEFAULT_BAR_CSS.contains("border-right:"),
        "DEFAULT_BAR_CSS must not use horizontal borders that widen the 36 px bar"
    );
    assert!(
        DEFAULT_BAR_CSS.contains("box-shadow: inset 2px 0 0 @rusti_accent;"),
        "DEFAULT_BAR_CSS should draw active pill/dock highlights via inset box-shadow"
    );
}

#[test]
fn bar_hover_does_not_mask_focus_or_urgent_state() {
    for sheet in [DEFAULT_BAR_CSS, include_str!("../../../config/style.css")] {
        let at = |selector: &str| sheet.find(selector).expect(selector);
        assert!(at(".workspace.active {") < at(".workspace:hover {"));
        assert!(at(".workspace:hover {") < at(".workspace.focused {"));
        assert!(at(".workspace.focused {") < at(".workspace.urgent {"));
        assert!(at(".dock-item.running {") < at(".dock-item.multi-window {"));
        assert!(at(".dock-item.multi-window {") < at(".dock-item:hover {"));
        assert!(at(".dock-item:hover {") < at(".dock-item.focused {"));
        for selector in [
            ".workspace.focused {",
            ".workspace.urgent {",
            ".dock-item.running {",
            ".dock-item.multi-window {",
        ] {
            let rule = sheet[at(selector)..].split('}').next().expect("CSS rule");
            assert!(rule.contains("box-shadow: inset"), "{rule}");
        }
    }
}

#[test]
fn test_m2_default_css_keeps_bar_width_stable_and_equal_specificity() {
    let repo_config_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("config");
    let repo_paths = ConfigPaths::from_dir(&repo_config_dir);
    let repo_style =
        fs::read_to_string(&repo_paths.style_file).expect("read repo config/style.css");

    for (label, css) in [
        ("DEFAULT_BAR_CSS", DEFAULT_BAR_CSS),
        ("config/style.css", repo_style.as_str()),
    ] {
        // Horizontal borders shift bar width and exclusive zone; never emit them.
        for forbidden_prop in [
            "border-left:",
            "border-right:",
            "border-left-width:",
            "border-right-width:",
            "max-width:",
            "max-height:",
        ] {
            assert!(
                !css.contains(forbidden_prop),
                "{label} must not contain `{forbidden_prop}`"
            );
        }

        // Preserve equal-specificity class selectors (never element-qualified root selectors).
        for forbidden_selector in [
            "window.rusti-bar",
            "window.rusti-popup",
            "window.rusti-popup-backdrop",
            "window.rusti-osd",
            "popover.rusti-tray-menu",
            "popover.rusti-dock-menu",
        ] {
            assert!(
                !css.contains(forbidden_selector),
                "{label} must not use element-qualified selector `{forbidden_selector}`"
            );
        }
    }

    // Verify all M2 popup, backdrop, OSD, tray, and dock menu selectors exist in DEFAULT_BAR_CSS.
    for selector in [
        ".rusti-popup-backdrop",
        ".rusti-popup",
        ".rusti-control-center",
        ".rusti-calendar",
        ".rusti-widget-dashboard",
        ".wd-warning-banner",
        ".wd-meter-bar",
        ".custom-widget.state-warning",
        ".custom-widget.state-critical",
        ".custom-widget.state-stale",
        ".custom-widget.state-unavailable",
        ".rusti-osd",
        ".rusti-tray-menu",
        ".rusti-dock-menu",
        ".dock-menu-item",
        ".dock-item.multi-window",
        ".dock-count-badge",
        ".dock-window-item",
        ".dock-window-item.focused",
        ".dock-window-item.urgent",
        ".dock-item.dragging",
        ".rusti-bar .dock.dock-dragging .dock-item.drop-before",
        ".rusti-bar .dock.dock-dragging .dock-item.drop-after",
        ".dock-item.missing-desktop",
        ".cc-toggle",
        ".cc-slider",
        ".cc-session-btn",
        ".cc-session-btn.confirm-armed",
        ".osd-pill",
        ".osd-progress",
        ".tray-menu-item",
    ] {
        assert!(
            DEFAULT_BAR_CSS.contains(selector),
            "DEFAULT_BAR_CSS missing M2 popup/OSD selector: {selector}"
        );
    }

    // Verify repo config/config.toml includes [services] and calm collapsed end-groups.
    let store = ConfigStore::load_or_default(&repo_paths);
    assert!(
        store.last_error().is_none(),
        "repo config/config.toml failed to load: {:?}",
        store.last_error()
    );
    let cfg = store.config();
    assert_eq!(
        cfg.bar.end,
        vec![
            ModuleId::Group("tray".to_owned()),
            ModuleId::Group("system".to_owned()),
            ModuleId::Status,
        ]
    );
    assert_eq!(cfg.bar.groups.len(), 2);
    assert_eq!(cfg.bar.groups[0].id, "tray");
    assert_eq!(
        cfg.bar.groups[0].modules,
        vec![ModuleId::Notifications, ModuleId::Tray]
    );
    assert!(cfg.bar.groups[0].collapsed);
    assert_eq!(cfg.bar.groups[1].id, "system");
    assert_eq!(
        cfg.bar.groups[1].modules,
        vec![ModuleId::LidAwake, ModuleId::System]
    );
    assert!(cfg.bar.groups[1].collapsed);
    assert!(
        !any_metrics_visible(&cfg.bar, &std::collections::HashMap::new()),
        "default config must keep metrics paused while group:system starts collapsed"
    );
    assert_eq!(cfg.services.metrics_interval_secs, 4);
    assert_eq!(cfg.services.osd_timeout_ms, 1800);
    assert_eq!(cfg.services.max_volume_percent, 100);
}

#[test]
fn gtk_parses_notification_styles_without_a_display() {
    // GTK's native CSS parser needs no display. Use the same GI runtime as the
    // headless gate, not gtk4-rs constructors which require gtk::init().
    let dir = TempDir::new().expect("CSS directory");
    let sheet = dir.path().join("combined.css");
    let bundle = load_style_bundle(&ConfigPaths::from_dir(dir.path()), &ThemeConfig::default())
        .expect("styles");
    fs::write(&sheet, bundle.combined_css()).expect("test stylesheet");
    let parse = |path: &std::path::Path| {
        std::process::Command::new("/usr/bin/python3")
            .args([
                "-I",
                "-c",
                r#"
import gi, sys
gi.require_version('Gtk','4.0')
from gi.repository import Gtk
provider = Gtk.CssProvider()
errors = []
provider.connect('parsing-error', lambda p,s,e: errors.append(str(e)))
provider.load_from_path(sys.argv[1])
sys.exit('\n'.join(errors) if errors else 0)
"#,
            ])
            .arg(path)
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
            .output()
            .expect("Python with GTK4 introspection")
    };
    let result = parse(&sheet);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    fs::write(&sheet, ".notification-card { bad-property: xyz; }").expect("negative control");
    assert!(!parse(&sheet).status.success());
}

#[test]
fn popup_and_launcher_blur_applies_only_to_panels_not_backdrop_and_allows_user_override() {
    assert!(
        native_blur_css_for_gtk_minor(22).is_empty(),
        "GTK < 4.24 must not emit unsupported backdrop-filter CSS"
    );
    let blur_24 = native_blur_css_for_gtk_minor(24);
    for expected in [
        ".rusti-bar .bar-root { backdrop-filter: blur(12px); }",
        ".rusti-popup { backdrop-filter: blur(12px); }",
        ".rusti-launcher .palette { backdrop-filter: blur(12px); }",
        ".rusti-osd { backdrop-filter: blur(12px); }",
        ".rusti-notification .notification-card { backdrop-filter: blur(12px); }",
    ] {
        assert!(
            blur_24.contains(expected),
            "missing native blur rule `{expected}` in:\n{blur_24}"
        );
    }

    // Transparent dismissal backdrop and outer transparent layer windows must never blur.
    for forbidden in [
        ".rusti-bar {",
        ".rusti-popup-backdrop",
        ".rusti-control-center",
        ".rusti-calendar",
        ".rusti-osd-surface",
        ".rusti-launcher {",
        ".rusti-notification {",
    ] {
        assert!(
            !blur_24.contains(forbidden),
            "native blur CSS must not target transparent wrapper/backdrop `{forbidden}`"
        );
    }
    // Control Center history cards (.rusti-control-center .notification-card) must not get bare .notification-card blur.
    for line in blur_24.lines() {
        assert!(
            !line.trim_start().starts_with(".notification-card"),
            "notification blur must be scoped to .rusti-notification .notification-card, got: {line}"
        );
    }

    let dir = TempDir::new().expect("create tempdir");
    let paths = ConfigPaths::from_dir(dir.path());
    let user_override = ".rusti-popup { backdrop-filter: none; }\n.rusti-launcher .palette { backdrop-filter: none; }\n";
    fs::write(&paths.style_file, user_override).expect("write user blur override");
    let bundle = load_style_bundle(&paths, &ThemeConfig::default()).expect("load style bundle");

    let css_old = bundle.css_with_bar_opacity_for_gtk_minor(0.75, 22);
    assert!(
        !css_old.contains("backdrop-filter: blur(12px);"),
        "GTK < 4.24 bundle must not include built-in backdrop-filter rules"
    );

    let css_new = bundle.css_with_bar_opacity_for_gtk_minor(0.75, 24);
    let moving = ".ember-stage.in-motion .ember-card { backdrop-filter: none; }";
    assert!(!css_old.contains(moving));
    let glass = css_new
        .find(".ember-card, .ember-menu-body { backdrop-filter: blur(18px); }")
        .expect("settled glass");
    let travel = css_new.find(moving).expect("moving cards");
    let user = css_new.find(user_override).expect("user style");
    assert!(glass < travel && travel < user);
    let builtin_popup = css_new
        .find(".rusti-popup { backdrop-filter: blur(12px); }")
        .expect("built-in popup blur missing on GTK 4.24+");
    let builtin_launcher = css_new
        .find(".rusti-launcher .palette { backdrop-filter: blur(12px); }")
        .expect("built-in launcher blur missing on GTK 4.24+");
    let override_popup = css_new
        .find(".rusti-popup { backdrop-filter: none; }")
        .expect("user popup blur override missing");
    let override_launcher = css_new
        .find(".rusti-launcher .palette { backdrop-filter: none; }")
        .expect("user launcher blur override missing");
    assert!(
        builtin_popup < override_popup && builtin_launcher < override_launcher,
        "built-in blur rules must precede user style.css overrides"
    );
}

fn parse_hex_rgb(hex: &str) -> (f64, f64, f64) {
    let stripped = hex.trim().trim_start_matches('#');
    assert_eq!(stripped.len(), 6, "expected 6-digit hex color, got {hex}");
    let r = u8::from_str_radix(&stripped[0..2], 16).expect("red byte");
    let g = u8::from_str_radix(&stripped[2..4], 16).expect("green byte");
    let b = u8::from_str_radix(&stripped[4..6], 16).expect("blue byte");
    (
        f64::from(r) / 255.0,
        f64::from(g) / 255.0,
        f64::from(b) / 255.0,
    )
}

fn blend_over(fg: (f64, f64, f64), alpha: f64, bg: (f64, f64, f64)) -> (f64, f64, f64) {
    (
        fg.0 * alpha + bg.0 * (1.0 - alpha),
        fg.1 * alpha + bg.1 * (1.0 - alpha),
        fg.2 * alpha + bg.2 * (1.0 - alpha),
    )
}

fn mix_rgb(a: (f64, f64, f64), b: (f64, f64, f64), amount: f64) -> (f64, f64, f64) {
    (
        a.0 * (1.0 - amount) + b.0 * amount,
        a.1 * (1.0 - amount) + b.1 * amount,
        a.2 * (1.0 - amount) + b.2 * amount,
    )
}

fn relative_luminance(rgb: (f64, f64, f64)) -> f64 {
    let lin = |c: f64| {
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(rgb.0) + 0.7152 * lin(rgb.1) + 0.0722 * lin(rgb.2)
}

fn wcag_contrast(a: (f64, f64, f64), b: (f64, f64, f64)) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

fn extract_rule_alpha(css: &str, selector: &str, token: &str) -> f64 {
    let start = css
        .find(selector)
        .unwrap_or_else(|| panic!("missing selector `{selector}`"));
    let block_rest = &css[start..];
    let block_end = block_rest.find('}').expect("closing brace for selector");
    let block = &block_rest[..block_end];
    let prefix = format!("alpha({token},");
    let alpha_start = block
        .find(&prefix)
        .unwrap_or_else(|| panic!("missing `{prefix}` inside `{selector}` block:\n{block}"));
    let after = &block[alpha_start + prefix.len()..];
    let alpha_end = after.find(')').expect("closing paren for alpha(...)");
    after[..alpha_end]
        .trim()
        .parse::<f64>()
        .expect("parse alpha float")
}

#[test]
fn popup_and_launcher_fallback_contrast_stays_readable_on_contrasting_backgrounds_without_blur() {
    let theme = ThemeConfig::default();
    let bg = parse_hex_rgb(&theme.bg);
    let surface = parse_hex_rgb(&theme.surface);
    let fg = parse_hex_rgb(&theme.fg);
    let muted = parse_hex_rgb(&theme.muted);
    let accent = parse_hex_rgb(&theme.accent);
    let launcher_secondary = mix_rgb(muted, fg, 0.26);

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root");
    let style_css = fs::read_to_string(root.join("config/style.css")).expect("read style.css");
    let palette_css = fs::read_to_string(root.join("crates/rusti-ui/src/launcher/palette.css"))
        .expect("read palette.css");

    let default_popup_alpha = extract_rule_alpha(DEFAULT_BAR_CSS, ".rusti-popup {", "@rusti_bg");
    let cc_section_alpha = extract_rule_alpha(
        DEFAULT_BAR_CSS,
        ".rusti-control-center .cc-section {",
        "@rusti_surface",
    );
    let style_popup_alpha = extract_rule_alpha(&style_css, ".rusti-popup {", "@rusti_surface");
    let launcher_alpha =
        extract_rule_alpha(&palette_css, ".rusti-launcher .palette {", "@rusti_surface");

    // Launcher panel and Control Center cards should stay translucent enough for frosted blur
    // to read cleanly rather than stacking to near-opaque (> 0.95).
    assert!(
        (0.84..=0.94).contains(&launcher_alpha),
        "expected balanced launcher translucency in 0.84..=0.94, got {launcher_alpha}"
    );
    let cc_stacked_alpha = 1.0 - (1.0 - style_popup_alpha) * (1.0 - cc_section_alpha);
    assert!(
        cc_stacked_alpha <= 0.95,
        "Control Center .rusti-popup + .cc-section stacked alpha {cc_stacked_alpha:.3} masks blur"
    );
    assert!(
        palette_css.contains(
            ".rusti-launcher .source { min-height: 31px; font-size: 13px; color: mix(@rusti_muted, @rusti_fg, 0.26);"
        ),
        "launcher .source labels must use readable mixed foreground contrast"
    );

    let contrasting_bgs = [("white", (1.0, 1.0, 1.0)), ("black", (0.0, 0.0, 0.0))];
    for (name, backing) in contrasting_bgs {
        let popup_default = blend_over(bg, default_popup_alpha, backing);
        let popup_style = blend_over(surface, style_popup_alpha, backing);
        let cc_section_panel = blend_over(surface, cc_section_alpha, popup_style);
        let launcher_panel = blend_over(surface, launcher_alpha, backing);
        let bar_panel = blend_over(bg, 0.75, backing);

        for (label, panel) in [
            ("default .rusti-popup", popup_default),
            ("style.css .rusti-popup", popup_style),
            ("Control Center .cc-section", cc_section_panel),
            (".rusti-launcher .palette", launcher_panel),
        ] {
            let fg_ratio = wcag_contrast(fg, panel);
            let accent_ratio = wcag_contrast(accent, panel);
            assert!(
                fg_ratio >= 7.0,
                "{label} over {name} without blur has low fg contrast {fg_ratio:.2}:1 (want >= 7.0:1)"
            );
            assert!(
                accent_ratio >= 4.5,
                "{label} over {name} without blur has low accent contrast {accent_ratio:.2}:1 (want >= 4.5:1)"
            );
        }

        let cc_muted_ratio = wcag_contrast(muted, cc_section_panel);
        assert!(
            cc_muted_ratio >= 4.5,
            "Control Center .cc-section muted text over {name} without blur has low contrast {cc_muted_ratio:.2}:1"
        );
        let launcher_sec_ratio = wcag_contrast(launcher_secondary, launcher_panel);
        assert!(
            launcher_sec_ratio >= 4.5,
            "launcher .source/.secondary over {name} without blur has low contrast {launcher_sec_ratio:.2}:1"
        );
        let bar_fg_ratio = wcag_contrast(fg, bar_panel);
        assert!(
            bar_fg_ratio >= 6.5,
            ".rusti-bar over {name} without blur has low fg contrast {bar_fg_ratio:.2}:1"
        );
    }
}
