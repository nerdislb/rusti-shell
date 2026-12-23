//! Runs the capture helpers. No GTK widgets, and no paths, text or geometry in errors.
use gtk4::glib;
use rustix::{
    fs::{Mode, OFlags},
    process::{Pid, Signal, getuid, kill_process},
};
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};
use tempfile::NamedTempFile;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    sync::{Mutex, oneshot},
    time::timeout,
};

pub(super) const RECORDER: &str = "gpu-screen-recorder";
const HELPER_LIMIT: Duration = Duration::from_secs(5);
const SELECT_LIMIT: Duration = Duration::from_secs(300);
const GRIM_LIMIT: Duration = Duration::from_secs(15);
const OCR_LIMIT: Duration = Duration::from_secs(60);
const MAX_TEXT: usize = 1024 * 1024;
const MAX_THUMBNAIL: u64 = 2 * 1024 * 1024;
/// The session script's own fallback uses `rusti-shot.`, which is never touched here.
const IMAGE_PREFIX: &str = "rusti-card.";
const THUMBNAIL_PREFIX: &str = "rusti-thumb.";
/// Writing the index of a long recording can take a few seconds on a slow disk.
const FINALISE_LIMIT: Duration = Duration::from_secs(10);

/// rustid can disappear without running any code: a crash, SIGKILL, or GDK's exit when the
/// compositor goes away. Its end of the pipe on standard input then closes, and the watcher
/// sends the normal stop signal. A line on the pipe dismisses the watcher instead. The shell
/// becomes the recorder, so its PID and exit status are the recorder's. (PR_SET_PDEATHSIG
/// is simpler, but killing the daemon in a loop occasionally left a recorder running.)
const SUPERVISED: &str = r#"exec 3<&0
{ read -r line <&3 || kill -INT $$; } &
exec "$@" </dev/null 3<&-"#;

/// Held for the whole life of a recorder process, so shutdown can wait for its file.
static RECORDING: Mutex<()> = Mutex::const_new(());

type Result<T, E = &'static str> = std::result::Result<T, E>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Region {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

impl Region {
    /// Parses slurp's default `X,Y WxH` output.
    fn parse(text: &str) -> Option<Self> {
        let (origin, size) = text.trim().split_once(' ')?;
        let (x, y) = origin.split_once(',')?;
        let (width, height) = size.split_once('x')?;
        let region = Self {
            x: x.parse().ok()?,
            y: y.parse().ok()?,
            width: width.parse().ok()?,
            height: height.parse().ok()?,
        };
        (region.width > 0 && region.height > 0).then_some(region)
    }

    fn grim(self) -> String {
        format!("{},{} {}x{}", self.x, self.y, self.width, self.height)
    }

    fn recorder(self) -> String {
        format!("{}x{}+{}+{}", self.width, self.height, self.x, self.y)
    }
}

pub(super) enum Target {
    Region(Region),
    Output(String),
}

