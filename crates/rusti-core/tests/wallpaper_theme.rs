use std::fs;

use rusti_core::theme::{export_umbriel_colors, generate_theme_css};
use rusti_core::{
    ActiveThemeState, MIN_ACCENT_CONTRAST, Rgb, ThemeConfig, WallpaperThemeError, contrast_ratio,
    derive_wallpaper_theme, extract_dominant_accent, extract_dominant_accent_strided,
    parse_css_rgb,
};

fn solid_rgba(rgb: Rgb, width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity((width * height * 4) as usize);
    for _ in 0..(width * height) {
        out.extend_from_slice(&[rgb.r, rgb.g, rgb.b, 255]);
    }
    out
}

#[test]
fn light_dark_and_monochrome_wallpapers_meet_contrast_on_dark_and_light_themes() {
    let dark_base = ThemeConfig::default();
    let light_base = ThemeConfig {
        bg: "#f4f6fa".to_owned(),
        surface: "#ffffff".to_owned(),
        surface_hover: "#e9edf5".to_owned(),
        fg: "#181c24".to_owned(),
        muted: "#586070".to_owned(),
        border: "#d0d7e2".to_owned(),
        ..ThemeConfig::default()
    };

    let wallpapers = [
        ("very dark navy", Rgb::new(0x08, 0x14, 0x28)),
        ("very dark crimson", Rgb::new(0x24, 0x06, 0x0c)),
        ("deep forest", Rgb::new(0x0c, 0x2a, 0x18)),
        ("bright pastel sky", Rgb::new(0xe6, 0xf2, 0xff)),
        ("bright warm yellow", Rgb::new(0xff, 0xf5, 0xb8)),
        ("vivid sunset", Rgb::new(0xff, 0x6b, 0x35)),
        ("pure black", Rgb::new(0x00, 0x00, 0x00)),
        ("pure white", Rgb::new(0xff, 0xff, 0xff)),
        ("mid grey", Rgb::new(0x80, 0x80, 0x80)),
    ];

    for (label, color) in wallpapers {
        let buf = solid_rgba(color, 16, 16);
        let sample = extract_dominant_accent(&buf, 16, 16).expect("sample valid wallpaper");

        for (theme_name, base) in [("dark", &dark_base), ("light", &light_base)] {
            let derived = derive_wallpaper_theme(base, sample);
            assert!(
                derived.bg_contrast >= MIN_ACCENT_CONTRAST,
                "{label} on {theme_name} bg contrast {:.2} < {MIN_ACCENT_CONTRAST}",
                derived.bg_contrast
            );
            assert!(
                derived.surface_contrast >= MIN_ACCENT_CONTRAST,
                "{label} on {theme_name} surface contrast {:.2} < {MIN_ACCENT_CONTRAST}",
                derived.surface_contrast
            );
            // Independent check via parse_css_rgb + contrast_ratio.
            let (parsed_accent, _) =
                parse_css_rgb(&derived.theme.accent).expect("derived accent is valid hex");
            let (bg_rgb, _) = parse_css_rgb(&base.bg).expect("base bg");
            let (surface_rgb, _) = parse_css_rgb(&base.surface).expect("base surface");
            assert!(contrast_ratio(parsed_accent, bg_rgb) >= MIN_ACCENT_CONTRAST);
            assert!(contrast_ratio(parsed_accent, surface_rgb) >= MIN_ACCENT_CONTRAST);
        }
    }

    // Verify light vs dark wallpaper luminance classification and chromatic flag.
    let dark_sample =
        extract_dominant_accent(&solid_rgba(Rgb::new(0x0a, 0x16, 0x2e), 8, 8), 8, 8).expect("dark");
    assert!(dark_sample.average_luminance < 0.05);
    assert!(dark_sample.chromatic);

    let light_sample = extract_dominant_accent(&solid_rgba(Rgb::new(0xe6, 0xf2, 0xff), 8, 8), 8, 8)
        .expect("light");
    assert!(light_sample.average_luminance > 0.80);
    assert!(light_sample.chromatic);

    let grey_sample =
        extract_dominant_accent(&solid_rgba(Rgb::new(0x7c, 0x7c, 0x7c), 8, 8), 8, 8).expect("grey");
    assert!(!grey_sample.chromatic);
}

