use rusti_core::config::AnimationConfig;
use std::cell::Cell;

// One GTK thread per daemon. Keep new transient widgets in sync with reloads.
thread_local! {
    static CONFIG: Cell<AnimationConfig> = Cell::default();
}

const fn enabled(config: AnimationConfig) -> bool {
    config.enabled && config.intensity != 0
}

pub(crate) fn apply(config: AnimationConfig, mut stylesheet: String) -> String {
    let previous = CONFIG.replace(config);
    if let Some(settings) = gtk4::Settings::default() {
        if !enabled(config) {
            // Process-local: also stop existing GTK transitions and revealers.
            settings.set_gtk_enable_animations(false);
        } else if !enabled(previous) {
            // Restore GTK's own preference, never force motion on.
            settings.reset_property("gtk-enable-animations");
        }
    }
    stylesheet.push_str(&css(config));
    stylesheet
}

/// Returns the effective primary animation duration in milliseconds, returning `0`
/// whenever config motion is disabled, intensity is zero, or GTK animations are off.
#[must_use]
pub const fn effective_duration_ms(config: AnimationConfig, gtk_enable_animations: bool) -> u32 {
    if enabled(config) && gtk_enable_animations {
        config.duration_ms
    } else {
        0
    }
}

/// Returns the effective exit animation duration (80% of primary duration, `0` when
/// reduced motion is active).
#[must_use]
pub const fn effective_exit_duration_ms(
    config: AnimationConfig,
    gtk_enable_animations: bool,
) -> u32 {
    shorter(effective_duration_ms(config, gtk_enable_animations))
}

pub(crate) fn duration() -> u32 {
    let gtk_enabled = gtk4::Settings::default().is_some_and(|s| s.is_gtk_enable_animations());
    effective_duration_ms(CONFIG.get(), gtk_enabled)
}

const fn shorter(ms: u32) -> u32 {
    ((ms as u64 * 4) / 5) as u32
}

pub(crate) fn exit_duration() -> u32 {
    shorter(duration())
}

/// Generates GTK4 motion keyframes and transitions for `config`, returning an empty
/// string when reduced motion is active.
///
/// Only animates transforms and opacity inside each widget's original allocation so
/// layer anchors, input regions, and the 36 px exclusive zone never shift.
#[must_use]
pub fn motion_css(config: AnimationConfig) -> String {
    css(config)
}

