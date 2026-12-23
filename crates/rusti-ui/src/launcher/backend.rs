//! Slow providers and actions. No GTK values, shell evaluation or payload logging.
use super::{
    folders,
    model::{Item, Target},
    providers::{self, Pictures},
};
use gtk4::glib;
use rusti_core::{config::LauncherConfig, control::LauncherMode as Mode};
use rusti_umbriel::UmbrielClient;
use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};
pub(super) type Result<T> = std::result::Result<T, &'static str>;
const FAILED: &str = "Helper failed or is not installed";

static USAGE_LOCK: Mutex<()> = Mutex::new(());
static LAST_WALLPAPER_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WallpaperCmdError {
    Unconfigured,
    SpawnFailed,
    TimedOut,
    ExitedNonZero,
}

pub(super) async fn process(mut cmd: Command, input: Vec<u8>, limit: usize) -> Result<Vec<u8>> {
    let mut child = cmd
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .stdout(if limit == 0 {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .spawn()
        .map_err(|_| FAILED)?;
    let mut stdin = child.stdin.take().ok_or(FAILED)?;
    let stdout = child.stdout.take();
    let write = async move {
        let result = stdin.write_all(&input).await;
        drop(stdin);
        result.map_err(|_| FAILED)
    };
    let read = async move {
        let mut buf = Vec::new();
        if let Some(stdout) = stdout {
            stdout
                .take(limit as u64 + 1)
                .read_to_end(&mut buf)
                .await
                .map_err(|_| FAILED)?;
            if buf.len() > limit {
                return Err("Result too large");
            }
        }
        Ok(buf)
    };
    let wait = async {
        if child.wait().await.is_ok_and(|s| s.success()) {
            Ok(())
        } else {
            Err(FAILED)
        }
    };
    let (_, data, _) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(write, read, wait)
    })
    .await
    .map_err(|_| "Helper timed out")??;
    Ok(data)
}
fn local(path: &Path, dir: &Path) -> bool {
    folders::safe_directory(dir)
        && path.parent() == Some(dir)
        && super::rotation::is_valid_wallpaper_file(path)
}

fn allowed_wallpaper(path: &Path, dir: &Path, favorites_only: bool) -> bool {
    if favorites_only {
        super::rotation::Favorites::load(&super::rotation::favorites_file()).contains(path)
            && super::rotation::is_valid_wallpaper_file(path)
    } else {
        local(path, dir)
    }
}

pub(super) async fn run_wallpaper_command_classified(
    command: &[String],
    path: &Path,
) -> std::result::Result<(), WallpaperCmdError> {
    let (program, args) = command
        .split_first()
        .filter(|(prog, _)| !prog.is_empty())
        .ok_or(WallpaperCmdError::Unconfigured)?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .arg(path)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|_| WallpaperCmdError::SpawnFailed)?;
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .map_err(|_| WallpaperCmdError::TimedOut)?
        .map_err(|_| WallpaperCmdError::ExitedNonZero)?;
    if status.success() {
        Ok(())
    } else {
        Err(WallpaperCmdError::ExitedNonZero)
    }
}

pub(super) async fn run_wallpaper_command(command: &[String], path: &Path) -> Result<()> {
    match run_wallpaper_command_classified(command, path).await {
        Ok(()) => Ok(()),
        Err(WallpaperCmdError::Unconfigured) => {
            Err("Set launcher.wallpaper_command in config.toml")
        }
        Err(WallpaperCmdError::TimedOut) => Err("Helper timed out"),
        Err(WallpaperCmdError::SpawnFailed | WallpaperCmdError::ExitedNonZero) => Err(FAILED),
    }
}

async fn apply(config: &LauncherConfig, path: &Path, favorites_only: bool) -> Result<()> {
    let allowed = {
        let dir = config.wallpaper_dir.clone();
        let target = path.to_path_buf();
        tokio::task::spawn_blocking(move || allowed_wallpaper(&target, &dir, favorites_only))
            .await
            .unwrap_or(false)
    };
    if !allowed {
        return Err("Wallpaper no longer available");
    }
    run_wallpaper_command(&config.wallpaper_command, path).await
}

