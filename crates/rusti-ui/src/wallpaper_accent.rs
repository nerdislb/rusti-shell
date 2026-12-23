//! Safe bounded wallpaper decoding into RGBA8 samples for optional accent derivation.
//!
//! Validates every path component against symlinks (with `O_NOFOLLOW | O_NONBLOCK` and
//! `/proc/self/fd` verification), enforces raster-only header dimensions before decoding to
//! prevent decompression bombs, bounds file reads and decoded pixel counts, and decodes images
//! via GDK (`Texture::from_bytes` + `TextureDownloader` in straight RGBA8) without invoking
//! shells or exposing raw file paths in error messages.

use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use gtk4::{gdk, glib, prelude::*};
use rusti_core::{WallpaperSample, extract_dominant_accent_strided};

const MAX_PATH_BYTES: usize = 4096;
const MAX_WALLPAPER_BYTES: u64 = 32 * 1024 * 1024;
const MAX_WALLPAPER_PIXELS: u64 = 40_000_000;

/// Reads and samples a local regular wallpaper image file into a [`WallpaperSample`].
///
/// Rejects relative paths, symlinks (in the file or any parent directory), non-regular files
/// (directories, FIFOs, devices), oversized files (> 32 MiB), non-raster formats (e.g. SVG),
/// corrupt images, and oversized pixel dimensions (> 40 MP, checked before decoding).
/// Error messages intentionally omit the filesystem path to preserve privacy.
pub fn sample_wallpaper_file(path: &Path) -> Result<WallpaperSample, String> {
    let bytes = read_safe_wallpaper_bytes(path)?;
    sample_wallpaper_bytes(&bytes)
}

/// Decodes raw raster image bytes (`PNG`, `JPEG`, or static `WebP`) into a [`WallpaperSample`].
///
/// Enforces format allowlisting and the 40 MP dimension cap from the container header **before**
/// invoking GDK decoding so compressed decompression bombs cannot exhaust memory.
pub fn sample_wallpaper_bytes(bytes: &[u8]) -> Result<WallpaperSample, String> {
    if bytes.is_empty() {
        return Err("wallpaper file is empty".to_owned());
    }
    if bytes.len() as u64 > MAX_WALLPAPER_BYTES {
        return Err("wallpaper file exceeds size limit".to_owned());
    }

    let (header_w, header_h) = parse_raster_dimensions(bytes)?;
    validate_dimensions(header_w, header_h)?;

    let gbytes = glib::Bytes::from(bytes);
    let texture = gdk::Texture::from_bytes(&gbytes)
        .map_err(|_| "failed to decode wallpaper image".to_owned())?;

    let width = u32::try_from(texture.width())
        .ok()
        .filter(|&w| w > 0)
        .ok_or_else(|| "wallpaper image has invalid width".to_owned())?;
    let height = u32::try_from(texture.height())
        .ok()
        .filter(|&h| h > 0)
        .ok_or_else(|| "wallpaper image has invalid height".to_owned())?;
    validate_dimensions(width, height)?;

    let mut downloader = gdk::TextureDownloader::new(&texture);
    downloader.set_format(gdk::MemoryFormat::R8g8b8a8);
    let (pixels, stride) = downloader.download_bytes();

    extract_dominant_accent_strided(pixels.as_ref(), width, height, stride)
        .map_err(|err| err.to_string())
}

/// Extracts `(width, height)` from a PNG, JPEG, or WebP header without decoding pixel data.
pub fn parse_raster_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        parse_png_dimensions(bytes)
    } else if bytes.starts_with(&[0xff, 0xd8]) {
        parse_jpeg_dimensions(bytes)
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        parse_webp_dimensions(bytes)
    } else {
        Err("unsupported wallpaper image format".to_owned())
    }
}

fn validate_dimensions(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err("wallpaper image has invalid dimensions".to_owned());
    }
    if u64::from(width).saturating_mul(u64::from(height)) > MAX_WALLPAPER_PIXELS {
        return Err("wallpaper image dimensions exceed limit".to_owned());
    }
    Ok(())
}