#[test]
fn active_theme_coordinates_rusti_and_umbriel_retains_last_valid_on_error_and_restores_fixed() {
    let dir = tempfile::tempdir().expect("config tempdir");
    let fixed = ThemeConfig::default();
    let mut state = ActiveThemeState::new(fixed.clone());
    assert!(!state.is_derived());
    assert_eq!(state.effective(), &fixed);

    // 1. Apply valid forest-green wallpaper -> coordinates CSS + umbriel-colors.toml.
    let forest = solid_rgba(Rgb::new(0x1b, 0x6b, 0x3a), 12, 12);
    let derived_forest = state.apply_rgba(&forest, 12, 12).expect("derive forest");
    assert!(state.is_derived());
    assert_ne!(state.effective().accent, fixed.accent);
    assert_eq!(state.effective().accent, derived_forest.theme.accent);
    assert!(derived_forest.bg_contrast >= MIN_ACCENT_CONTRAST);
    assert!(derived_forest.surface_contrast >= MIN_ACCENT_CONTRAST);

    let css = generate_theme_css(state.effective());
    assert!(css.contains(&format!(
        "@define-color rusti_accent {};",
        state.effective().accent
    )));
    export_umbriel_colors(dir.path(), state.effective()).expect("export derived colors");
    let exported = fs::read_to_string(dir.path().join("umbriel-colors.toml")).expect("read export");
    assert!(exported.contains(&format!("{}ff", state.effective().accent)));

    // 2. Subsequent invalid/corrupt/empty buffers return Err AND retain last valid forest colors!
    let saved_forest = state.effective().clone();
    assert_eq!(
        state.apply_rgba(&[], 0, 10),
        Err(WallpaperThemeError::InvalidDimensions)
    );
    assert_eq!(state.effective(), &saved_forest);
    assert!(state.is_derived());

    assert_eq!(
        state.apply_rgba(&[255; 10], 4, 4),
        Err(WallpaperThemeError::BufferSizeMismatch)
    );
    assert_eq!(state.effective(), &saved_forest);

    let transparent = vec![0u8; 4 * 4 * 4];
    assert_eq!(
        state.apply_rgba(&transparent, 4, 4),
        Err(WallpaperThemeError::EmptyImage)
    );
    assert_eq!(state.effective(), &saved_forest);
    assert!(state.last_error().is_some());

    // 3. Reloading fixed theme with keep_derived=true re-derives against the new base;
    //    keep_derived=false clears derived colors and restores the fixed theme.
    let mut updated_fixed = fixed.clone();
    updated_fixed.surface = "#ffffff".to_owned();
    updated_fixed.bg = "#f2f4f8".to_owned();
    state.update_fixed(updated_fixed.clone(), true);
    assert!(state.is_derived());
    let (re_accent, _) = parse_css_rgb(&state.effective().accent).expect("re-derived accent");
    let (light_surface, _) = parse_css_rgb(&updated_fixed.surface).expect("light surface");
    assert!(contrast_ratio(re_accent, light_surface) >= MIN_ACCENT_CONTRAST);

    state.update_fixed(fixed.clone(), false);
    assert!(!state.is_derived());
    assert_eq!(state.effective(), &fixed);
    assert_eq!(state.last_error(), None);

    // 4. Re-apply and restore fixed theme explicitly.
    state.apply_rgba(&forest, 12, 12).expect("re-apply forest");
    assert!(state.is_derived());
    assert!(state.restore_fixed());
    assert!(!state.restore_fixed());
    assert!(!state.is_derived());
    assert_eq!(state.effective(), &fixed);
    assert_eq!(state.last_error(), None);

    export_umbriel_colors(dir.path(), state.effective()).expect("export restored fixed");
    let restored = fs::read_to_string(dir.path().join("umbriel-colors.toml")).expect("read fixed");
    assert!(restored.contains("#7aa2f7ff"));
    assert!(restored.contains("#2b303bff"));
}

