use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use rusti_core::{
    ActiveThemeState, ConfigPaths, MIN_ACCENT_CONTRAST, Rgb, ThemeConfig, derive_wallpaper_theme,
};
use rusti_ui::css::StyleManager;
use rusti_ui::wallpaper_accent::{
    parse_raster_dimensions, sample_wallpaper_bytes, sample_wallpaper_file,
};

/// Encodes a tiny valid uncompressed 1x1 RGB PNG (with accurate CRC32 & Adler32) offline.
fn encode_1x1_png(rgb: Rgb) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if (crc & 1) != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn adler32(data: &[u8]) -> u32 {
        let mut s1 = 1u32;
        let mut s2 = 0u32;
        for &b in data {
            s1 = (s1 + u32::from(b)) % 65_521;
            s2 = (s2 + s1) % 65_521;
        }
        (s2 << 16) | s1
    }

    fn chunk(kind: &[u8; 4], payload: &[u8], out: &mut Vec<u8>) {
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }

    let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

    // IHDR: 1x1, 8-bit truecolor RGB (color type 2)
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&1u32.to_be_bytes());
    ihdr.extend_from_slice(&1u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(b"IHDR", &ihdr, &mut png);

    // Raw scanline: filter byte 0 + R, G, B
    let raw = [0u8, rgb.r, rgb.g, rgb.b];
    // Stored zlib block: header (0x78 0x01), final stored block (0x01), len=4, nlen=!4, data, adler32
    let mut zlib = vec![0x78, 0x01, 0x01, 0x04, 0x00, 0xfb, 0xff];
    zlib.extend_from_slice(&raw);
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
    chunk(b"IDAT", &zlib, &mut png);
    chunk(b"IEND", &[], &mut png);

    png
}

#[test]
fn decodes_light_and_dark_png_fixtures_and_coordinates_with_style_manager() {
    let dir = tempfile::tempdir().expect("wallpaper fixture dir");
    let dark_path = dir.path().join("midnight.png");
    let light_path = dir.path().join("daylight.png");

    fs::write(&dark_path, encode_1x1_png(Rgb::new(0x0c, 0x1e, 0x42))).expect("write dark png");
    fs::write(&light_path, encode_1x1_png(Rgb::new(0xfc, 0xd5, 0xce))).expect("write light png");

    let dark_sample = sample_wallpaper_file(&dark_path).expect("sample dark png");
    assert!(dark_sample.average_luminance < 0.05);
    assert!(dark_sample.chromatic);

    let light_sample = sample_wallpaper_file(&light_path).expect("sample light png");
    assert!(light_sample.average_luminance > 0.65);
    assert!(light_sample.chromatic);

    let base = ThemeConfig::default();
    let dark_derived = derive_wallpaper_theme(&base, dark_sample);
    let light_derived = derive_wallpaper_theme(&base, light_sample);
    assert!(dark_derived.bg_contrast >= MIN_ACCENT_CONTRAST);
    assert!(dark_derived.surface_contrast >= MIN_ACCENT_CONTRAST);
    assert!(light_derived.bg_contrast >= MIN_ACCENT_CONTRAST);
    assert!(light_derived.surface_contrast >= MIN_ACCENT_CONTRAST);
    assert_ne!(dark_derived.theme.accent, light_derived.theme.accent);

    // Apply through ActiveThemeState + StyleManager and restore fixed theme cleanly.
    let cfg_dir = tempfile::tempdir().expect("config dir");
    let paths = ConfigPaths::from_dir(cfg_dir.path());
    let mut theme_state = ActiveThemeState::new(base.clone());
    let mut style = StyleManager::load_or_default(&paths, theme_state.effective());
    assert!(style.current_css().contains(&base.accent));

    theme_state.apply_sample(dark_sample);
    assert!(
        style
            .reload(&paths, theme_state.effective())
            .expect("reload dark accent")
    );
    assert!(style.current_css().contains(&dark_derived.theme.accent));

    theme_state.restore_fixed();
    assert!(
        style
            .reload(&paths, theme_state.effective())
            .expect("reload fixed theme")
    );
    assert!(style.current_css().contains(&base.accent));
}

