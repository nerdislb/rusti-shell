//! Wallpaper favorites persistence, verified candidate collection, and optional rotation scheduler.
//!
//! Operates without GTK widgets so every path-safety, missing/unreadable/corrupt file skipping,
//! empty collection, manual selection precedence, and disable/cancel invariant can be tested
//! headlessly.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use rusti_core::config::{LauncherConfig, WallpaperCollection};

use super::backend::{Result, WallpaperCmdError};
use super::folders;

const MAX_FAVORITES: usize = 2000;
const MAX_FAVORITES_BYTES: u64 = 1024 * 1024;
const MAX_COLLECTION_ITEMS: usize = 2000;
const MAX_CORRUPT_SKIPS_PER_TICK: usize = 8;

static FAVORITES_LOCK: Mutex<()> = Mutex::new(());

/// Returns the private per-user state file storing wallpaper favorite paths.
#[must_use]
pub fn favorites_file() -> PathBuf {
    folders::state_dir().join("wallpaper-favorites.json")
}

/// Returns `true` when `path` has a supported local wallpaper image extension (`png`, `jpg`,
/// `jpeg`, or `webp`).
#[must_use]
pub fn is_supported_image_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp"
            )
        })
}

/// Returns `true` when `path` is a strictly normalized absolute UTF-8 file path
/// (no `.`, `..`, empty `//` or trailing `/` segments, or control characters).
#[must_use]
pub fn is_normalized_absolute(path: &Path) -> bool {
    let Some(raw) = path.to_str() else {
        return false;
    };
    folders::valid_path(path)
        && raw.starts_with('/')
        && raw.len() > 1
        && raw[1..]
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// Safely reads a bounded local regular file without following symlinks, blocking on FIFOs,
/// or accepting parent-directory symlink swaps.
pub(super) fn read_safe_bounded_file(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    if !is_normalized_absolute(path) {
        return None;
    }
    let parent = path.parent()?;
    if !folders::safe_directory(parent) {
        return None;
    }
    let lmeta = path.symlink_metadata().ok()?;
    if !lmeta.is_file() || lmeta.len() > max_bytes {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(safe_open_flags())
        .open(path)
        .ok()?;
    let fmeta = file.metadata().ok()?;
    if !fmeta.is_file()
        || fmeta.len() > max_bytes
        || fmeta.dev() != lmeta.dev()
        || fmeta.ino() != lmeta.ino()
    {
        return None;
    }
    let fd_path = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()?;
    if fd_path.as_os_str() != path.as_os_str() || !folders::safe_directory(parent) {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    Some(bytes)
}

/// Returns `true` when `path` points to a real, readable, non-empty local regular wallpaper image
/// without traversing any symlinks in its ancestors or leaf.
///
/// Missing files, unreadable files (e.g. `chmod 000`), symlinks, directories, FIFOs, empty files,
/// non-normalized paths, and unsupported extensions all return `false` without blocking or leaking
/// paths.
#[must_use]
pub fn is_valid_wallpaper_file(path: &Path) -> bool {
    if !is_normalized_absolute(path) || !is_supported_image_extension(path) {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    if !folders::safe_directory(parent) {
        return false;
    }
    let Ok(lmeta) = path.symlink_metadata() else {
        return false;
    };
    if !lmeta.is_file() || lmeta.len() == 0 {
        return false;
    }
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(safe_open_flags())
        .open(path)
    else {
        return false;
    };
    let Ok(fmeta) = file.metadata() else {
        return false;
    };
    if !fmeta.is_file()
        || fmeta.len() == 0
        || fmeta.dev() != lmeta.dev()
        || fmeta.ino() != lmeta.ino()
    {
        return false;
    }
    let Ok(fd_path) = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())) else {
        return false;
    };
    fd_path.as_os_str() == path.as_os_str() && folders::safe_directory(parent)
}

/// Persisted set of user-marked favorite wallpaper paths.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Favorites {
    paths: BTreeSet<PathBuf>,
}

impl Favorites {
    /// Loads favorites from `state_path` without following symlinks.
    ///
    /// Missing, unreadable, corrupt, or symlinked state files degrade safely to an empty set.
    #[must_use]
    pub fn load(state_path: &Path) -> Self {
        let _guard = FAVORITES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        Self::load_locked(state_path).unwrap_or_default()
    }

    // Readers can show an empty list on error. Writers must never replace a
    // file we couldn't read, and must hold the same lock through the rename.
    fn load_locked(state_path: &Path) -> Result<Self> {
        const FAILED: &str = "Cannot read favorites";
        let Some(bytes) = read_safe_bounded_file(state_path, MAX_FAVORITES_BYTES) else {
            return match state_path.symlink_metadata() {
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
                _ => Err(FAILED),
            };
        };
        let raw: Vec<PathBuf> = serde_json::from_slice(&bytes).map_err(|_| FAILED)?;
        if raw.len() > MAX_FAVORITES
            || raw
                .iter()
                .any(|path| !is_normalized_absolute(path) || !is_supported_image_extension(path))
        {
            return Err(FAILED);
        }
        Ok(Self {
            paths: raw.into_iter().collect(),
        })
    }

    /// Saves favorites atomically with `0o600` file permissions and `0o700` parent directories,
    /// refusing any symlink in the parent chain or target file.
    fn save_locked(&self, state_path: &Path) -> Result<()> {
        const FAILED: &str = "Cannot save favorites";
        if !is_normalized_absolute(state_path) {
            return Err(FAILED);
        }
        let parent = state_path.parent().ok_or(FAILED)?;
        if !folders::check_directory(parent, true) {
            return Err(FAILED);
        }
        match state_path.symlink_metadata() {
            Ok(m) if m.is_file() => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            _ => return Err(FAILED),
        }
        let ordered: Vec<&Path> = self.paths.iter().map(PathBuf::as_path).collect();
        let data = serde_json::to_vec(&ordered).map_err(|_| FAILED)?;
        if data.len() as u64 > MAX_FAVORITES_BYTES {
            return Err("Favorites limit reached");
        }
        let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|_| FAILED)?;
        temp.write_all(&data).map_err(|_| FAILED)?;
        temp.persist(state_path).map_err(|_| FAILED)?;
        Ok(())
    }

    /// Returns `true` if `path` is marked as a favorite.
    #[must_use]
    pub fn contains(&self, path: &Path) -> bool {
        self.paths.contains(path)
    }

    /// Returns the number of stored favorite paths.
    #[must_use]
    pub fn len(&self) -> usize {
        self.paths.len()
    }

    /// Returns `true` when no favorites are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// Iterates over all stored favorite paths in sorted order.
    pub fn iter(&self) -> impl Iterator<Item = &Path> {
        self.paths.iter().map(PathBuf::as_path)
    }

    /// Marks or unmarks `path` as a favorite and persists the updated set to `state_path`.
    ///
    /// Serialized across threads via an internal lock so concurrent launcher and CLI toggles
    /// never lose updates. Removing an existing favorite succeeds even if the underlying file
    /// was already deleted. Adding a new favorite requires [`is_valid_wallpaper_file`] and
    /// enforces [`MAX_FAVORITES`].
    pub fn toggle(state_path: &Path, path: &Path) -> Result<bool> {
        let _guard = FAVORITES_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut store = Self::load_locked(state_path)?;
        let now_favorite = if store.paths.remove(path) {
            false
        } else {
            if !is_valid_wallpaper_file(path) {
                return Err("Favorite must be a readable local wallpaper image");
            }
            if store.paths.len() >= MAX_FAVORITES {
                return Err("Favorites limit reached");
            }
            store.paths.insert(path.to_path_buf());
            true
        };
        store.save_locked(state_path)?;
        Ok(now_favorite)
    }
}