#[test]
fn strided_rgba_extraction_ignores_row_padding() {
    let color = Rgb::new(0xe0, 0x55, 0x20);
    let tight = solid_rgba(color, 6, 4);
    let mut padded = Vec::new();
    let stride = 6 * 4 + 8; // 8 bytes of garbage padding per row
    for _ in 0..4 {
        for _ in 0..6 {
            padded.extend_from_slice(&[color.r, color.g, color.b, 255]);
        }
        padded.extend_from_slice(&[0x00, 0xff, 0x00, 0xff, 0x00, 0x00, 0xff, 0xff]);
    }
    let a = extract_dominant_accent(&tight, 6, 4).expect("tight");
    let b = extract_dominant_accent_strided(&padded, 6, 4, stride).expect("padded");
    assert_eq!(a.seed, b.seed);
    assert!((a.average_luminance - b.average_luminance).abs() < 1e-9);
}

#[test]
fn mid_tone_and_near_crossover_surfaces_achieve_wcag_contrast() {
    let sample = extract_dominant_accent(&solid_rgba(Rgb::new(0x28, 0x70, 0xd8), 8, 8), 8, 8)
        .expect("sample blue");

    // Mid-light surface (luminance ~0.48, above WCAG 0.179 crossover): must choose dark chromatic accent.
    let mid_light = ThemeConfig {
        bg: "#c2c6ce".to_owned(),
        surface: "#b8bcc4".to_owned(),
        ..ThemeConfig::default()
    };
    let derived_mid = derive_wallpaper_theme(&mid_light, sample);
    assert!(
        derived_mid.bg_contrast >= MIN_ACCENT_CONTRAST
            && derived_mid.surface_contrast >= MIN_ACCENT_CONTRAST,
        "mid-light contrast failed: bg={:.2}, surface={:.2}",
        derived_mid.bg_contrast,
        derived_mid.surface_contrast
    );
    // Must stay chromatic (not crushed to near-black #060504).
    assert!(
        derived_mid.accent_rgb.b > derived_mid.accent_rgb.r + 30,
        "expected dark blue chromatic accent on mid-light theme, got {:?}",
        derived_mid.accent_rgb
    );

    // Near WCAG crossover (#707580, L ~= 0.177): pure white reaches 4.62:1 >= 4.5:1.
    let crossover = ThemeConfig {
        bg: "#707580".to_owned(),
        surface: "#707580".to_owned(),
        ..ThemeConfig::default()
    };
    let derived_cross = derive_wallpaper_theme(&crossover, sample);
    assert!(
        derived_cross.bg_contrast >= MIN_ACCENT_CONTRAST
            && derived_cross.surface_contrast >= MIN_ACCENT_CONTRAST,
        "near-crossover contrast failed: bg={:.2}, surface={:.2}",
        derived_cross.bg_contrast,
        derived_cross.surface_contrast
    );
}