#[test]
fn rejects_corrupt_empty_relative_and_symlinked_wallpapers_without_leaking_paths() {
    let dir = tempfile::tempdir().expect("wallpaper security fixture");
    let secret_name = "private-vacation-photo.png";
    let real_dir = dir.path().join("real");
    fs::create_dir(&real_dir).expect("real dir");

    let valid_png = real_dir.join(secret_name);
    fs::write(&valid_png, encode_1x1_png(Rgb::new(0x33, 0x99, 0x66))).expect("valid png");

    let corrupt_png = real_dir.join("corrupt-secret.png");
    fs::write(&corrupt_png, b"not a valid image payload").expect("corrupt png");

    let empty_png = real_dir.join("empty-secret.png");
    fs::write(&empty_png, b"").expect("empty png");

    let linked_file = real_dir.join("linked-secret.png");
    symlink(&valid_png, &linked_file).expect("file symlink");

    let linked_dir = dir.path().join("linked-folder");
    symlink(&real_dir, &linked_dir).expect("dir symlink");

    // Non-regular FIFO (verifies non-blocking rejection without hanging).
    let fifo_path = real_dir.join("fifo-secret.png");
    let mkfifo_ok = std::process::Command::new("mkfifo")
        .arg(&fifo_path)
        .status()
        .is_ok_and(|s| s.success());
    assert!(mkfifo_ok, "mkfifo should succeed in tempdir");

    // Path traversal, control chars, oversized path, directory.
    let parent_traversal = real_dir.join("..").join("real").join(secret_name);
    let control_path = Path::new("/tmp/secret\nnewline.png");
    let huge_path = std::path::PathBuf::from(format!("/tmp/{}.png", "a".repeat(4200)));

    for bad_path in [
        corrupt_png.as_path(),
        empty_png.as_path(),
        linked_file.as_path(),
        &linked_dir.join(secret_name),
        fifo_path.as_path(),
        real_dir.as_path(),
        parent_traversal.as_path(),
        control_path,
        huge_path.as_path(),
        Path::new("relative/wallpaper.png"),
        &real_dir.join("does-not-exist.png"),
    ] {
        let err = sample_wallpaper_file(bad_path).expect_err("invalid wallpaper must fail");
        assert!(
            !err.contains("secret") && !err.contains(secret_name),
            "error message must not leak filesystem path: {err}"
        );
    }

    assert!(sample_wallpaper_bytes(b"").is_err());
    assert!(sample_wallpaper_bytes(b"corrupt").is_err());
    // Reject SVG/XML payloads before reaching GDK.
    assert!(
        sample_wallpaper_bytes(b"<svg xmlns='http://www.w3.org/2000/svg' width='10' height='10'/>")
            .is_err()
    );
}

#[test]
fn rejects_decompression_bomb_and_validates_raster_headers_pre_decode() {
    // 1. Decompression bomb PNG header declaring 32768x32768 (> 40 MP) in 24 bytes.
    let mut bomb_png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    bomb_png.extend_from_slice(&13u32.to_be_bytes());
    bomb_png.extend_from_slice(b"IHDR");
    bomb_png.extend_from_slice(&32_768u32.to_be_bytes());
    bomb_png.extend_from_slice(&32_768u32.to_be_bytes());
    assert_eq!(parse_raster_dimensions(&bomb_png), Ok((32_768, 32_768)));
    let err = sample_wallpaper_bytes(&bomb_png).expect_err("must reject 32768x32768 bomb");
    assert!(err.contains("dimensions exceed limit"), "got: {err}");

    // 2. Minimal JPEG SOF0 header: 1920x1080 valid, 10000x10000 rejected.
    let jpeg_hd = [
        0xff, 0xd8, // SOI
        0xff, 0xc0, 0x00, 0x0b, 0x08, // SOF0, len=11, 8-bit
        0x04, 0x38, // height = 1080
        0x07, 0x80, // width = 1920
        0x03, 0x01, 0x11, 0x00,
    ];
    assert_eq!(parse_raster_dimensions(&jpeg_hd), Ok((1920, 1080)));

    let jpeg_bomb = [
        0xff, 0xd8, 0xff, 0xc0, 0x00, 0x0b, 0x08, 0x27, 0x10, // 10000
        0x27, 0x10, // 10000 -> 100 MP
        0x03, 0x01, 0x11, 0x00,
    ];
    let err = sample_wallpaper_bytes(&jpeg_bomb).expect_err("must reject 100 MP JPEG");
    assert!(err.contains("dimensions exceed limit"), "got: {err}");

    // Oversized buffer > 32 MiB rejected before parsing.
    let oversized = vec![0u8; 32 * 1024 * 1024 + 1];
    let err = sample_wallpaper_bytes(&oversized).expect_err("must reject > 32 MiB buffer");
    assert!(err.contains("size limit"), "got: {err}");
}

// Header-only 3x2 fixtures for the parser, never passed to GDK.
const VP8: &[u8] = &[0x10, 0, 0, 0x9d, 1, 0x2a, 3, 0, 2, 0];
const VP8L: &[u8] = &[0x2f, 2, 0x40, 0, 0];
const VP8X: [u8; 10] = [0, 0, 0, 0, 2, 0, 0, 1, 0, 0];

fn webp(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
    let mut bytes = b"RIFF\0\0\0\0WEBP".to_vec();
    for &(kind, data) in chunks {
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(data);
        if data.len() % 2 == 1 {
            bytes.push(0);
        }
    }
    let size = (bytes.len() - 8) as u32;
    bytes[4..8].copy_from_slice(&size.to_le_bytes());
    bytes
}