/// Collects valid, readable, symlink-free wallpaper candidates for `collection`.
///
/// Missing, unreadable, symlinked, or non-regular files are skipped cleanly.
/// Returns an empty `Vec` when the collection or folder is empty or unavailable.
#[must_use]
pub fn collect_candidates(
    active_dir: &Path,
    favorites: &Favorites,
    collection: WallpaperCollection,
) -> Vec<PathBuf> {
    let mut rows: Vec<PathBuf> = match collection {
        WallpaperCollection::All => {
            let Ok(entries) = folders::open(active_dir) else {
                return Vec::new();
            };
            entries
                .flatten()
                .filter_map(|entry| {
                    let path = entry.path();
                    let name = entry.file_name().into_string().ok()?;
                    if name.starts_with('.') || !is_valid_wallpaper_file(&path) {
                        return None;
                    }
                    Some(path)
                })
                .take(MAX_COLLECTION_ITEMS)
                .collect()
        }
        WallpaperCollection::Favorites => favorites
            .iter()
            .filter(|path| is_valid_wallpaper_file(path))
            .take(MAX_COLLECTION_ITEMS)
            .map(Path::to_path_buf)
            .collect(),
    };
    rows.sort_by_cached_key(|path| {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        (name, path.to_string_lossy().to_lowercase())
    });
    rows
}