/// Only animate content inside its original allocation. Layer anchors, input
/// regions and exclusive zones never follow CSS transform frames.
///
/// Move text, never scale it: cairo caches every glyph at every intermediate size,
/// which kept about 15 MiB after the first launcher opening.
pub(crate) fn css(config: AnimationConfig) -> String {
    if !enabled(config) {
        return String::new();
    }
    let amount = f64::from(config.intensity) / 100.0;
    let ms = config.duration_ms;
    let out = shorter(ms);
    let lift = 12.0 * amount;
    let alpha = 1.0 - 0.85 * amount;
    let osd = format!(
        "from {{ transform: translateY({lift}px); opacity: {alpha}; }} to {{ transform: translateY(0px); opacity: 1; }}"
    );
    format!(
        r#"
@keyframes rusti-panel-in {{
    from {{ transform: translateX(-{slide}px); opacity: {alpha}; }}
    to {{ transform: translateX(0px); opacity: 1; }}
}}
@keyframes rusti-palette-in {{
    from {{ transform: translateY({rise}px); opacity: {alpha}; }}
    to {{ transform: translateY(0px); opacity: 1; }}
}}
@keyframes rusti-toast-in {{
    from {{ transform: translateY(-{lift}px); opacity: {alpha}; }}
    to {{ transform: translateY(0px); opacity: 1; }}
}}
@keyframes rusti-osd-in {{ {osd} }}
@keyframes rusti-osd-again {{ {osd} }}
@keyframes rusti-panel-out {{
    from {{ transform: translateX(0px); opacity: 1; }}
    to {{ transform: translateX(-{slide}px); opacity: 0; }}
}}
@keyframes rusti-palette-out {{
    from {{ transform: translateY(0px); opacity: 1; }}
    to {{ transform: translateY({rise}px); opacity: 0; }}
}}
@keyframes rusti-osd-out {{
    from {{ transform: translateY(0px); opacity: 1; }}
    to {{ transform: translateY({lift}px); opacity: 0; }}
}}
@keyframes rusti-fade-in {{ from {{ opacity: {alpha}; }} to {{ opacity: 1; }} }}
@keyframes rusti-fade-out {{ from {{ opacity: 1; }} to {{ opacity: 0; }} }}
.rusti-control-center .rusti-popup {{ animation: rusti-panel-in {ms}ms ease-out; }}
.rusti-launcher .palette {{ animation: rusti-palette-in {ms}ms ease-out; }}
.rusti-notification .notification-card.entering {{ animation: rusti-toast-in {ms}ms ease-out; }}
.rusti-notification .notification-card.leaving {{ animation: rusti-fade-out {ms}ms ease-out forwards; }}
.rusti-capture .capture-card {{ animation: rusti-osd-in {ms}ms ease-out; }}
.rusti-capture .capture-card.leaving {{ animation: rusti-osd-out {out}ms ease-in forwards; }}
.rusti-osd.appearing {{ animation: rusti-osd-in {ms}ms ease-out; }}
.rusti-osd.reappearing {{ animation: rusti-osd-again {ms}ms ease-out; }}
.rusti-calendar .rusti-popup {{ animation: rusti-fade-in {ms}ms ease-out; }}
.rusti-calendar.leaving .rusti-popup {{ animation: rusti-fade-out {out}ms ease-in forwards; }}
.rusti-widget-dashboard .rusti-popup {{ animation: rusti-fade-in {ms}ms ease-out; }}
.rusti-widget-dashboard.leaving .rusti-popup {{ animation: rusti-fade-out {out}ms ease-in forwards; }}
.rusti-control-center.leaving .rusti-popup {{ animation: rusti-panel-out {out}ms ease-in forwards; }}
.rusti-launcher.leaving .palette {{ animation: rusti-palette-out {out}ms ease-in forwards; }}
.rusti-osd-surface.leaving .rusti-osd {{ animation: rusti-osd-out {out}ms ease-in forwards; }}
.rusti-bar .workspace {{ transition: background-color {ms}ms ease-out, box-shadow {ms}ms ease-out, color {ms}ms ease-out; }}
.rusti-bar .workspace.urgent {{ transition: none; }}
.rusti-bar .dock-item image {{ transition: transform {ms}ms ease-out; }}
.rusti-bar .dock-item:hover image {{ transform: scale({hover}); }}
.rusti-bar .dock-item {{ transition: background-color {ms}ms ease-out, box-shadow {ms}ms ease-out, color {ms}ms ease-out; }}
.rusti-bar .status-btn, .rusti-bar .notification-badge, .rusti-bar .custom-widget {{ transition: background-color {ms}ms ease-out, color {ms}ms ease-out; }}
.rusti-bar .pill-btn {{ transition: background-color {ms}ms ease-out, box-shadow {ms}ms ease-out, color {ms}ms ease-out; }}
.rusti-control-center .cc-toggle, .rusti-control-center .cc-sink-item {{ transition: background-color {ms}ms ease-out, color {ms}ms ease-out; }}
.rusti-launcher .source, .rusti-launcher .result {{ transition: background-color {ms}ms ease-out, box-shadow {ms}ms ease-out, color {ms}ms ease-out; }}
"#,
        slide = 18.0 * amount,
        rise = 10.0 * amount,
        hover = 1.0 + 0.1 * amount
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn motion_scales_distance_not_layout_and_can_be_disabled() {
        let mut cfg = AnimationConfig {
            duration_ms: 178,
            intensity: 50,
            ..Default::default()
        };
        let sheet = css(cfg);
        assert!(sheet.contains(".rusti-bar .workspace { transition: background-color 178ms"));
        assert!(sheet.contains("translateX(-9px)"));
        assert!(sheet.contains("translateY(5px)"));
        assert_eq!(sheet.matches("scale(").count(), 1);
        assert!(sheet.contains(".dock-item:hover image { transform: scale(1.05); }"));
        assert!(!sheet.contains("width:") && !sheet.contains("infinite"));
        cfg.enabled = false;
        assert!(css(cfg).is_empty());
        cfg.enabled = true;
        cfg.intensity = 0;
        assert!(css(cfg).is_empty());
    }

    #[test]
    fn exits_are_shorter_and_follow_the_configured_duration() {
        let mut cfg = AnimationConfig::default();
        let sheet = css(cfg);
        for name in ["panel", "palette", "fade", "osd"] {
            assert!(sheet.contains(&format!("rusti-{name}-out 120ms")), "{name}");
        }
        assert!(sheet.contains("rusti-fade-in 150ms"));
        cfg.duration_ms = 200;
        assert!(css(cfg).contains("rusti-panel-out 160ms"));
    }

    #[test]
    fn gtk_accepts_native_motion_rules() {
        let sheet = css(AnimationConfig::default());
        for selector in [
            ".rusti-control-center",
            ".palette",
            ".rusti-osd",
            ".dock-item",
            ".notification-card",
            ".pill-btn",
            ".notification-badge",
            ".custom-widget",
            ".cc-sink-item",
            ".rusti-launcher .source",
        ] {
            assert!(sheet.contains(selector), "missing {selector}");
        }
        let parsed = std::process::Command::new("/usr/bin/python3")
            .args([
                "-I",
                "-c",
                r#"
import gi, sys
gi.require_version('Gtk','4.0')
from gi.repository import Gtk
p = Gtk.CssProvider()
errors = []
p.connect('parsing-error', lambda p,s,e: errors.append(str(e)))
p.load_from_string(sys.argv[1])
sys.exit('\n'.join(errors) if errors else 0)
"#,
            ])
            .arg(sheet)
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
            .output()
            .expect("GTK4 introspection");
        assert!(
            parsed.status.success(),
            "{}",
            String::from_utf8_lossy(&parsed.stderr)
        );
    }
}