#[test]
fn webp_parses_simple_and_matching_extended_static_images() {
    let mut canvas = VP8X;
    canvas[0] = 0x28; // ICC profile and EXIF metadata
    for image in [(b"VP8 ", VP8), (b"VP8L", VP8L)] {
        assert_eq!(parse_raster_dimensions(&webp(&[image])), Ok((3, 2)));
        let extended = webp(&[
            (b"VP8X", &canvas),
            (b"ICCP", b"abc"),
            image,
            (b"EXIF", b"xy"),
        ]);
        assert_eq!(parse_raster_dimensions(&extended), Ok((3, 2)));
    }
}

#[test]
fn webp_requires_one_bitstream_matching_the_canvas() {
    for image in [(b"VP8 ", VP8), (b"VP8L", VP8L)] {
        for axis in [4, 7] {
            let mut canvas = VP8X;
            canvas[axis] = 0;
            let bytes = webp(&[(b"VP8X", &canvas), image]);
            assert!(
                parse_raster_dimensions(&bytes).is_err(),
                "{image:?}, axis {axis}"
            );
        }
    }
    assert!(parse_raster_dimensions(&webp(&[(b"VP8X", &VP8X)])).is_err());
    let duplicate = webp(&[(b"VP8X", &VP8X), (b"VP8 ", VP8), (b"VP8L", VP8L)]);
    assert!(parse_raster_dimensions(&duplicate).is_err());
}

#[test]
fn webp_rejects_animation_even_with_a_matching_static_image() {
    let mut animated = VP8X;
    animated[0] = 0x02;
    let flagged = webp(&[(b"VP8X", &animated), (b"VP8L", VP8L)]);
    assert!(parse_raster_dimensions(&flagged).is_err());
    for kind in [b"ANIM", b"ANMF"] {
        let unflagged = webp(&[(b"VP8X", &VP8X), (b"VP8 ", VP8), (kind, &[])]);
        assert!(parse_raster_dimensions(&unflagged).is_err());
    }
}

#[test]
fn webp_requires_exact_vp8x_size() {
    let mut extended = VP8X.to_vec();
    extended.push(0);
    for payload in [&VP8X[..9], &extended[..]] {
        let bytes = webp(&[(b"VP8X", payload), (b"VP8 ", VP8)]);
        assert!(
            parse_raster_dimensions(&bytes).is_err(),
            "size {}",
            payload.len()
        );
    }
}

#[test]
fn webp_checks_riff_and_padded_chunk_bounds_through_the_last_chunk() {
    let bytes = webp(&[(b"VP8X", &VP8X), (b"VP8L", VP8L), (b"EXIF", b"abc")]);
    for offset in [4, 34, 48] {
        // RIFF, VP8L and trailing EXIF sizes
        let mut malformed = bytes.clone();
        malformed[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(
            parse_raster_dimensions(&malformed).is_err(),
            "offset {offset}"
        );
    }
    let mut unpadded = webp(&[(b"VP8L", VP8L)]);
    unpadded.pop();
    let size = (unpadded.len() - 8) as u32;
    unpadded[4..8].copy_from_slice(&size.to_le_bytes());
    assert!(parse_raster_dimensions(&unpadded).is_err());
    let short = webp(&[(b"VP8X", &VP8X), (b"VP8 ", &VP8[..9]), (b"EXIF", b"xy")]);
    assert!(parse_raster_dimensions(&short).is_err());
}

#[test]
fn style_manager_in_memory_theme_apply_survives_broken_disk_style_css() {
    let cfg_dir = tempfile::tempdir().expect("config dir");
    let paths = ConfigPaths::from_dir(cfg_dir.path());
    fs::write(
        &paths.style_file,
        ".custom-marker { color: @rusti_accent; }\n",
    )
    .expect("valid css");

    let base = ThemeConfig::default();
    let mut style = StyleManager::load_or_default(&paths, &base);
    assert!(style.last_error().is_none());
    assert!(style.current_css().contains(".custom-marker"));

    // Corrupt/empty style.css on disk after initial load.
    fs::write(&paths.style_file, "").expect("empty style.css on disk");

    // In-memory theme update (wallpaper accent or fixed restore) succeeds without touching disk
    // and keeps both the loaded user CSS and clean last_error().
    let mut derived = base.clone();
    derived.accent = "#88c0d0".to_owned();
    assert!(
        style
            .apply_theme_with_validator(&derived, |_| Ok(()))
            .expect("in-memory derived apply")
    );
    assert!(style.current_css().contains("#88c0d0"));
    assert!(style.current_css().contains(".custom-marker"));
    assert!(style.last_error().is_none());

    assert!(
        style
            .apply_theme_with_validator(&base, |_| Ok(()))
            .expect("in-memory fixed restore")
    );
    assert!(style.current_css().contains(&base.accent));
    assert!(style.last_error().is_none());
}