/// Computes the deterministic ordered sequence of candidate wallpapers to attempt next.
///
/// - Empty collection returns an empty list.
/// - Single-item collection returns that item only if it is not already `current`.
/// - Multi-item collection starts immediately after `current` and wraps around, omitting `current`
///   so rotation always advances to a different wallpaper when one is available.
#[must_use]
pub fn rotation_order(candidates: &[PathBuf], current: Option<&Path>) -> Vec<PathBuf> {
    match candidates {
        [] => Vec::new(),
        [only] => {
            if current.is_some_and(|c| c == only.as_path()) {
                Vec::new()
            } else {
                vec![only.clone()]
            }
        }
        many => {
            if let Some(pos) = current.and_then(|c| many.iter().position(|p| p.as_path() == c)) {
                let mut ordered = Vec::with_capacity(many.len() - 1);
                ordered.extend(many[pos + 1..].iter().cloned());
                ordered.extend(many[..pos].iter().cloned());
                ordered
            } else {
                many.to_vec()
            }
        }
    }
}

/// Executes a single wallpaper rotation step against `collection` and `config.wallpaper_command`.
///
/// - Handles empty collections gracefully by returning `Ok(None)`.
/// - Skips files that vanish or become unreadable mid-tick without aborting rotation.
/// - Skips up to [`MAX_CORRUPT_SKIPS_PER_TICK`] helper-rejected images so a single corrupt file
///   cannot permanently wedge rotation, while failing immediately if the helper is unconfigured,
///   missing, or timed out.
/// - Returns `Ok(Some(applied_path))` when a wallpaper was successfully applied.
pub async fn rotate_once(
    config: &LauncherConfig,
    folder_state: &Path,
    favorites_state: &Path,
    current: Option<&Path>,
) -> Result<Option<PathBuf>> {
    if config
        .wallpaper_command
        .first()
        .is_none_or(String::is_empty)
    {
        return Err("Set launcher.wallpaper_command in config.toml");
    }

    let configured_dir = config.wallpaper_dir.clone();
    let folder_state = folder_state.to_path_buf();
    let favorites_state = favorites_state.to_path_buf();
    let collection = config.wallpaper_rotation_collection;
    let current_owned = current.map(Path::to_path_buf);

    let candidates = tokio::task::spawn_blocking(move || {
        let active_dir = folders::active(&folder_state, configured_dir);
        let favorites = Favorites::load(&favorites_state);
        let available = collect_candidates(&active_dir, &favorites, collection);
        rotation_order(&available, current_owned.as_deref())
    })
    .await
    .map_err(|_| "Wallpaper rotation worker failed")?;

    let mut helper_rejections = 0usize;
    for candidate in candidates {
        // Re-verify right before invoking the external wallpaper tool so files deleted or
        // made unreadable after collection are skipped without aborting rotation.
        let check_path = candidate.clone();
        let still_valid = tokio::task::spawn_blocking(move || is_valid_wallpaper_file(&check_path))
            .await
            .unwrap_or(false);
        if !still_valid {
            continue;
        }
        match super::backend::run_wallpaper_command_classified(
            &config.wallpaper_command,
            &candidate,
        )
        .await
        {
            Ok(()) => return Ok(Some(candidate)),
            Err(WallpaperCmdError::Unconfigured) => {
                return Err("Set launcher.wallpaper_command in config.toml");
            }
            Err(WallpaperCmdError::SpawnFailed) => {
                return Err("Helper failed or is not installed");
            }
            Err(WallpaperCmdError::TimedOut) => return Err("Helper timed out"),
            Err(WallpaperCmdError::ExitedNonZero) => {
                // If the file disappeared or became unreadable mid-apply, skip without penalty.
                let recheck = candidate.clone();
                let still_exists =
                    tokio::task::spawn_blocking(move || is_valid_wallpaper_file(&recheck))
                        .await
                        .unwrap_or(false);
                if !still_exists {
                    continue;
                }
                helper_rejections += 1;
                if helper_rejections >= MAX_CORRUPT_SKIPS_PER_TICK {
                    return Err("Helper failed or is not installed");
                }
            }
        }
    }

    if helper_rejections > 0 {
        return Err("Helper failed or is not installed");
    }

    Ok(None)
}