pub(super) struct Shot {
    /// Deleted with its last owner: the card, or a helper still reading it.
    pub image: Arc<NamedTempFile>,
    pub copied: bool,
    /// Small encoded PNG.
    pub thumbnail: Option<Vec<u8>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Recorded {
    Saved(PathBuf),
    /// The recorder failed or was killed, but left data behind.
    Incomplete(PathBuf),
    Failed(&'static str),
}

pub(super) fn installed(program: &str) -> bool {
    glib::find_program_in_path(program).is_some()
}

/// Runs a helper to completion. With `limit == 0` its output is discarded, which also
/// keeps helpers that stay in the background (`wl-copy`) from holding a pipe open.
async fn run(
    mut command: Command,
    input: Option<Vec<u8>>,
    limit: usize,
    time: Duration,
) -> Option<(ExitStatus, Vec<u8>)> {
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    if limit > 0 {
        command.stdout(Stdio::piped());
    }
    let mut child = command
        .kill_on_drop(true)
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let write = async {
        if let (Some(mut stdin), Some(input)) = (stdin, input) {
            // A helper may exit without reading everything; its status decides.
            let _ = stdin.write_all(&input).await;
        }
    };
    let read = async {
        let mut bytes = Vec::new();
        if let Some(stdout) = stdout {
            stdout
                .take(limit as u64 + 1)
                .read_to_end(&mut bytes)
                .await
                .ok()?;
        }
        (bytes.len() <= limit).then_some(bytes)
    };
    let ((), bytes, status) = timeout(time, async { tokio::join!(write, read, child.wait()) })
        .await
        .ok()?;
    Some((status.ok()?, bytes?))
}

fn quiet(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    command.stdin(Stdio::null()).stdout(Stdio::null());
    command
}

/// Returns `None` when the user cancels the selection.
pub(super) async fn select() -> Result<Option<Region>> {
    match run(quiet("slurp"), None, 128, SELECT_LIMIT).await {
        Some((status, bytes)) if status.success() => std::str::from_utf8(&bytes)
            .ok()
            .and_then(Region::parse)
            .map(Some)
            .ok_or("The region selector returned no usable area"),
        _ => Ok(None),
    }
}

/// Captures into a private runtime file and copies it. The clipboard is only touched
/// once a complete image exists.
pub(super) async fn shoot(region: Option<Region>, thumbnail_size: i32) -> Result<Shot> {
    const FAILED: &str = "The screenshot could not be taken";
    let runtime = runtime_dir().ok_or("No private runtime folder is available")?;
    let file = private_file(&runtime, IMAGE_PREFIX).map_err(|_| FAILED)?;
    let mut grim = quiet("grim");
    if let Some(region) = region {
        grim.arg("-g").arg(region.grim());
    }
    grim.arg("-")
        .stdout(file.as_file().try_clone().map_err(|_| FAILED)?);
    let status = run(grim, None, 0, GRIM_LIMIT).await;
    if !status.is_some_and(|(status, _)| status.success())
        || file.as_file().metadata().map_err(|_| FAILED)?.len() == 0
    {
        return Err(FAILED);
    }
    let image = Arc::new(file);
    let mut copy = quiet("wl-copy");
    copy.args(["--type", "image/png"])
        .stdin(File::open(image.path()).map_err(|_| FAILED)?);
    let copied = run(copy, None, 0, HELPER_LIMIT).await;
    let copied = copied.is_some_and(|(status, _)| status.success());
    let thumbnail = if thumbnail_size > 0 {
        thumbnail(image.path(), &runtime, thumbnail_size).await
    } else {
        None
    };
    Ok(Shot {
        image,
        copied,
        thumbnail,
    })
}

fn runtime_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
}

/// Mode 0600 and an unpredictable name. The lock marks the file as in use and vanishes
/// with this process, however it ends.
fn private_file(runtime: &Path, prefix: &str) -> io::Result<NamedTempFile> {
    let file = tempfile::Builder::new()
        .prefix(prefix)
        .suffix(".png")
        .tempfile_in(runtime)?;
    file.as_file().try_lock()?;
    Ok(file)
}

/// Removes private images that a killed daemon left behind.
pub(super) fn remove_stale() {
    if let Some(runtime) = runtime_dir() {
        remove_stale_in(&runtime);
    }
}

fn remove_stale_in(runtime: &Path) {
    for entry in fs::read_dir(runtime).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let ours = name.to_str().is_some_and(|name| {
            name.ends_with(".png")
                && [IMAGE_PREFIX, THUMBNAIL_PREFIX]
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
        });
        if !ours {
            continue;
        }
        let path = entry.path();
        // NONBLOCK: never wait for a FIFO with a matching name.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let Ok(file) = rustix::fs::open(&path, flags, Mode::empty()).map(File::from) else {
            continue;
        };
        let own = file
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.uid() == getuid().as_raw());
        if own && file.try_lock().is_ok() {
            let _ = fs::remove_file(path);
        }
    }
}

/// The sandboxed thumbnailer decodes the full image, so its pixels never enter this process.
async fn thumbnail(image: &Path, runtime: &Path, size: i32) -> Option<Vec<u8>> {
    let small = private_file(runtime, THUMBNAIL_PREFIX).ok()?;
    let mut command = quiet("glycin-thumbnailer");
    command
        .arg("-i")
        .arg(glib::filename_to_uri(image, None).ok()?.as_str())
        .args(["-s", &size.to_string(), "-o"])
        .arg(small.path());
    let (status, _) = run(command, None, 0, HELPER_LIMIT).await?;
    // The thumbnailer may replace the file, so open it by name again.
    let length = fs::metadata(small.path()).ok()?.len();
    (status.success() && (1..=MAX_THUMBNAIL).contains(&length))
        .then(|| fs::read(small.path()).ok())?
}