#[cfg(test)]
fn wallpapers(state: &Path, config: LauncherConfig) -> Result<(LauncherConfig, Vec<Item>)> {
    wallpapers_with_favorites(state, &super::rotation::Favorites::default(), config)
}

fn wallpapers_with_favorites(
    state: &Path,
    favorites: &super::rotation::Favorites,
    mut config: LauncherConfig,
) -> Result<(LauncherConfig, Vec<Item>)> {
    config.wallpaper_dir = folders::active(state, config.wallpaper_dir);
    let rows = Pictures(&config.wallpaper_dir)
        .load_with_favorites(favorites)
        .map_err(|_| "Choose a readable folder with Folder…")?;
    Ok((config, rows))
}

pub(super) async fn load(
    mode: Mode,
    mut config: LauncherConfig,
    browse: Option<PathBuf>,
    favorites_only: bool,
) -> Result<(LauncherConfig, Vec<Item>)> {
    match mode {
        Mode::Clipboard => Ok((config, super::clipboard::items().await?)),
        Mode::Wallpaper => tokio::task::spawn_blocking(move || {
            if let Some(dir) = browse {
                return Ok((config, folders::list(&dir)?));
            }
            let favorites = super::rotation::Favorites::load(&super::rotation::favorites_file());
            if favorites_only {
                config.wallpaper_dir = folders::active(&folders::file(), config.wallpaper_dir);
                return Ok((config, providers::favorite_wallpaper_items(&favorites)));
            }
            wallpapers_with_favorites(&folders::file(), &favorites, config)
        })
        .await
        .map_err(|_| FAILED)?,
        _ => Err("Source unavailable"),
    }
}
pub(super) async fn thumbnail(
    dir: PathBuf,
    path: PathBuf,
    favorites_only: bool,
) -> Result<Vec<u8>> {
    let allowed = {
        let dir_check = dir.clone();
        let path_check = path.clone();
        tokio::task::spawn_blocking(move || {
            allowed_wallpaper(&path_check, &dir_check, favorites_only)
        })
        .await
        .unwrap_or(false)
    };
    if !allowed {
        return Err(FAILED);
    }
    let tmp = tempfile::tempdir().map_err(|_| FAILED)?;
    let file = tmp.path().join("preview.png");
    let mut cmd = Command::new("glycin-thumbnailer");
    cmd.arg("-i")
        .arg(
            glib::filename_to_uri(&path, None)
                .map_err(|_| FAILED)?
                .as_str(),
        )
        .arg("-s")
        .arg("384")
        .arg("-o")
        .arg(&file);
    process(cmd, vec![], 0).await?;
    if file.metadata().map_err(|_| FAILED)?.len() > 1024 * 1024 {
        return Err(FAILED);
    }
    std::fs::read(file).map_err(|_| FAILED)
}
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub(super) struct Usage {
    pub counts: BTreeMap<String, u32>,
    pub last: Option<PathBuf>,
}
impl Usage {
    fn file() -> PathBuf {
        folders::state_dir().join("launcher.json")
    }
    pub fn load() -> Self {
        Self::load_from(&Self::file())
    }
    pub(super) fn load_from(file: &Path) -> Self {
        let Some(bytes) = super::rotation::read_safe_bounded_file(file, 1024 * 1024) else {
            return Self::default();
        };
        let (counts, last) = serde_json::from_slice(&bytes).unwrap_or_default();
        Self { counts, last }
    }
    fn save_to(&self, file: &Path) -> Result<()> {
        if !super::rotation::is_normalized_absolute(file) {
            return Err(FAILED);
        }
        let dir = file.parent().ok_or(FAILED)?;
        if !folders::check_directory(dir, true) {
            return Err(FAILED);
        }
        match file.symlink_metadata() {
            Ok(m) if m.is_file() => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            _ => return Err(FAILED),
        }
        let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|_| FAILED)?;
        let data = serde_json::to_vec(&(&self.counts, &self.last)).map_err(|_| FAILED)?;
        tmp.write_all(&data).map_err(|_| FAILED)?;
        tmp.persist(file).map_err(|_| FAILED)?;
        Ok(())
    }
    pub(super) fn increment_app_in(file: &Path, id: &str) -> Result<()> {
        let _guard = USAGE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut usage = Self::load_from(file);
        if usage.counts.len() < 2000 || usage.counts.contains_key(id) {
            let n = usage.counts.entry(id.to_owned()).or_default();
            *n = n.saturating_add(1);
        }
        usage.save_to(file)
    }
    pub(crate) fn next_wallpaper_seq() -> u64 {
        LAST_WALLPAPER_SEQ
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1)
    }
    pub(crate) fn record_last_wallpaper_if_latest(path: PathBuf, seq: u64) {
        let _guard = USAGE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if LAST_WALLPAPER_SEQ.load(Ordering::SeqCst) != seq {
            return;
        }
        let file = Self::file();
        let mut usage = Self::load_from(&file);
        usage.last = Some(path);
        if usage.save_to(&file).is_err() {
            tracing::warn!("unable to save launcher wallpaper state");
        }
    }
    #[cfg(test)]
    pub(super) fn record_last_wallpaper_in(file: &Path, path: PathBuf) -> Result<()> {
        let _guard = USAGE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut usage = Self::load_from(file);
        usage.last = Some(path);
        usage.save_to(file)
    }
}
pub(super) async fn execute(
    target: Target,
    config: LauncherConfig,
    client: Option<UmbrielClient>,
    favorites_only: bool,
) -> Result<()> {
    if matches!(target, Target::App(..) | Target::Window(_)) {
        let action = providers::action(&target).ok_or("Invalid launch target")?;
        client
            .as_ref()
            .ok_or("Compositor unavailable")?
            .send_action(action)
            .await
            .map_err(|_| "Compositor rejected action")?;
    }
    match target {
        Target::App(id, _) => {
            let saved =
                tokio::task::spawn_blocking(move || Usage::increment_app_in(&Usage::file(), &id))
                    .await;
            if !matches!(saved, Ok(Ok(()))) {
                tracing::warn!("unable to save launcher preferences");
            }
            Ok(())
        }
        Target::Window(_) => Ok(()),
        Target::Folder(_) => Err("Select a wallpaper first"),
        ref clip @ (Target::Clip(ref record) | Target::PinnedClip(ref record)) => {
            let bytes =
                super::clipboard::checked(record, matches!(clip, Target::PinnedClip(_))).await?;
            process(Command::new("wl-copy"), bytes, 0)
                .await
                .map_err(|_| "Copy failed · check wl-copy")?;
            Ok(())
        }
        Target::Wallpaper(path) => {
            apply(&config, &path, favorites_only).await?;
            let seq = Usage::next_wallpaper_seq();
            let _ = tokio::task::spawn_blocking(move || {
                Usage::record_last_wallpaper_if_latest(path, seq);
            })
            .await;
            Ok(())
        }
        Target::CopyText(text) => {
            if text.is_empty() || text.len() > 8192 {
                return Err("Nothing to copy");
            }
            process(Command::new("wl-copy"), text.into_bytes(), 0)
                .await
                .map_err(|_| "Copy failed · check wl-copy")?;
            Ok(())
        }
        Target::Project { path, command, .. } => {
            let action = tokio::task::spawn_blocking(move || {
                super::sources::project_spawn_action(&path, &command)
            })
            .await
            .map_err(|_| "Project launch worker failed")??;
            client
                .ok_or("Compositor unavailable")?
                .send_action(action)
                .await
                .map_err(|_| "Compositor rejected action")
        }
        Target::Note { root, path } => {
            if !config.note_dirs.contains(&root) {
                return Err("Note is unavailable or outside the selected folder");
            }
            let action =
                tokio::task::spawn_blocking(move || super::notes::open_note_action(&root, &path))
                    .await
                    .map_err(|_| "Note action worker failed")??;
            process(Command::from(action), vec![], 0)
                .await
                .map(|_| ())
                .map_err(|_| "Cannot open note")
        }
        Target::File(path) => super::files::open(path, false).await,
        Target::System(_) | Target::Agent(_) => Err("This action runs directly in the daemon"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launcher::providers::LauncherProvider;
    #[tokio::test]
    async fn helper_io_is_bounded_and_binary_safe() {
        let payload = vec![0, 255, 1, 0];
        assert_eq!(
            process(Command::new("cat"), payload.clone(), 4)
                .await
                .expect("roundtrip"),
            payload
        );
        assert!(process(Command::new("cat"), vec![0; 5], 4).await.is_err());
        assert!(process(Command::new("false"), vec![], 1).await.is_err());
    }
    #[tokio::test]
    async fn wallpaper_override_keeps_command_and_rejects_stale_targets() {
        let root = tempfile::tempdir().expect("fixture");
        let state = root.path().join("wallpaper-folder");
        let album = root.path().join("Wall art");
        std::fs::create_dir(&album).expect("album");
        let chosen = album.join("lake $(literal).jpg");
        let old = root.path().join("old.jpg");
        for path in [&chosen, &old] {
            std::fs::write(path, b"sample").expect("photo");
        }
        let cfg = LauncherConfig {
            wallpaper_dir: root.path().to_owned(),
            wallpaper_command: vec!["test".into(), "-f".into()],
            ..LauncherConfig::default()
        };
        folders::save(&state, Some(&album)).expect("save");
        let (active, rows) = wallpapers(&state, cfg.clone()).expect("gallery");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].target == Target::Wallpaper(chosen.clone()));
        assert_eq!(active.wallpaper_command, cfg.wallpaper_command);
        assert!(local(&chosen, &active.wallpaper_dir));
        assert!(apply(&active, &chosen, false).await.is_ok());
        assert!(apply(&active, &old, false).await.is_err());
        folders::save(&state, None).expect("reset");
        let (reset, _) = wallpapers(&state, cfg.clone()).expect("restored");
        assert_eq!(reset, cfg);
        assert!(apply(&reset, &chosen, false).await.is_err());
    }

    #[tokio::test]
    async fn linked_config_resolves_once_per_gallery_load_including_reset() {
        use std::{fs, os::unix::fs::symlink};

        let root = tempfile::tempdir().expect("fixture");
        let state = root.path().join("wallpaper-folder");
        let pictures = root.path().join("Pictures");
        let data = root.path().join("Data");
        let album = data.join("trips");
        fs::create_dir_all(&album).expect("album");
        symlink(&data, &pictures).expect("pictures link");
        let photo = album.join("lake.png");
        let linked = album.join("linked.png");
        fs::write(&photo, b"sample").expect("photo");
        symlink(&photo, &linked).expect("image link");
        let cfg = LauncherConfig {
            wallpaper_dir: pictures.join("trips"),
            wallpaper_command: vec!["test".into(), "-f".into()],
            ..LauncherConfig::default()
        };
        assert!(folders::list(&cfg.wallpaper_dir).is_err());
        assert!(folders::save(&state, Some(&cfg.wallpaper_dir)).is_err());
        for reset in [false, true] {
            if reset {
                folders::save(&state, Some(root.path())).expect("override");
                folders::save(&state, None).expect("reset");
            }
            let (active, rows) = wallpapers(&state, cfg.clone()).expect("gallery");
            assert_eq!(rows.len(), 1);
            assert!(rows[0].target == Target::Wallpaper(photo.clone()));
            assert_eq!(active.wallpaper_dir, album);
            if reset {
                fs::remove_file(&pictures).expect("drop original link");
            }
            assert!(local(&photo, &active.wallpaper_dir));
            apply(&active, &photo, false).await.expect("apply");
            assert!(!local(&linked, &active.wallpaper_dir));
            assert!(apply(&active, &linked, false).await.is_err());
        }
    }

    #[tokio::test]
    async fn wallpaper_rejects_replaced_parent_for_listing_preview_and_apply() {
        let root = tempfile::tempdir().expect("fixture");
        let dir = root.path().join("albums/trips");
        std::fs::create_dir_all(&dir).expect("album");
        let photo = dir.join("lake.png");
        std::fs::write(&photo, b"sample").expect("fixture");
        let config = LauncherConfig {
            wallpaper_dir: dir.clone(),
            wallpaper_command: vec!["test".into(), "-f".into()],
            ..LauncherConfig::default()
        };
        let albums = root.path().join("albums");
        let moved = root.path().join("moved");
        std::fs::rename(&albums, &moved).expect("move");
        std::os::unix::fs::symlink(moved, albums).expect("link");
        assert!(!local(&photo, &dir));
        assert!(Pictures(&dir).items().is_empty());
        assert!(apply(&config, &photo, false).await.is_err());
    }

    #[tokio::test]
    async fn wallpaper_is_one_literal_argument_and_failures_are_reported() {
        let dir = tempfile::tempdir().expect("test directory");
        let path = dir.path().join("$(not a command) file.png");
        std::fs::write(&path, b"sample").expect("fixture");
        let mut cfg = LauncherConfig {
            wallpaper_dir: dir.path().to_owned(),
            wallpaper_command: vec!["test".into(), "-f".into()],
            ..LauncherConfig::default()
        };
        assert!(apply(&cfg, &path, false).await.is_ok());
        assert!(apply(&cfg, Path::new("/etc/hosts"), false).await.is_err());
        cfg.wallpaper_command.clear();
        assert!(apply(&cfg, &path, false).await.is_err());
    }

    #[test]
    fn usage_preserves_counts_and_last_concurrently_and_rejects_symlinks_and_fifos() {
        let dir = tempfile::tempdir().expect("usage fixture");
        let file = dir.path().join("rusti/launcher.json");

        // Concurrent app increments and wallpaper-last updates must not clobber each other.
        let wall = PathBuf::from("/tmp/rotated.png");
        std::thread::scope(|scope| {
            for idx in 0..8 {
                let f = file.clone();
                scope.spawn(move || {
                    Usage::increment_app_in(&f, &format!("app-{idx}")).expect("inc app");
                });
            }
            let f = file.clone();
            let w = wall.clone();
            scope.spawn(move || {
                Usage::record_last_wallpaper_in(&f, w).expect("record last");
            });
        });

        let loaded = Usage::load_from(&file);
        assert_eq!(loaded.counts.len(), 8);
        assert_eq!(loaded.last, Some(wall));

        // Symlinked and FIFO launcher.json must degrade to default without blocking or following.
        let linked = dir.path().join("linked.json");
        std::os::unix::fs::symlink(&file, &linked).expect("symlink");
        assert_eq!(Usage::load_from(&linked), Usage::default());
        assert!(Usage::increment_app_in(&linked, "x").is_err());

        let fifo = dir.path().join("fifo.json");
        let ok = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "mkfifo");
        assert_eq!(Usage::load_from(&fifo), Usage::default());
    }

    #[tokio::test]
    async fn note_execute_rejects_unlisted_and_vanished_files() {
        let base = tempfile::tempdir().expect("fixture");
        let allowed = base.path().join("allowed");
        let unconfigured = base.path().join("unconfigured");
        std::fs::create_dir_all(&allowed).expect("allowed dir");
        std::fs::create_dir_all(&unconfigured).expect("unconfigured dir");
        let note_ok = allowed.join("hello.md");
        let note_unlisted = unconfigured.join("secret.md");
        std::fs::write(&note_ok, "hello\n").expect("write ok note");
        std::fs::write(&note_unlisted, "secret\n").expect("write unlisted note");

        let cfg = LauncherConfig {
            note_dirs: vec![allowed.clone()],
            ..LauncherConfig::default()
        };

        // Unconfigured root must be rejected before dispatch.
        let err = execute(
            Target::Note {
                root: unconfigured,
                path: note_unlisted,
            },
            cfg.clone(),
            None,
            false,
        )
        .await
        .expect_err("unconfigured note root must be rejected");
        assert_eq!(err, "Note is unavailable or outside the selected folder");

        // The selected note may disappear between search and activation.
        std::fs::remove_file(&note_ok).expect("remove selected note");
        let err = execute(
            Target::Note {
                root: allowed,
                path: note_ok,
            },
            cfg,
            None,
            false,
        )
        .await
        .expect_err("missing note must not launch");
        assert_eq!(err, "Note is unavailable or outside the selected folder");
    }
}