/// Transition produced when reconciling [`RotationSchedule`] with updated [`LauncherConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RotationTransition {
    /// Timer state and interval did not change.
    Unchanged,
    /// Rotation was disabled or stopped; caller must cancel any active timer and in-flight task.
    Stopped,
    /// Rotation must be (re)scheduled at the returned interval; caller must replace any prior timer.
    Scheduled(Duration),
}

/// Pure, GTK-free state machine coordinating optional periodic wallpaper rotation and manual
/// wallpaper selection precedence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RotationSchedule {
    interval: Option<Duration>,
    collection: WallpaperCollection,
    wallpaper_dir: PathBuf,
    wallpaper_command: Vec<String>,
    generation: u64,
    last_applied: Option<PathBuf>,
}

impl RotationSchedule {
    /// Creates a stopped [`RotationSchedule`] seeded with the last manually applied wallpaper.
    #[must_use]
    pub fn with_last_applied(last_applied: Option<PathBuf>) -> Self {
        Self {
            last_applied,
            ..Self::default()
        }
    }

    /// Computes the effective rotation interval from `config` (`None` when disabled or unconfigured).
    #[must_use]
    pub fn desired_interval(config: &LauncherConfig) -> Option<Duration> {
        if config.wallpaper_rotation_secs == 0
            || config
                .wallpaper_command
                .first()
                .is_none_or(String::is_empty)
        {
            None
        } else {
            Some(Duration::from_secs(config.wallpaper_rotation_secs))
        }
    }

    /// Returns `true` when periodic wallpaper rotation is currently scheduled.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.interval.is_some()
    }

    /// Returns the active rotation interval when scheduled, or `None` when disabled.
    #[must_use]
    pub fn interval(&self) -> Option<Duration> {
        self.interval
    }

    /// Returns the active scheduling generation used to discard superseded async ticks.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns the most recently applied wallpaper path (manual or rotated), if known.
    #[must_use]
    pub fn last_applied(&self) -> Option<&Path> {
        self.last_applied.as_deref()
    }

    /// Reconciles the scheduler with `config`, returning whether the timer must start, stop, or stay.
    pub fn reconfigure(&mut self, config: &LauncherConfig) -> RotationTransition {
        let next_interval = Self::desired_interval(config);
        let next_collection = config.wallpaper_rotation_collection;
        let interval_changed = self.interval != next_interval;
        let settings_changed = self.collection != next_collection
            || self.wallpaper_dir != config.wallpaper_dir
            || self.wallpaper_command != config.wallpaper_command;

        self.interval = next_interval;
        self.collection = next_collection;
        self.wallpaper_dir = config.wallpaper_dir.clone();
        self.wallpaper_command = config.wallpaper_command.clone();

        if interval_changed || settings_changed {
            self.generation = self.generation.wrapping_add(1);
        }

        match (interval_changed, next_interval) {
            (true, None) => RotationTransition::Stopped,
            (true, Some(dur)) => RotationTransition::Scheduled(dur),
            (false, _) => RotationTransition::Unchanged,
        }
    }

    /// Records a manual wallpaper selection from the launcher, advancing generation so any
    /// in-flight scheduled rotation tick cannot overwrite the user's explicit choice.
    pub fn record_manual_selection(&mut self, path: PathBuf) {
        self.last_applied = Some(path);
        self.generation = self.generation.wrapping_add(1);
    }

    /// Records a wallpaper applied by rotation if `generation` is still current.
    ///
    /// Returns `true` if accepted or `false` if superseded by disable/reload/manual selection.
    pub fn record_rotated(&mut self, generation: u64, path: PathBuf) -> bool {
        if self.generation != generation {
            return false;
        }
        self.last_applied = Some(path);
        true
    }

    /// Advances generation explicitly (e.g. when manual wallpaper selection starts or manual
    /// `wallpaper next` supersedes a prior step).
    pub fn bump_generation(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    /// Stops rotation unconditionally (e.g. during daemon shutdown), bumping generation.
    pub fn stop(&mut self) {
        self.interval = None;
        self.generation = self.generation.wrapping_add(1);
    }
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