/// Copies recognized text. Returns `false`, leaving the clipboard alone, if there is none.
pub(super) async fn copy_text(argv: Vec<String>, image: Arc<NamedTempFile>) -> Result<bool> {
    let (program, args) = argv.split_first().ok_or("No text recognition configured")?;
    let mut ocr = quiet(program);
    ocr.args(args).arg(image.path()).arg("stdout");
    let text = match run(ocr, None, MAX_TEXT, OCR_LIMIT).await {
        Some((status, bytes)) if status.success() => {
            String::from_utf8(bytes).map_err(|_| "Text recognition failed")?
        }
        _ => return Err("Text recognition failed"),
    };
    let text = text.trim();
    if text.is_empty() {
        return Ok(false);
    }
    let mut copy = quiet("wl-copy");
    copy.args(["--type", "text/plain"]);
    match run(copy, Some(text.as_bytes().to_vec()), 0, HELPER_LIMIT).await {
        Some((status, _)) if status.success() => Ok(true),
        _ => Err("Clipboard unavailable"),
    }
}

/// Starts the editor on a saved image and returns.
pub(super) async fn edit(argv: Vec<String>, path: PathBuf) -> Result<()> {
    let (program, args) = argv.split_first().ok_or("No editor configured")?;
    let mut child = quiet(program)
        .args(args)
        .arg(path)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "The editor could not be started")?;
    // An interactive program has no deadline. This only reaps it.
    tokio::spawn(async move { child.wait().await });
    Ok(())
}

pub(super) fn folder(configured: &Path, special: glib::UserDirectory, leaf: &str) -> PathBuf {
    if !configured.as_os_str().is_empty() {
        return configured.to_path_buf();
    }
    let fallback = match special {
        glib::UserDirectory::Videos => "Videos",
        _ => "Pictures",
    };
    glib::user_special_dir(special)
        .unwrap_or_else(|| glib::home_dir().join(fallback))
        .join(leaf)
}

