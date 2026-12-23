use std::fs;
use std::path::Path;

use rusti_core::config::{AnimationConfig, BarConfig, ConfigPaths, ConfigStore};
use rusti_ui::css::DEFAULT_BAR_CSS;
use rusti_ui::motion::{effective_duration_ms, effective_exit_duration_ms, motion_css};

#[test]
fn default_bar_profile_and_stylesheets_preserve_36px_geometry() {
    assert_eq!(BarConfig::default().clamped_width(), 36);

    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root");
    let store = ConfigStore::load_or_default(&ConfigPaths::from_dir(root.join("config")));
    assert!(
        store.last_error().is_none(),
        "default config/config.toml must load cleanly: {:?}",
        store.last_error()
    );
    assert_eq!(
        store.config().bar.clamped_width(),
        36,
        "default config/config.toml bar width must stay 36 logical pixels"
    );

    let style_css = fs::read_to_string(root.join("config/style.css")).expect("config/style.css");
    for (name, css) in [
        ("DEFAULT_BAR_CSS", DEFAULT_BAR_CSS),
        ("config/style.css", style_css.as_str()),
    ] {
        // Outer horizontal borders on .rusti-bar push GTK allocation past 36 px; use inset box-shadow instead.
        assert!(
            !css.contains("border-right:") && !css.contains("border-left:"),
            "{name} must not use outer horizontal borders that widen the 36 px bar"
        );
    }
}

#[test]
fn reduced_motion_matrix_zeroes_durations_and_css_for_all_disable_paths() {
    let default_cfg = AnimationConfig::default();
    assert_eq!(effective_duration_ms(default_cfg, true), 150);
    assert_eq!(effective_exit_duration_ms(default_cfg, true), 120);

    // Host GTK reduced-motion preference (`gtk-enable-animations = false`) overrides config.
    assert_eq!(effective_duration_ms(default_cfg, false), 0);
    assert_eq!(effective_exit_duration_ms(default_cfg, false), 0);

    // Config `enabled = false` disables both durations and generated motion CSS.
    let disabled = AnimationConfig {
        enabled: false,
        ..default_cfg
    };
    assert_eq!(effective_duration_ms(disabled, true), 0);
    assert_eq!(effective_exit_duration_ms(disabled, true), 0);
    assert!(motion_css(disabled).is_empty());

    // Config `intensity = 0` also disables both durations and generated motion CSS.
    let zero_intensity = AnimationConfig {
        intensity: 0,
        ..default_cfg
    };
    assert_eq!(effective_duration_ms(zero_intensity, true), 0);
    assert_eq!(effective_exit_duration_ms(zero_intensity, true), 0);
    assert!(motion_css(zero_intensity).is_empty());

    // Zero and extreme durations must never underflow or overflow.
    let zero_duration = AnimationConfig {
        duration_ms: 0,
        ..default_cfg
    };
    assert_eq!(effective_duration_ms(zero_duration, true), 0);
    assert_eq!(effective_exit_duration_ms(zero_duration, true), 0);
    let max_duration = AnimationConfig {
        duration_ms: u32::MAX,
        ..default_cfg
    };
    assert_eq!(
        effective_exit_duration_ms(max_duration, true),
        ((u64::from(u32::MAX) * 4) / 5) as u32
    );
}

#[test]
fn motion_css_never_mutates_layout_geometry_or_loops_infinitely() {
    let sheet = motion_css(AnimationConfig::default());
    assert!(!sheet.is_empty());

    // Layout properties must never animate so bar width and exclusive zone stay pinned at 36 px,
    // and no animation may loop infinitely so idle CPU returns to ~0% after animations finish.
    for forbidden in [
        "width:",
        "min-width:",
        "max-width:",
        "margin",
        "padding",
        "border-width",
        "infinite",
    ] {
        assert!(
            !sheet.contains(forbidden),
            "motion CSS must not contain `{forbidden}`:\n{sheet}"
        );
    }

    // Urgent workspace indicators must bypass transitions so urgent attention shows immediately.
    assert!(
        sheet.contains(".rusti-bar .workspace.urgent { transition: none; }"),
        "urgent workspace transition override missing"
    );
}
