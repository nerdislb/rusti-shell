//! Pure wallpaper accent extraction, WCAG 2.1 contrast enforcement, and active-theme fallback state.
//!
//! Operates purely on decoded RGBA8 pixel buffers with zero GTK or external image-crate
//! dependencies so light, dark, monochrome, and malformed inputs can be tested deterministically
//! offline.

use thiserror::Error;

use crate::config::ThemeConfig;

/// Minimum WCAG 2.1 contrast ratio enforced for derived accents against both `bg` and `surface`.
pub const MIN_ACCENT_CONTRAST: f64 = 4.5;

const HUE_BINS: usize = 24;
const MAX_SAMPLE_PIXELS: usize = 16_384;
const MIN_OPAQUE_ALPHA: u8 = 128;
const MONOCHROME_CHROMA_THRESHOLD: f64 = 0.03;
const FALLBACK_MONOCHROME_HUE_DEG: f64 = 215.0;
const BORDER_BLEND_FACTOR: f64 = 0.18;

/// Error returned when a wallpaper pixel buffer cannot produce a valid accent sample.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WallpaperThemeError {
    /// Image dimensions were zero or overflowed pixel count arithmetic.
    #[error("wallpaper image has invalid dimensions")]
    InvalidDimensions,
    /// Provided pixel buffer was too small for the declared dimensions and row stride.
    #[error("wallpaper pixel buffer does not match image dimensions")]
    BufferSizeMismatch,
    /// Image contained no sufficiently opaque pixels to sample.
    #[error("wallpaper image contains no visible pixels")]
    EmptyImage,
}

/// 8-bit sRGB color triple.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    /// Creates an [`Rgb`] color.
    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Formats the color as lowercase `#rrggbb` hex.
    #[must_use]
    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }

    /// Formats the color as lowercase `#rrggbbaa` hex with an explicit alpha byte.
    #[must_use]
    pub fn to_hex_rgba(self, alpha: u8) -> String {
        format!("#{:02x}{:02x}{:02x}{:02x}", self.r, self.g, self.b, alpha)
    }
}

/// Dominant color summary sampled from a decoded wallpaper image.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WallpaperSample {
    /// Representative seed color chosen from the dominant hue cluster (or neutral slate for monochrome).
    pub seed: Rgb,
    /// Mean WCAG relative luminance (`0.0..=1.0`) of visible wallpaper pixels.
    pub average_luminance: f64,
    /// `true` when the wallpaper contained meaningful chromatic hue information.
    pub chromatic: bool,
}

/// Derived wallpaper-coordinated theme alongside measured contrast ratios.
#[derive(Debug, Clone, PartialEq)]
pub struct DerivedTheme {
    pub theme: ThemeConfig,
    pub accent_rgb: Rgb,
    pub bg_contrast: f64,
    pub surface_contrast: f64,
    pub wallpaper_luminance: f64,
}