fn parse_png_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    if bytes.len() < 24 {
        return Err("failed to parse PNG wallpaper header".to_owned());
    }
    let chunk_len = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if chunk_len < 13 || &bytes[12..16] != b"IHDR" {
        return Err("failed to parse PNG wallpaper header".to_owned());
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Ok((width, height))
}

fn parse_jpeg_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    let mut i = 2usize;
    while i < bytes.len() {
        if bytes[i] != 0xff {
            return Err("failed to parse JPEG wallpaper header".to_owned());
        }
        while i < bytes.len() && bytes[i] == 0xff {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        // Standalone markers with no payload length.
        if marker == 0x00 || marker == 0x01 || (0xd0..=0xd8).contains(&marker) {
            continue;
        }
        // End of image or start of scan reached before finding any SOF frame header.
        if marker == 0xd9 || marker == 0xda {
            break;
        }
        if i + 2 > bytes.len() {
            return Err("failed to parse JPEG wallpaper header".to_owned());
        }
        let seg_len = usize::from(u16::from_be_bytes([bytes[i], bytes[i + 1]]));
        if seg_len < 2 || i.saturating_add(seg_len) > bytes.len() {
            return Err("failed to parse JPEG wallpaper header".to_owned());
        }
        if matches!(
            marker,
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf
        ) {
            if seg_len < 7 {
                return Err("failed to parse JPEG wallpaper header".to_owned());
            }
            let height = u32::from(u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]));
            let width = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
            return Ok((width, height));
        }
        i += seg_len;
    }
    Err("failed to parse JPEG wallpaper header".to_owned())
}

fn parse_webp_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    let invalid = || "failed to parse WebP wallpaper header".to_owned();
    // The caller already checked the 12-byte RIFF/WEBP signature.
    let riff_size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if riff_size as usize != bytes.len() - 8 || bytes.len() as u64 > MAX_WALLPAPER_BYTES {
        return Err(invalid());
    }

    let mut chunks = &bytes[12..];
    let mut canvas = None;
    let mut image = None;
    // Consume a full chunk header even for empty metadata, and check padding separately.
    while !chunks.is_empty() {
        let (kind, rest) = chunks.split_first_chunk::<4>().ok_or_else(invalid)?;
        let (size, rest) = rest.split_first_chunk::<4>().ok_or_else(invalid)?;
        let len = u32::from_le_bytes(*size) as usize;
        let (data, rest) = rest.split_at_checked(len).ok_or_else(invalid)?;
        chunks = if len % 2 == 1 {
            rest.strip_prefix(&[0]).ok_or_else(invalid)?
        } else {
            rest
        };

        match kind {
            b"ANIM" | b"ANMF" => return Err(invalid()),
            b"VP8X" => {
                const ANIMATION_FLAG: u8 = 0x02;
                if canvas.is_some()
                    || image.is_some()
                    || data.len() != 10
                    || data[0] & ANIMATION_FLAG != 0
                {
                    return Err(invalid());
                }
                let width = u32::from_le_bytes([data[4], data[5], data[6], 0]) + 1;
                let height = u32::from_le_bytes([data[7], data[8], data[9], 0]) + 1;
                canvas = Some((width, height));
            }
            b"VP8 " => {
                if image.is_some() || data.len() < 10 || data[3..6] != [0x9d, 0x01, 0x2a] {
                    return Err(invalid());
                }
                let width = u32::from(u16::from_le_bytes([data[6], data[7]]) & 0x3fff);
                let height = u32::from(u16::from_le_bytes([data[8], data[9]]) & 0x3fff);
                image = Some((width, height));
            }
            b"VP8L" => {
                if image.is_some() || data.len() < 5 || data[0] != 0x2f {
                    return Err(invalid());
                }
                let bits = u32::from_le_bytes([data[1], data[2], data[3], data[4]]);
                image = Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1));
            }
            _ if canvas.is_none() && image.is_none() => return Err(invalid()),
            _ => (), // Metadata and other ancillary chunks.
        }
    }

    // Only the bitstream describes the pixels the decoder will allocate.
    let dimensions = image.ok_or_else(invalid)?;
    if canvas.is_some_and(|size| size != dimensions) {
        return Err(invalid());
    }
    Ok(dimensions)
}

