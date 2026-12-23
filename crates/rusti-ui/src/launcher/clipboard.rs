//! cliphist owns the bytes. Keep only salted fingerprints of explicit pins.
use super::{
    backend::{Result, process},
    folders,
    model::{Item, Target},
    providers::{History, LauncherProvider},
    rotation,
};
use gtk4::{gdk, glib, prelude::*};
use std::{io::Write, os::unix::fs::MetadataExt, path::Path, sync::Mutex, time::Duration};
use tokio::process::Command;

const STALE: &str = "Clipboard entry unavailable · reopen to refresh";
const STATE: &str = "Cannot access clipboard pins";
const LIMIT: usize = 16 * 1024 * 1024;
const MAX_PINS: usize = 16;
static LOCK: Mutex<()> = Mutex::new(());

// IDs change when wl-paste stores a copied entry again. Match the preview
// first to avoid decoding unrelated history, then verify the complete bytes.
struct Pins(String, Vec<(String, String)>);
impl Default for Pins {
    fn default() -> Self {
        Self(glib::uuid_string_random().to_string(), Vec::new())
    }
}
impl Pins {
    fn hash(&self, bytes: &[u8]) -> String {
        let mut h = glib::Checksum::new(glib::ChecksumType::Sha256).expect("GLib SHA-256");
        h.update(self.0.as_bytes());
        h.update(bytes);
        h.string().expect("SHA-256").to_string()
    }
    fn preview(&self, line: &str) -> String {
        self.hash(preview(line).as_bytes())
    }
    fn matches(&self, line: &str, data: &[u8]) -> bool {
        self.1.contains(&(self.preview(line), self.hash(data)))
    }
    fn toggle(&mut self, line: &str, data: &[u8]) -> Result<()> {
        let key = (self.preview(line), self.hash(data));
        if let Some(i) = self.1.iter().position(|k| k == &key) {
            self.1.remove(i);
        } else if self.1.len() >= MAX_PINS {
            return Err("Unpin an item first · limit 16");
        } else {
            self.1.push(key);
        }
        Ok(())
    }
    fn load(file: &Path) -> Result<Self> {
        let meta = match file.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            other => other.map_err(|_| STATE)?,
        };
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.mode() & 0o077 != 0
            || meta.uid() != rustix::process::geteuid().as_raw()
        {
            return Err(STATE);
        }
        let bytes = rotation::read_safe_bounded_file(file, 4096).ok_or(STATE)?;
        let (salt, keys): (String, Vec<(String, String)>) =
            serde_json::from_slice(&bytes).map_err(|_| STATE)?;
        let valid = |k: &str| k.len() == 64 && k.bytes().all(|c| c.is_ascii_hexdigit());
        if salt.len() != 36
            || keys.len() > MAX_PINS
            || !keys.iter().all(|(a, b)| valid(a) && valid(b))
        {
            return Err(STATE);
        }
        Ok(Self(salt, keys))
    }
    fn save(&self, file: &Path) -> Result<()> {
        let dir = file.parent().ok_or(STATE)?;
        if !folders::check_directory(dir, true) {
            return Err(STATE);
        }
        let meta = dir.metadata().map_err(|_| STATE)?;
        if meta.mode() & 0o022 != 0 || meta.uid() != rustix::process::geteuid().as_raw() {
            return Err(STATE);
        }
        Self::load(file)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|_| STATE)?;
        tmp.write_all(&serde_json::to_vec(&(&self.0, &self.1)).map_err(|_| STATE)?)
            .map_err(|_| STATE)?;
        tmp.persist(file).map_err(|_| STATE)?;
        Ok(())
    }
}
fn preview(line: &str) -> &str {
    line.split_once('\t').map_or("", |(_, p)| p)
}
fn current(record: &str, list: &str) -> bool {
    list.lines().any(|row| row == record)
}
fn state() -> std::path::PathBuf {
    folders::state_dir().join("clipboard-pins.json")
}
// Some cliphist versions print raw bytes for unrecognized formats. Never
// repair an ID/preview with lossy UTF-8 or discard unrelated valid rows.
fn list_text(data: &[u8]) -> String {
    data.split_inclusive(|&b| b == b'\n')
        .filter(|row| !row.contains(&0))
        .filter_map(|row| std::str::from_utf8(row).ok())
        .collect()
}
async fn list() -> Result<String> {
    let mut cmd = Command::new("cliphist");
    cmd.arg("list");
    let data = process(cmd, vec![], 2 * 1024 * 1024)
        .await
        .map_err(|_| "Clipboard unavailable · check cliphist")?;
    Ok(list_text(&data))
}
async fn decode(line: &str) -> Result<Vec<u8>> {
    let mut cmd = Command::new("cliphist");
    cmd.arg("decode");
    let data = process(cmd, format!("{line}\n").into_bytes(), LIMIT)
        .await
        .map_err(|_| STALE)?;
    if data.is_empty() {
        return Err(STALE);
    }
    Ok(data)
}
async fn pins() -> Result<Pins> {
    tokio::task::spawn_blocking(|| Pins::load(&state()))
        .await
        .map_err(|_| STATE)?
}