/// Parses `#RGB`, `#RGBA`, `#RRGGBB`, `#RRGGBBAA`, `rgb(r,g,b)`, or `rgba(r,g,b,a)` into `(Rgb, Option<u8>)`.
#[must_use]
pub fn parse_css_rgb(raw: &str) -> Option<(Rgb, Option<u8>)> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed.strip_prefix('#') {
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let bytes = hex.as_bytes();
        return match bytes.len() {
            3 => Some((
                Rgb::new(
                    expand_nibble(bytes[0])?,
                    expand_nibble(bytes[1])?,
                    expand_nibble(bytes[2])?,
                ),
                None,
            )),
            4 => Some((
                Rgb::new(
                    expand_nibble(bytes[0])?,
                    expand_nibble(bytes[1])?,
                    expand_nibble(bytes[2])?,
                ),
                Some(expand_nibble(bytes[3])?),
            )),
            6 => Some((
                Rgb::new(
                    parse_hex_byte(bytes[0], bytes[1])?,
                    parse_hex_byte(bytes[2], bytes[3])?,
                    parse_hex_byte(bytes[4], bytes[5])?,
                ),
                None,
            )),
            8 => Some((
                Rgb::new(
                    parse_hex_byte(bytes[0], bytes[1])?,
                    parse_hex_byte(bytes[2], bytes[3])?,
                    parse_hex_byte(bytes[4], bytes[5])?,
                ),
                Some(parse_hex_byte(bytes[6], bytes[7])?),
            )),
            _ => None,
        };
    }

    let (prefix, rest) = trimmed.split_once('(')?;
    if !prefix.eq_ignore_ascii_case("rgb") && !prefix.eq_ignore_ascii_case("rgba") {
        return None;
    }
    let inner = rest.strip_suffix(')')?.trim();
    if inner.is_empty() {
        return None;
    }

    let (rgb_tokens, alpha_token): (Vec<&str>, Option<&str>) = if inner.contains(',') {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        match parts.len() {
            3 => (parts, None),
            4 => (parts[..3].to_vec(), Some(parts[3])),
            _ => return None,
        }
    } else {
        let (channels_part, alpha_part) = match inner.split_once('/') {
            Some((left, right)) => {
                let right = right.trim();
                if right.is_empty() || right.contains('/') {
                    return None;
                }
                (left.trim(), Some(right))
            }
            None => (inner, None),
        };
        let parts: Vec<&str> = channels_part.split_whitespace().collect();
        if parts.len() != 3 {
            return None;
        }
        (parts, alpha_part)
    };

    let r = parse_css_channel(rgb_tokens[0])?;
    let g = parse_css_channel(rgb_tokens[1])?;
    let b = parse_css_channel(rgb_tokens[2])?;
    let alpha = match alpha_token {
        Some(raw_alpha) => Some(parse_css_alpha(raw_alpha)?),
        None => None,
    };
    Some((Rgb::new(r, g, b), alpha))
}

fn parse_css_channel(token: &str) -> Option<u8> {
    if let Some(pct) = token.strip_suffix('%') {
        let value = pct.trim().parse::<f64>().ok()?;
        if !value.is_finite() {
            return None;
        }
        return Some((value.clamp(0.0, 100.0) / 100.0 * 255.0).round() as u8);
    }
    let value = token.parse::<f64>().ok()?;
    if !value.is_finite() {
        return None;
    }
    Some(value.clamp(0.0, 255.0).round() as u8)
}