fn read_safe_wallpaper_bytes(path: &Path) -> Result<Vec<u8>, String> {
    let path_str = path
        .to_str()
        .ok_or_else(|| "wallpaper path must be valid UTF-8".to_owned())?;
    if !path.is_absolute()
        || path_str.len() > MAX_PATH_BYTES
        || path_str.chars().any(char::is_control)
        || !is_normalized_absolute(path)
    {
        return Err("wallpaper path must be a valid absolute path".to_owned());
    }

    let parent = path
        .parent()
        .ok_or_else(|| "wallpaper path must point to a file".to_owned())?;
    if !is_safe_directory(parent) {
        return Err("wallpaper folder must not traverse symlinks".to_owned());
    }

    let lmeta = path
        .symlink_metadata()
        .map_err(|_| "wallpaper file is unavailable".to_owned())?;
    if !lmeta.is_file() {
        return Err("wallpaper path must be a regular file without symlinks".to_owned());
    }
    if lmeta.len() == 0 {
        return Err("wallpaper file is empty".to_owned());
    }
    if lmeta.len() > MAX_WALLPAPER_BYTES {
        return Err("wallpaper file exceeds size limit".to_owned());
    }

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(safe_open_flags())
        .open(path)
        .map_err(|_| "wallpaper file is unreadable".to_owned())?;

    let fmeta = file
        .metadata()
        .map_err(|_| "wallpaper file metadata unavailable".to_owned())?;
    if !fmeta.is_file() || fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
        return Err("wallpaper file changed unexpectedly".to_owned());
    }

    // Atomically verify the kernel-resolved path of the opened descriptor matches the
    // normalized symlink-free path, closing parent-directory swap TOCTOU windows.
    let fd_path = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
        .map_err(|_| "wallpaper file path verification failed".to_owned())?;
    if fd_path != path || !is_safe_directory(parent) {
        return Err("wallpaper folder must not traverse symlinks".to_owned());
    }

    let mut buf = Vec::with_capacity((lmeta.len() as usize).min(1024 * 1024));
    file.take(MAX_WALLPAPER_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|_| "failed reading wallpaper file".to_owned())?;
    if buf.is_empty() {
        return Err("wallpaper file is empty".to_owned());
    }
    if buf.len() as u64 > MAX_WALLPAPER_BYTES {
        return Err("wallpaper file exceeds size limit".to_owned());
    }
    Ok(buf)
}

fn safe_open_flags() -> i32 {
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "riscv64",
            target_arch = "loongarch64",
            target_arch = "s390x"
        )
    ))]
    {
        // O_NONBLOCK (0o4000) | O_NOFOLLOW (0o400000)
        0o4000 | 0o400000
    }
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        )
    ))]
    {
        // O_NONBLOCK (0o4000) | O_NOFOLLOW (0o100000)
        0o4000 | 0o100000
    }
    #[cfg(not(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "riscv64",
            target_arch = "loongarch64",
            target_arch = "s390x",
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        )
    )))]
    {
        0
    }
}

fn is_normalized_absolute(path: &Path) -> bool {
    let mut comps = path.components();
    if comps.next() != Some(Component::RootDir) {
        return false;
    }
    let mut has_normal = false;
    for component in comps {
        match component {
            Component::Normal(_) => has_normal = true,
            _ => return false,
        }
    }
    has_normal
}

fn is_safe_directory(dir: &Path) -> bool {
    let mut acc = PathBuf::new();
    dir.is_absolute()
        && dir.components().all(|component| {
            if matches!(component, Component::ParentDir | Component::CurDir) {
                return false;
            }
            acc.push(component);
            acc.symlink_metadata().is_ok_and(|m| m.is_dir())
        })
}