#[test]
fn css_color4_and_case_insensitive_rgb_parsing_and_border_harmonization() {
    assert_eq!(
        parse_css_rgb("#abc"),
        Some((Rgb::new(0xaa, 0xbb, 0xcc), None))
    );
    assert_eq!(
        parse_css_rgb("#abcd"),
        Some((Rgb::new(0xaa, 0xbb, 0xcc), Some(0xdd)))
    );
    assert_eq!(
        parse_css_rgb("RGB(245, 247, 250)"),
        Some((Rgb::new(245, 247, 250), None))
    );
    assert_eq!(
        parse_css_rgb("RGBA(245, 247, 250, 0.5)"),
        Some((Rgb::new(245, 247, 250), Some(128)))
    );
    assert_eq!(
        parse_css_rgb("rgb(245 247 250)"),
        Some((Rgb::new(245, 247, 250), None))
    );
    assert_eq!(
        parse_css_rgb("rgb(245 247 250 / 50%)"),
        Some((Rgb::new(245, 247, 250), Some(128)))
    );
    assert_eq!(
        parse_css_rgb("rgba(100% 0% 50% / 0.25)"),
        Some((Rgb::new(255, 0, 128), Some(64)))
    );
    assert_eq!(parse_css_rgb("hsl(120, 50%, 50%)"), None);

    let sample = extract_dominant_accent(&solid_rgba(Rgb::new(0x20, 0x90, 0x50), 8, 8), 8, 8)
        .expect("sample green");

    // Light base theme using CSS Color 4 and RGBA syntax + #rrggbbaa border.
    let light_css4 = ThemeConfig {
        bg: "RGB(245, 247, 250)".to_owned(),
        surface: "rgb(255 255 255 / 0.95)".to_owned(),
        border: "#2b303b80".to_owned(),
        ..ThemeConfig::default()
    };
    let derived = derive_wallpaper_theme(&light_css4, sample);
    assert!(derived.bg_contrast >= MIN_ACCENT_CONTRAST);
    assert!(derived.surface_contrast >= MIN_ACCENT_CONTRAST);
    assert!(derived.theme.border.starts_with('#'));
    assert!(derived.theme.border.ends_with("80"));
    assert_ne!(derived.theme.border, light_css4.border);

    // Non-hex rgba(...) border must be left untouched.
    let non_hex_border = ThemeConfig {
        border: "rgba(43, 48, 59, 0.7)".to_owned(),
        ..ThemeConfig::default()
    };
    let derived_non_hex = derive_wallpaper_theme(&non_hex_border, sample);
    assert_eq!(derived_non_hex.theme.border, non_hex_border.border);
}

#[test]
fn multi_color_semi_transparent_and_downsampled_extraction_picks_dominant_hue() {
    // 200x200 = 40,000 pixels (> MAX_SAMPLE_PIXELS=16,384) triggering strided downsampling.
    // 70% vibrant orange, 20% transparent neon green (alpha < 128, ignored), 10% grey.
    let width = 200u32;
    let height = 200u32;
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            if y < 140 {
                rgba.extend_from_slice(&[0xe8, 0x6a, 0x17, 255]);
            } else if y < 180 {
                rgba.extend_from_slice(&[0x00, 0xff, 0x00, 64]); // below MIN_OPAQUE_ALPHA
            } else if x % 2 == 0 {
                rgba.extend_from_slice(&[0x60, 0x60, 0x60, 255]);
            } else {
                rgba.extend_from_slice(&[0x70, 0x70, 0x70, 255]);
            }
        }
    }
    let sample = extract_dominant_accent(&rgba, width, height).expect("downsampled multi-color");
    assert!(sample.chromatic);
    assert!(
        sample.seed.r > sample.seed.g && sample.seed.g > sample.seed.b,
        "expected warm orange seed, got {:?}",
        sample.seed
    );
}

#[test]
fn launcher_config_wallpaper_accents_opt_in_defaults_and_toml_parsing() {
    let defaults = rusti_core::config::Config::default();
    assert!(!defaults.launcher.wallpaper_accents);
    assert!(!defaults.launcher.export_umbriel_colors);

    let parsed: rusti_core::config::Config = toml::from_str(
        r#"
[launcher]
wallpaper_accents = true
export_umbriel_colors = true
"#,
    )
    .expect("parse opt-in launcher accent flags");
    assert!(parsed.launcher.wallpaper_accents);
    assert!(parsed.launcher.export_umbriel_colors);
}