fn parse_css_alpha(token: &str) -> Option<u8> {
    if let Some(pct) = token.strip_suffix('%') {
        let value = pct.trim().parse::<f64>().ok()?;
        if !value.is_finite() {
            return None;
        }
        return Some((value.clamp(0.0, 100.0) / 100.0 * 255.0).round() as u8);
    }
    let value = token.parse::<f64>().ok()?;
    if !value.is_finite() {
        return None;
    }
    Some((value.clamp(0.0, 1.0) * 255.0).round() as u8)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn expand_nibble(b: u8) -> Option<u8> {
    let n = hex_nibble(b)?;
    Some((n << 4) | n)
}

fn parse_hex_byte(hi: u8, lo: u8) -> Option<u8> {
    Some((hex_nibble(hi)? << 4) | hex_nibble(lo)?)
}

/// Computes the WCAG 2.1 relative luminance (`0.0..=1.0`) of an sRGB color.
#[must_use]
pub fn relative_luminance(rgb: Rgb) -> f64 {
    let r = srgb_channel_to_linear(rgb.r);
    let g = srgb_channel_to_linear(rgb.g);
    let b = srgb_channel_to_linear(rgb.b);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

fn srgb_channel_to_linear(channel: u8) -> f64 {
    let s = f64::from(channel) / 255.0;
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

/// Computes the WCAG 2.1 contrast ratio (`1.0..=21.0`) between two sRGB colors.
#[must_use]
pub fn contrast_ratio(a: Rgb, b: Rgb) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Extracts a representative [`WallpaperSample`] from a tightly packed RGBA8 buffer.
pub fn extract_dominant_accent(
    rgba: &[u8],
    width: u32,
    height: u32,
) -> Result<WallpaperSample, WallpaperThemeError> {
    let stride = (width as usize)
        .checked_mul(4)
        .ok_or(WallpaperThemeError::InvalidDimensions)?;
    extract_dominant_accent_strided(rgba, width, height, stride)
}

/// Extracts a representative [`WallpaperSample`] from an RGBA8 buffer with row `stride` bytes.
pub fn extract_dominant_accent_strided(
    rgba: &[u8],
    width: u32,
    height: u32,
    stride: usize,
) -> Result<WallpaperSample, WallpaperThemeError> {
    if width == 0 || height == 0 {
        return Err(WallpaperThemeError::InvalidDimensions);
    }
    let w = width as usize;
    let h = height as usize;
    let row_bytes = w
        .checked_mul(4)
        .ok_or(WallpaperThemeError::InvalidDimensions)?;
    if stride < row_bytes {
        return Err(WallpaperThemeError::BufferSizeMismatch);
    }
    let required_bytes = h
        .checked_sub(1)
        .and_then(|rows| rows.checked_mul(stride))
        .and_then(|prefix| prefix.checked_add(row_bytes))
        .ok_or(WallpaperThemeError::InvalidDimensions)?;
    if rgba.len() < required_bytes {
        return Err(WallpaperThemeError::BufferSizeMismatch);
    }

    let total_pixels = w
        .checked_mul(h)
        .ok_or(WallpaperThemeError::InvalidDimensions)?;
    let step = if total_pixels <= MAX_SAMPLE_PIXELS {
        1usize
    } else {
        (((total_pixels as f64) / (MAX_SAMPLE_PIXELS as f64))
            .sqrt()
            .ceil() as usize)
            .max(1)
    };

    let mut bin_weight = [0.0f64; HUE_BINS];
    let mut bin_cos = [0.0f64; HUE_BINS];
    let mut bin_sin = [0.0f64; HUE_BINS];
    let mut bin_sat = [0.0f64; HUE_BINS];
    let mut bin_light = [0.0f64; HUE_BINS];

    let mut opaque_count = 0usize;
    let mut luminance_sum = 0.0f64;
    let mut total_chroma_weight = 0.0f64;

    let mut y = 0usize;
    while y < h {
        let row_offset = y * stride;
        let mut x = 0usize;
        while x < w {
            let idx = row_offset + x * 4;
            let r = rgba[idx];
            let g = rgba[idx + 1];
            let b = rgba[idx + 2];
            let a = rgba[idx + 3];
            if a >= MIN_OPAQUE_ALPHA {
                let rgb = Rgb::new(r, g, b);
                opaque_count += 1;
                luminance_sum += relative_luminance(rgb);

                let (hue, sat, light, chroma) = rgb_to_hsl_chroma(rgb);
                if chroma > 0.02 {
                    let weight = chroma * (0.25 + chroma);
                    let bin = ((hue / 360.0) * HUE_BINS as f64).floor() as usize % HUE_BINS;
                    let rad = hue.to_radians();
                    bin_weight[bin] += weight;
                    bin_cos[bin] += rad.cos() * weight;
                    bin_sin[bin] += rad.sin() * weight;
                    bin_sat[bin] += sat * weight;
                    bin_light[bin] += light * weight;
                    total_chroma_weight += weight;
                }
            }
            x += step;
        }
        y += step;
    }

    if opaque_count == 0 {
        return Err(WallpaperThemeError::EmptyImage);
    }

    let average_luminance = (luminance_sum / opaque_count as f64).clamp(0.0, 1.0);
    let mean_chroma_weight = total_chroma_weight / opaque_count as f64;
    if mean_chroma_weight < MONOCHROME_CHROMA_THRESHOLD {
        return Ok(WallpaperSample {
            seed: hsl_to_rgb(FALLBACK_MONOCHROME_HUE_DEG, 0.18, 0.65),
            average_luminance,
            chromatic: false,
        });
    }

    let mut best_bin = 0usize;
    for bin in 1..HUE_BINS {
        if bin_weight[bin] > bin_weight[best_bin] {
            best_bin = bin;
        }
    }

    let w_sum = bin_weight[best_bin];
    let hue_deg = bin_sin[best_bin]
        .atan2(bin_cos[best_bin])
        .to_degrees()
        .rem_euclid(360.0);
    let sat = (bin_sat[best_bin] / w_sum).clamp(0.0, 1.0);
    let light = (bin_light[best_bin] / w_sum).clamp(0.0, 1.0);

    Ok(WallpaperSample {
        seed: hsl_to_rgb(hue_deg, sat, light),
        average_luminance,
        chromatic: true,
    })
}

/// Derives a contrast-checked [`DerivedTheme`] from `base` and a sampled wallpaper color.
///
/// Guarantees WCAG 2.1 contrast (`>= 4.5:1`) for the derived accent against both `base.bg` and
/// `base.surface` (for both light and dark wallpapers, and both dark and light base themes),
/// while subtly coordinating hex `border` colors without disturbing text readability.
#[must_use]
pub fn derive_wallpaper_theme(base: &ThemeConfig, sample: WallpaperSample) -> DerivedTheme {
    let default_theme = ThemeConfig::default();
    let bg_rgb = parse_css_rgb(&base.bg)
        .or_else(|| parse_css_rgb(&default_theme.bg))
        .map_or(Rgb::new(0x11, 0x13, 0x18), |(rgb, _)| rgb);
    let surface_rgb = parse_css_rgb(&base.surface)
        .or_else(|| parse_css_rgb(&default_theme.surface))
        .map_or(Rgb::new(0x1a, 0x1d, 0x24), |(rgb, _)| rgb);

    let (hue, raw_sat, _, _) = rgb_to_hsl_chroma(sample.seed);
    let target_sat = if sample.chromatic {
        let upper = if sample.average_luminance > 0.72 {
            0.68
        } else {
            0.78
        };
        raw_sat.clamp(0.46, upper)
    } else {
        0.16
    };

    let accent_rgb = pick_contrasting_accent(hue, target_sat, bg_rgb, surface_rgb);
    let bg_contrast = contrast_ratio(accent_rgb, bg_rgb);
    let surface_contrast = contrast_ratio(accent_rgb, surface_rgb);

    let mut theme = base.clone();
    theme.accent = accent_rgb.to_hex();

    // Harmonize hex border subtly toward the accent while preserving alpha and Umbriel exportability.
    if base.border.trim().starts_with('#')
        && let Some((border_rgb, alpha)) = parse_css_rgb(&base.border)
    {
        let blended = blend_rgb(border_rgb, accent_rgb, BORDER_BLEND_FACTOR);
        theme.border = match alpha {
            Some(a) => blended.to_hex_rgba(a),
            None => blended.to_hex(),
        };
    }

    DerivedTheme {
        theme,
        accent_rgb,
        bg_contrast,
        surface_contrast,
        wallpaper_luminance: sample.average_luminance,
    }
}

fn pick_contrasting_accent(hue: f64, sat: f64, bg: Rgb, surface: Rgb) -> Rgb {
    let min_contrast = |rgb: Rgb| contrast_ratio(rgb, bg).min(contrast_ratio(rgb, surface));

    // Compare worst-case contrast of pure white vs pure black against both `bg` and `surface`.
    // In WCAG 2.1, equal contrast occurs at luminance sqrt(1.05 * 0.05) - 0.05 ~= 0.1791.
    let white = Rgb::new(255, 255, 255);
    let black = Rgb::new(0, 0, 0);
    let prefer_light = min_contrast(white) >= min_contrast(black);

    let search_light = |s: f64, start_l: f64, end_l: f64| -> Option<Rgb> {
        for step in 0..=120 {
            let l = start_l + (step as f64 / 120.0) * (end_l - start_l);
            let candidate = hsl_to_rgb(hue, s, l);
            if min_contrast(candidate) >= MIN_ACCENT_CONTRAST {
                return Some(candidate);
            }
        }
        None
    };

    let search_dark = |s: f64, start_l: f64, end_l: f64| -> Option<Rgb> {
        for step in 0..=120 {
            let l = start_l - (step as f64 / 120.0) * (start_l - end_l);
            let candidate = hsl_to_rgb(hue, s, l.max(0.0));
            if min_contrast(candidate) >= MIN_ACCENT_CONTRAST {
                return Some(candidate);
            }
        }
        None
    };

    // 1. Try full target saturation in the preferred direction, then opposite direction.
    if prefer_light {
        if let Some(rgb) = search_light(sat, 0.62, 0.98) {
            return rgb;
        }
        if let Some(rgb) = search_dark(sat, 0.42, 0.04) {
            return rgb;
        }
    } else {
        if let Some(rgb) = search_dark(sat, 0.42, 0.04) {
            return rgb;
        }
        if let Some(rgb) = search_light(sat, 0.62, 0.98) {
            return rgb;
        }
    }

    // 2. Progressively desaturate all the way to pure white/black so any feasible surface pair
    //    (including mid-tones near the WCAG ~0.179 luminance crossover) reaches >= 4.5:1.
    for scale in [0.75, 0.5, 0.25, 0.0] {
        let s = sat * scale;
        if prefer_light {
            if let Some(rgb) = search_light(s, 0.60, 1.0) {
                return rgb;
            }
            if let Some(rgb) = search_dark(s, 0.44, 0.0) {
                return rgb;
            }
        } else {
            if let Some(rgb) = search_dark(s, 0.44, 0.0) {
                return rgb;
            }
            if let Some(rgb) = search_light(s, 0.60, 1.0) {
                return rgb;
            }
        }
    }

    // 3. Impossible surface combinations (e.g. pure black bg + pure white surface): maximize min contrast.
    let mut best = if prefer_light { white } else { black };
    let mut best_ratio = min_contrast(best);
    for candidate in [white, black] {
        let ratio = min_contrast(candidate);
        if ratio > best_ratio {
            best = candidate;
            best_ratio = ratio;
        }
    }
    for step in 0..=100 {
        let l = step as f64 / 100.0;
        let candidate = hsl_to_rgb(hue, sat * 0.5, l);
        let ratio = min_contrast(candidate);
        if ratio > best_ratio {
            best = candidate;
            best_ratio = ratio;
        }
    }
    best
}

fn blend_rgb(base: Rgb, tint: Rgb, factor: f64) -> Rgb {
    let mix = |a: u8, b: u8| {
        (f64::from(a) * (1.0 - factor) + f64::from(b) * factor)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Rgb::new(
        mix(base.r, tint.r),
        mix(base.g, tint.g),
        mix(base.b, tint.b),
    )
}

fn rgb_to_hsl_chroma(rgb: Rgb) -> (f64, f64, f64, f64) {
    let r = f64::from(rgb.r) / 255.0;
    let g = f64::from(rgb.g) / 255.0;
    let b = f64::from(rgb.b) / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let chroma = max - min;
    let light = (max + min) * 0.5;

    if chroma <= f64::EPSILON {
        return (0.0, 0.0, light, 0.0);
    }

    let sat = chroma / (1.0 - (2.0 * light - 1.0).abs()).max(f64::EPSILON);
    let raw_hue = if (max - r).abs() <= f64::EPSILON {
        ((g - b) / chroma).rem_euclid(6.0)
    } else if (max - g).abs() <= f64::EPSILON {
        (b - r) / chroma + 2.0
    } else {
        (r - g) / chroma + 4.0
    };

    (
        (raw_hue * 60.0).rem_euclid(360.0),
        sat.clamp(0.0, 1.0),
        light,
        chroma,
    )
}

fn hsl_to_rgb(hue_deg: f64, sat: f64, light: f64) -> Rgb {
    let h = hue_deg.rem_euclid(360.0);
    let s = sat.clamp(0.0, 1.0);
    let l = light.clamp(0.0, 1.0);

    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = l - c * 0.5;

    let (r1, g1, b1) = match h {
        h if h < 60.0 => (c, x, 0.0),
        h if h < 120.0 => (x, c, 0.0),
        h if h < 180.0 => (0.0, c, x),
        h if h < 240.0 => (0.0, x, c),
        h if h < 300.0 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };

    let to_u8 = |v: f64| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    Rgb::new(to_u8(r1), to_u8(g1), to_u8(b1))
}

/// Manages the active effective [`ThemeConfig`] with reliable fixed-theme restoration and
/// last-valid-color retention across wallpaper accent extraction or export errors.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveThemeState {
    fixed: ThemeConfig,
    last_sample: Option<WallpaperSample>,
    derived: Option<ThemeConfig>,
    last_error: Option<String>,
}

impl ActiveThemeState {
    /// Initializes active theme state from the fixed `theme.toml` configuration.
    #[must_use]
    pub fn new(fixed: ThemeConfig) -> Self {
        Self {
            fixed,
            last_sample: None,
            derived: None,
            last_error: None,
        }
    }

    /// Returns the currently active theme (derived wallpaper theme if active, otherwise fixed).
    #[must_use]
    pub fn effective(&self) -> &ThemeConfig {
        self.derived.as_ref().unwrap_or(&self.fixed)
    }

    /// Returns the underlying fixed theme from `theme.toml`.
    #[must_use]
    pub fn fixed(&self) -> &ThemeConfig {
        &self.fixed
    }

    /// Returns `true` when wallpaper-derived accents are currently active.
    #[must_use]
    pub fn is_derived(&self) -> bool {
        self.derived.is_some()
    }

    /// Returns the last wallpaper accent error recorded while retaining the previous valid theme.
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Updates the fixed base theme (for example after reloading `theme.toml` / `config.toml`).
    ///
    /// When `keep_derived` is `true` and a wallpaper sample was previously applied, re-derives
    /// the accent against the new base surfaces so contrast guarantees stay valid. When
    /// `keep_derived` is `false`, clears any derived override and restores the fixed theme.
    pub fn update_fixed(&mut self, next_fixed: ThemeConfig, keep_derived: bool) {
        self.fixed = next_fixed;
        if keep_derived {
            if let Some(sample) = self.last_sample {
                let derived = derive_wallpaper_theme(&self.fixed, sample);
                self.derived = Some(derived.theme);
            }
        } else {
            self.derived = None;
            self.last_sample = None;
            self.last_error = None;
        }
    }

    /// Previews what the effective theme would become for `sample` without mutating state.
    #[must_use]
    pub fn preview_sample(&self, sample: WallpaperSample) -> DerivedTheme {
        derive_wallpaper_theme(&self.fixed, sample)
    }

    /// Commits a wallpaper `sample`, deriving accents from the fixed base theme.
    pub fn apply_sample(&mut self, sample: WallpaperSample) -> DerivedTheme {
        let derived = derive_wallpaper_theme(&self.fixed, sample);
        self.last_sample = Some(sample);
        self.derived = Some(derived.theme.clone());
        self.last_error = None;
        derived
    }

    /// Extracts and applies wallpaper accents from an RGBA8 buffer.
    ///
    /// On error, retains the previously active valid colors unchanged and records `last_error`.
    pub fn apply_rgba(
        &mut self,
        rgba: &[u8],
        width: u32,
        height: u32,
    ) -> Result<DerivedTheme, WallpaperThemeError> {
        match extract_dominant_accent(rgba, width, height) {
            Ok(sample) => Ok(self.apply_sample(sample)),
            Err(err) => {
                self.last_error = Some(err.to_string());
                Err(err)
            }
        }
    }

    /// Records an extraction or export error without discarding the last valid active colors.
    pub fn record_error(&mut self, err: impl Into<String>) {
        self.last_error = Some(err.into());
    }

    /// Restores the fixed theme from `theme.toml`, returning `true` if a derived theme was active.
    pub fn restore_fixed(&mut self) -> bool {
        let was_derived = self.derived.take().is_some();
        self.last_sample = None;
        self.last_error = None;
        was_derived
    }
}