/// Reserves `<prefix>_<stamp>.<extension>`, numbering the name instead of overwriting a file.
fn reserve(dir: &Path, prefix: &str, stamp: &str, extension: &str) -> io::Result<(PathBuf, File)> {
    fs::create_dir_all(dir)?;
    for number in 1..1000 {
        let name = if number == 1 {
            format!("{prefix}_{stamp}.{extension}")
        } else {
            format!("{prefix}_{stamp}_{number}.{extension}")
        };
        let path = dir.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

pub(super) fn save(image: &Path, dir: &Path, stamp: &str) -> io::Result<PathBuf> {
    let mut source = File::open(image)?;
    let (path, mut file) = reserve(dir, "Screenshot", stamp, "png")?;
    if let Err(err) = io::copy(&mut source, &mut file) {
        let _ = fs::remove_file(&path);
        return Err(err);
    }
    Ok(path)
}

/// Runs one recording until the recorder exits or `stop` resolves or is dropped.
pub(super) async fn record(
    target: Target,
    audio: bool,
    dir: PathBuf,
    stamp: String,
    mut stop: oneshot::Receiver<()>,
) -> Recorded {
    let _recording = RECORDING.lock().await;
    if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
        return Recorded::Failed("Nothing was recorded");
    }
    let reserved =
        tokio::task::spawn_blocking(move || reserve(&dir, "Recording", &stamp, "mp4")).await;
    let Ok(Ok((path, _))) = reserved else {
        return Recorded::Failed("The recording folder is not writable");
    };
    let Ok(mut child) = recorder(&target, audio, &path).spawn() else {
        let _ = fs::remove_file(&path);
        return Recorded::Failed("The screen recorder could not be started");
    };
    // `wait` would close the pipe and thereby stop the recording.
    let watcher = child.stdin.take();
    let (requested, status) = tokio::select! {
        status = child.wait() => (false, status.ok()),
        _ = stop => (true, finalise(&mut child).await),
    };
    if let Some(mut watcher) = watcher {
        let _ = watcher.write_all(b"\n").await;
    }
    let empty = fs::metadata(&path).map_or(true, |meta| meta.len() == 0);
    match (empty, status) {
        (false, Some(status)) if status.success() => Recorded::Saved(path),
        (false, _) => Recorded::Incomplete(path),
        (true, _) => {
            let _ = fs::remove_file(&path);
            Recorded::Failed(if requested {
                "Nothing was recorded"
            } else {
                "The screen recorder stopped before recording anything"
            })
        }
    }
}

fn recorder(target: &Target, audio: bool, path: &Path) -> Command {
    let mut command = quiet("/bin/sh");
    command
        .args(["-c", SUPERVISED, "sh", RECORDER])
        .stdin(Stdio::piped());
    match target {
        Target::Region(region) => command
            .args(["-w", "region", "-region"])
            .arg(region.recorder()),
        Target::Output(name) => command.arg("-w").arg(name),
    };
    if audio {
        command.args(["-a", "default_output"]);
    }
    command
        .args(["-v", "no", "-o"])
        .arg(path)
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}

/// SIGINT is the recorder's documented "stop and save" signal.
async fn finalise(child: &mut Child) -> Option<ExitStatus> {
    if let Some(pid) = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(Pid::from_raw)
    {
        let _ = kill_process(pid, Signal::INT);
    }
    match timeout(FINALISE_LIMIT, child.wait()).await {
        Ok(status) => status.ok(),
        Err(_) => {
            tracing::warn!("screen recorder did not stop in time; killing it");
            let _ = child.kill().await;
            None
        }
    }
}

/// Called after the stop request on shutdown. Never leaves before the file is final.
pub(crate) async fn finish_pending() {
    if timeout(FINALISE_LIMIT + Duration::from_secs(2), RECORDING.lock())
        .await
        .is_err()
    {
        tracing::warn!("timed out waiting for the screen recorder to finish");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_accepts_other_displays_and_rejects_malformed_output() {
        let region = Region::parse("-1920,40 800x600\n").expect("region");
        assert_eq!(region.grim(), "-1920,40 800x600");
        assert_eq!(region.recorder(), "800x600+-1920+40");
        for text in ["", "1,2", "1,2 0x5", "1,2 3x", "1,2 3x4 5", "a,2 3x4"] {
            assert_eq!(Region::parse(text), None, "{text}");
        }
    }

    #[test]
    fn saving_twice_in_a_second_keeps_both_images() {
        let dir = tempfile::tempdir().expect("dir");
        let source = dir.path().join("source");
        let target = dir.path().join("new/folder");
        fs::write(&source, b"first").expect("write");
        let first = save(&source, &target, "stamp").expect("save");
        fs::write(&source, b"second").expect("write");
        let second = save(&source, &target, "stamp").expect("save again");
        assert_ne!(first, second);
        assert_eq!(fs::read(first).expect("read"), b"first");
        assert_eq!(fs::read(second).expect("read"), b"second");
    }

    #[test]
    fn stale_cleanup_spares_files_in_use_links_and_foreign_names() {
        let dir = tempfile::tempdir().expect("dir");
        let at = |name: &str| dir.path().join(name);
        let live = private_file(dir.path(), IMAGE_PREFIX).expect("live");
        for name in [
            "rusti-card.old.png",
            "rusti-thumb.old.png",
            "rusti-shot.live",
            "target",
        ] {
            fs::write(at(name), b"image").expect("write");
        }
        std::os::unix::fs::symlink(at("target"), at("rusti-card.link.png")).expect("link");
        remove_stale_in(dir.path());
        assert!(!at("rusti-card.old.png").exists() && !at("rusti-thumb.old.png").exists());
        assert!(live.path().exists() && at("rusti-shot.live").exists() && at("target").exists());
        assert!(at("rusti-card.link.png").is_symlink());
    }

    #[tokio::test]
    async fn stop_before_start_never_launches_the_recorder() {
        let dir = tempfile::tempdir().expect("dir");
        let target = dir.path().join("recordings");
        let (tx, rx) = oneshot::channel();
        drop(tx);
        let output = Target::Output("HEADLESS-1".into());
        let result = record(output, false, target.clone(), "stamp".into(), rx).await;
        assert_eq!(result, Recorded::Failed("Nothing was recorded"));
        assert!(!target.exists());
    }
}