pub(super) async fn items() -> Result<Vec<Item>> {
    let mut rows = History(&list().await?).items();
    let Ok(pins) = pins().await else {
        return Ok(rows);
    };
    if pins.1.is_empty() {
        return Ok(rows);
    }
    // Bound work even for hundreds of colliding, truncated previews.
    let verify = async {
        let mut remaining = MAX_PINS * 2;
        for row in &mut rows {
            let Target::Clip(line) = &row.target else {
                continue;
            };
            let key = pins.preview(line);
            if !pins.1.iter().any(|(prefix, _)| *prefix == key) {
                continue;
            }
            if let Ok(bytes) = decode(line).await
                && pins.matches(line, &bytes)
            {
                row.target = Target::PinnedClip(line.clone());
            }
            remaining -= 1;
            if remaining == 0 {
                break;
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), verify).await;
    Ok(rows)
}

pub(super) async fn toggle(line: String, was_pinned: bool) -> Result<()> {
    let bytes = decode(&line).await?;
    let live = list().await?;
    if !current(&line, &live) {
        return Err(STALE);
    }
    tokio::task::spawn_blocking(move || {
        let _guard = LOCK.lock().map_err(|_| STATE)?;
        let file = state();
        let mut pins = Pins::load(&file)?;
        if pins.matches(&line, &bytes) != was_pinned {
            return Err(if was_pinned {
                STALE
            } else {
                "Already pinned · verification limit reached"
            });
        }
        // Forget vanished preview keys on an explicit edit, never while browsing.
        let live_keys: std::collections::HashSet<_> = live
            .lines()
            .take(10000)
            .map(|row| pins.preview(row))
            .collect();
        if live.lines().count() <= 10000 {
            pins.1.retain(|(prefix, _)| live_keys.contains(prefix));
        }
        pins.toggle(&line, &bytes)?;
        pins.save(&file)
    })
    .await
    .map_err(|_| STATE)?
}

pub(super) async fn checked(line: &str, pinned: bool) -> Result<Vec<u8>> {
    let bytes = decode(line).await?;
    if !current(line, &list().await?) || (pinned && !pins().await?.matches(line, &bytes)) {
        return Err(STALE);
    }
    Ok(bytes)
}

pub(super) fn category(line: &str) -> u8 {
    if is_image(line) {
        return 3;
    }
    let text = preview(line).trim_start();
    if text.starts_with("https://") || text.starts_with("http://") {
        2
    } else {
        1
    }
}

pub(super) fn is_image(line: &str) -> bool {
    let p = preview(line);
    p.starts_with("[[ binary data ")
        && p.ends_with(" ]]")
        && p.split_ascii_whitespace()
            .any(|part| matches!(part, "png" | "jpeg" | "jpg" | "webp"))
}
fn allowed(data: &[u8]) -> bool {
    data.len() <= 8 * 1024 * 1024
        && crate::wallpaper_accent::parse_raster_dimensions(data).is_ok_and(|(w, h)| {
            w > 0 && h > 0 && w <= 8192 && h <= 8192 && u64::from(w) * u64::from(h) <= 8_000_000
        })
}

pub(super) async fn image(line: String, pinned: bool) -> Result<gdk::Texture> {
    const ERROR: &str = "Preview unavailable";
    static SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let slot = SLOT.acquire().await.map_err(|_| ERROR)?;
    let bytes = checked(&line, pinned).await?;
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        if !allowed(&bytes) {
            return Err(ERROR);
        }
        let texture =
            gdk::Texture::from_bytes(&glib::Bytes::from_owned(bytes)).map_err(|_| ERROR)?;
        if i64::from(texture.width()) * i64::from(texture.height()) > 8_000_000 {
            return Err(ERROR);
        }
        Ok(texture)
    })
    .await
    .map_err(|_| ERROR)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn pins_survive_renumbering_without_pinning_similar_or_deleted_entries() {
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("pins");
        let line = "13\tSensitive preview";
        let bytes = b"Sensitive preview with a private suffix";
        let mut pins = Pins::default();
        pins.toggle(line, bytes).expect("pin");
        pins.save(&file).expect("save");
        let data = std::fs::read_to_string(&file).expect("state");
        assert!(!data.contains("Sensitive") && !data.contains("suffix"));
        assert_eq!(
            file.metadata().expect("mode").permissions().mode() & 0o777,
            0o600
        );
        let mut loaded = Pins::load(&file).expect("load");
        assert!(loaded.matches("15\tSensitive preview", bytes));
        assert!(!loaded.matches(line, b"Sensitive preview truncated"));
        assert!(!loaded.matches("13\tdifferent", bytes));
        assert!(current("15\tSensitive preview", "15\tSensitive preview\n"));
        assert!(!current(line, "13\tdifferent\n"));
        assert!(!current(line, ""));
        loaded
            .toggle("15\tSensitive preview", bytes)
            .expect("unpin");
        assert!(!loaded.matches(line, bytes));
    }

    #[test]
    fn invalid_binary_rows_do_not_hide_valid_history() {
        let data = b"4\tnew\n3\tRIFF\xff\0\0\0WEBP\n2\tbad\0text\n1\told\n";
        assert_eq!(list_text(data), "4\tnew\n1\told\n");
    }

    #[test]
    fn full_pin_set_allows_removal_without_silently_evicting_another_pin() {
        let mut pins = Pins::default();
        for i in 0..MAX_PINS {
            pins.toggle("1\tshared", &[i as u8]).expect("pin");
        }
        assert!(pins.toggle("2\tnew", b"new").is_err());
        pins.toggle("1\tshared", &[0]).expect("remove");
        pins.toggle("2\tnew", b"new").expect("add");
        assert_eq!(pins.1.len(), MAX_PINS);
    }

    #[test]
    fn unsafe_or_corrupt_pin_state_is_not_overwritten() {
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("pins");
        let target = dir.path().join("target");
        std::fs::write(&target, "invalid").expect("seed");
        symlink(&target, &file).expect("link");
        assert!(Pins::load(&target).is_err());
        assert!(Pins::load(&file).is_err());
        assert!(Pins::default().save(&file).is_err());
        assert_eq!(std::fs::read_to_string(target).expect("read"), "invalid");
    }

    #[test]
    fn filters_only_use_local_previews() {
        assert_eq!(category("9\thttps://example.org"), 2);
        assert_eq!(category("8\t[[ binary data 114 B png 42x31 ]]"), 3);
        assert_eq!(category("7\tnotes about https://example.org"), 1);
    }
    #[test]
    fn preview_is_bounded_and_raster_only() {
        assert!(is_image("8\t[[ binary data 114 B png 42x31 ]]"));
        assert!(!is_image("8\tnot an image.png"));
        assert!(!is_image("8\t[[ binary data 11 B ]]"));
        assert!(!allowed(b"<svg></svg>"));
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x07\x80\0\0\x04\x38".to_vec();
        assert!(allowed(&png));
        png[16] = 1;
        assert!(!allowed(&png));
    }
}
