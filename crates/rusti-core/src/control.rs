//! Daemon control Unix-socket protocol, server loop, client helper, and `/proc` memory reader.

use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader as StdBufReader, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use socket2::{Domain, SockAddr, Socket, Type};
use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader as AsyncBufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Semaphore, oneshot, watch};
use tokio::task::JoinSet;

/// Maximum permitted byte length (excluding trailing newline) of a control JSON line.
pub const MAX_CONTROL_LINE_BYTES: usize = 64 * 1024;

/// Default client exchange and handler timeout for control socket exchanges.
pub const DEFAULT_CONTROL_TIMEOUT: Duration = Duration::from_secs(5);

const MAX_CONCURRENT_CONNECTIONS: usize = 32;
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(50);

/// Errors returned by control socket resolution, binding, and client requests.
#[derive(Debug, Error)]
pub enum ControlError {
    /// Neither `RUSTI_CONTROL_SOCKET` nor both `XDG_RUNTIME_DIR` and `WAYLAND_DISPLAY` were set.
    #[error(
        "cannot resolve rusti control socket path: set RUSTI_CONTROL_SOCKET or both XDG_RUNTIME_DIR and WAYLAND_DISPLAY"
    )]
    MissingSocketEnv,

    /// Another `rustid` instance is already listening on the control socket.
    #[error("rustid is already running on {path}")]
    AlreadyRunning { path: PathBuf },

    /// No live `rustid` listener is accepting connections on the control socket.
    #[error("rustid is not running (control socket {path} is unavailable)")]
    NotRunning { path: PathBuf },

    /// An existing filesystem entry at the socket path is not a Unix domain socket.
    #[error("refusing to replace non-socket path {path}")]
    NotASocket { path: PathBuf },

    /// A control request did not complete within the configured timeout.
    #[error("control request on {path} timed out after {timeout:?}")]
    Timeout { path: PathBuf, timeout: Duration },

    /// A control protocol line exceeded [`MAX_CONTROL_LINE_BYTES`].
    #[error("control protocol line exceeded maximum length of {max_bytes} bytes")]
    LineTooLong { max_bytes: usize },

    /// Underlying filesystem or socket I/O error.
    #[error("control socket I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    /// JSON serialization or deserialization error.
    #[error("control protocol JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Framing or UTF-8 protocol violation from the remote peer.
    #[error("control protocol error: {0}")]
    Protocol(String),
}

/// On-screen display control action triggered via `rustictl osd <action>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OsdAction {
    VolumeUp,
    VolumeDown,
    VolumeMute,
    MicMute,
    BrightnessUp,
    BrightnessDown,
}

/// Screenshot or recording action triggered via `rustictl capture <action>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CaptureAction {
    Region,
    Screen,
    /// Starts a region recording, or stops the running recording.
    RecordRegion,
    /// Starts recording the focused display, or stops the running recording.
    RecordScreen,
    RecordStop,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LauncherMode {
    #[default]
    Apps,
    Windows,
    Clipboard,
    Wallpaper,
    Calc,
    Emoji,
    Projects,
    Actions,
    Notes,
    Files,
    Agents,
}

impl std::str::FromStr for LauncherMode {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "apps" => Ok(Self::Apps),
            "windows" => Ok(Self::Windows),
            "clipboard" => Ok(Self::Clipboard),
            "wallpaper" => Ok(Self::Wallpaper),
            "notes" => Ok(Self::Notes),
            "files" => Ok(Self::Files),
            "agents" => Ok(Self::Agents),
            "calc" => Ok(Self::Calc),
            "emoji" => Ok(Self::Emoji),
            "projects" => Ok(Self::Projects),
            "actions" => Ok(Self::Actions),
            _ => Err(
                "expected apps, windows, clipboard, wallpaper, calc, emoji, projects, actions, notes, files or agents",
            ),
        }
    }
}

/// Request sent from `rustictl` to `rustid` over the control Unix socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ControlRequest {
    ToggleBar,
    Focus {
        enabled: Option<bool>,
        minutes: Option<u16>,
    },
    ReloadProfiles,
    /// Only a named, uniquely configured project may be opened.
    OpenSpace {
        workspace: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<String>,
    },
    ToggleControlCenter,
    ToggleOverview,
    ToggleCaffeine,
    ToggleLidAwake,
    ToggleDnd,
    ToggleLauncher {
        #[serde(default)]
        mode: LauncherMode,
    },
    NotificationInvokeLatest,
    NotificationDismissLatest,
    NotificationClear,
    Osd {
        action: OsdAction,
    },
    Reload,
    ExportTheme,
    ApplyWallpaperAccent {
        path: PathBuf,
        #[serde(default)]
        export: bool,
    },
    RestoreFixedTheme {
        #[serde(default)]
        export: bool,
    },
    WallpaperNext,
    WallpaperFavoriteToggle {
        path: PathBuf,
    },
    WidgetSet {
        id: String,
        #[serde(deserialize_with = "crate::widget::deserialize_object")]
        data: crate::widget::WidgetData,
    },
    Capture {
        action: CaptureAction,
    },
    Status,
    Quit,
}

/// Runtime status and resource metrics reported by `rustid`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusReport {
    pub rss_kib: u64,
    pub pss_kib: Option<u64>,
    pub uptime_secs: u64,
    pub outputs: Vec<String>,
    pub config_reloads: u64,
    pub last_error: Option<String>,
    #[serde(default)]
    pub caffeine_active: bool,
    #[serde(default)]
    pub lid_awake_active: bool,
    #[serde(default)]
    pub control_center_open: bool,
    #[serde(default)]
    pub overview_open: bool,
    #[serde(default)]
    pub launcher_mode: Option<LauncherMode>,
    #[serde(default)]
    pub notifications_available: bool,
    #[serde(default)]
    pub dnd_active: bool,
    #[serde(default)]
    pub notification_count: usize,
    #[serde(default)]
    pub notification_unread: usize,
    #[serde(default)]
    pub notification_toasts: usize,
    #[serde(default)]
    pub wallpaper_accent_active: bool,
    #[serde(default)]
    pub wallpaper_rotation_active: bool,
    /// Absent on older daemons. Never includes app identifiers or titles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<DesktopStatus>,
    /// `None` while the agent source is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<AgentCounts>,
}

/// Session-local focus and combined application policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopStatus {
    pub focus: bool,
    pub remaining_secs: Option<u64>,
    pub bar_visible: bool,
    pub active_profiles: usize,
    pub enabled_profiles: usize,
    pub quiet_requested: bool,
    pub awake_requested: bool,
    pub calendar_private: bool,
    /// Policy only, never window titles or capture IDs.
    pub window_previews_allowed: bool,
    pub profiles_error: bool,
}

/// Coding agents by state. Never names, folders or titles.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentCounts {
    pub blocked: usize,
    pub error: usize,
    pub finished: usize,
    pub working: usize,
    pub idle: usize,
}

/// Response sent from `rustid` back to `rustictl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "data", rename_all = "kebab-case")]
pub enum ControlResponse {
    Ok,
    Status(StatusReport),
    Err(String),
}

/// Resolves the `rustid` control socket path from explicit environment values.
///
/// A non-empty `RUSTI_CONTROL_SOCKET` value takes precedence over the fallback
/// `$XDG_RUNTIME_DIR/rusti-$WAYLAND_DISPLAY.sock`.
pub fn resolve_control_socket_path(
    control_socket_env: Option<&str>,
    xdg_runtime_dir: Option<&str>,
    wayland_display: Option<&str>,
) -> Result<PathBuf, ControlError> {
    if let Some(socket) = control_socket_env.filter(|value| !value.trim().is_empty()) {
        return Ok(PathBuf::from(socket));
    }

    let runtime_dir = xdg_runtime_dir.filter(|value| !value.trim().is_empty());
    let display = wayland_display.filter(|value| !value.trim().is_empty());

    match (runtime_dir, display) {
        (Some(dir), Some(display)) => Ok(PathBuf::from(dir).join(format!("rusti-{display}.sock"))),
        _ => Err(ControlError::MissingSocketEnv),
    }
}

/// Resolves the default `rustid` control socket path from the current process environment.
///
/// Honors `RUSTI_CONTROL_SOCKET`, falling back to
/// `$XDG_RUNTIME_DIR/rusti-$WAYLAND_DISPLAY.sock`.
pub fn default_control_socket_path() -> Result<PathBuf, ControlError> {
    let control_socket = env::var("RUSTI_CONTROL_SOCKET").ok();
    let xdg_runtime_dir = env::var("XDG_RUNTIME_DIR").ok();
    let wayland_display = env::var("WAYLAND_DISPLAY").ok();

    resolve_control_socket_path(
        control_socket.as_deref(),
        xdg_runtime_dir.as_deref(),
        wayland_display.as_deref(),
    )
}

/// Binds the daemon control Unix socket with stale-socket cleanup and live-peer protection.
///
/// - Creates missing parent directories if necessary.
/// - Refuses to unlink any existing non-socket path (including symlinks).
/// - Probes an existing Unix socket: returns [`ControlError::AlreadyRunning`] if a live
///   listener accepts the connection, or unlinks and replaces it on `ConnectionRefused`.
/// - Restricts socket permissions to owner-only (`0o600`).
pub fn bind_control_socket(path: &Path) -> Result<UnixListener, ControlError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|source| ControlError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                return Err(ControlError::NotASocket {
                    path: path.to_path_buf(),
                });
            }

            match StdUnixStream::connect(path) {
                Ok(probe) => {
                    drop(probe);
                    return Err(ControlError::AlreadyRunning {
                        path: path.to_path_buf(),
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => {
                    remove_file_if_present(path)?;
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(ControlError::Io {
                        path: path.to_path_buf(),
                        source,
                    });
                }
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(ControlError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    }

    let listener = UnixListener::bind(path).map_err(|source| ControlError::Io {
        path: path.to_path_buf(),
        source,
    })?;

    if let Err(source) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
        let _ = remove_socket_if_present(path);
        drop(listener);
        return Err(ControlError::Io {
            path: path.to_path_buf(),
            source,
        });
    }

    Ok(listener)
}

/// Runs the async control socket accept loop until `shutdown` signals `true` or closes.
///
/// Each accepted connection is handled with bounded line reads and per-connection timeouts
/// so a stalled or malformed client cannot block the daemon. On clean shutdown, the bound
/// socket path is unlinked before dropping the listener (only if it still refers to the
/// original socket inode), and in-flight replies are drained briefly before exit.
pub async fn run_control_server(
    listener: UnixListener,
    handler_tx: async_channel::Sender<(ControlRequest, oneshot::Sender<ControlResponse>)>,
    mut shutdown: watch::Receiver<bool>,
) {
    let bound_socket = listener
        .local_addr()
        .ok()
        .and_then(|addr| addr.as_pathname().map(Path::to_path_buf))
        .and_then(|path| {
            let meta = fs::symlink_metadata(&path).ok()?;
            meta.file_type()
                .is_socket()
                .then_some((path, meta.dev(), meta.ino()))
        });

    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    let mut connections = JoinSet::new();

    loop {
        while connections.try_join_next().is_some() {}

        if *shutdown.borrow() {
            break;
        }

        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                match changed {
                    Ok(()) if *shutdown.borrow() => break,
                    Ok(()) => continue,
                    Err(_) => break,
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _addr)) => {
                        if let Ok(permit) = permits.clone().try_acquire_owned() {
                            let tx = handler_tx.clone();
                            connections.spawn(async move {
                                let _permit = permit;
                                handle_connection(
                                    stream,
                                    tx,
                                    DEFAULT_CONTROL_TIMEOUT,
                                    MAX_CONTROL_LINE_BYTES,
                                )
                                .await;
                            });
                        } else {
                            tracing::warn!(
                                limit = MAX_CONCURRENT_CONNECTIONS,
                                "rejecting control connection: concurrent connection limit reached"
                            );
                        }
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "control socket accept failed");
                        tokio::select! {
                            biased;
                            changed = shutdown.changed() => {
                                if changed.is_err() || *shutdown.borrow() {
                                    break;
                                }
                            }
                            () = tokio::time::sleep(ACCEPT_ERROR_BACKOFF) => {}
                        }
                    }
                }
            }
        }
    }

    if let Some((path, dev, ino)) = bound_socket
        && let Err(err) = remove_matching_socket_if_present(&path, dev, ino)
    {
        tracing::warn!(
            path = %path.display(),
            error = %err,
            "failed to unlink control socket on shutdown"
        );
    }

    drop(listener);

    let _ = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    connections.abort_all();
}

/// Sends a single synchronous control request to `rustid` using [`DEFAULT_CONTROL_TIMEOUT`].
pub fn send_control_request(
    path: &Path,
    req: &ControlRequest,
) -> Result<ControlResponse, ControlError> {
    send_control_request_with_timeout(path, req, DEFAULT_CONTROL_TIMEOUT)
}

/// Sends a single synchronous control request to `rustid` with an explicit timeout.
pub fn send_control_request_with_timeout(
    path: &Path,
    req: &ControlRequest,
    timeout: Duration,
) -> Result<ControlResponse, ControlError> {
    let deadline = Instant::now() + timeout;
    // On Linux a full AF_UNIX listen queue blocks connect itself. Set SO_SNDTIMEO
    // before connecting, then share the remaining budget with writes and reads.
    let io_error = |err| map_client_io_error(path, timeout, err);
    let addr = SockAddr::unix(path).map_err(io_error)?;
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None).map_err(io_error)?;
    socket
        .set_write_timeout(Some(remaining_timeout(path, timeout, deadline)?))
        .map_err(io_error)?;
    socket
        .connect(&addr)
        .map_err(|source| match source.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                ControlError::NotRunning {
                    path: path.to_path_buf(),
                }
            }
            _ => io_error(source),
        })?;
    let mut stream = StdUnixStream::from(socket);
    let mut payload = serde_json::to_string(req)?;
    if payload.len() > MAX_CONTROL_LINE_BYTES {
        return Err(ControlError::LineTooLong {
            max_bytes: MAX_CONTROL_LINE_BYTES,
        });
    }
    payload.push('\n');

    write_all_with_deadline(&mut stream, payload.as_bytes(), path, timeout, deadline)?;

    let mut reader = StdBufReader::new(&stream);
    let line =
        read_bounded_line_sync(&mut reader, MAX_CONTROL_LINE_BYTES, path, timeout, deadline)?
            .ok_or_else(|| {
                ControlError::Protocol(
                    "control server closed connection without a response".to_owned(),
                )
            })?;

    let response = serde_json::from_str::<ControlResponse>(&line)?;
    Ok(response)
}

/// Parses `Rss:` and optional `Pss:` values (in KiB) from `/proc/<pid>/smaps_rollup` text.
#[must_use]
pub fn parse_smaps_rollup_kib(contents: &str) -> Option<(u64, Option<u64>)> {
    let mut rss = None;
    let mut pss = None;

    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("Rss:") {
            rss = parse_proc_kib_field(rest);
        } else if let Some(rest) = line.strip_prefix("Pss:") {
            pss = parse_proc_kib_field(rest);
        }
    }

    rss.map(|rss_kib| (rss_kib, pss))
}

/// Parses `VmRSS:` (in KiB) from `/proc/<pid>/status` text.
#[must_use]
pub fn parse_proc_status_vmrss_kib(contents: &str) -> Option<u64> {
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return parse_proc_kib_field(rest);
        }
    }
    None
}

/// Reads the current process's `(rss_kib, pss_kib)` from `/proc/self/smaps_rollup`,
/// falling back to `/proc/self/status` (`VmRSS:`) if `smaps_rollup` is unavailable.
#[must_use]
pub fn read_self_memory_kib() -> (u64, Option<u64>) {
    if let Ok(smaps) = fs::read_to_string("/proc/self/smaps_rollup")
        && let Some(parsed) = parse_smaps_rollup_kib(&smaps)
    {
        return parsed;
    }

    if let Ok(status) = fs::read_to_string("/proc/self/status")
        && let Some(rss_kib) = parse_proc_status_vmrss_kib(&status)
    {
        return (rss_kib, None);
    }

    (0, None)
}

fn parse_proc_kib_field(rest: &str) -> Option<u64> {
    rest.split_whitespace().next()?.parse::<u64>().ok()
}

fn remove_file_if_present(path: &Path) -> Result<(), ControlError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(ControlError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn remove_socket_if_present(path: &Path) -> Result<(), ControlError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => remove_file_if_present(path),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(ControlError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn remove_matching_socket_if_present(
    path: &Path,
    expected_dev: u64,
    expected_ino: u64,
) -> Result<(), ControlError> {
    match fs::symlink_metadata(path) {
        Ok(meta)
            if meta.file_type().is_socket()
                && meta.dev() == expected_dev
                && meta.ino() == expected_ino =>
        {
            remove_file_if_present(path)
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(ControlError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

async fn handle_connection(
    stream: UnixStream,
    handler_tx: async_channel::Sender<(ControlRequest, oneshot::Sender<ControlResponse>)>,
    timeout: Duration,
    max_line_bytes: usize,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = AsyncBufReader::new(read_half);

    let line = match tokio::time::timeout(
        timeout,
        read_bounded_line_async(&mut reader, max_line_bytes),
    )
    .await
    {
        Ok(Ok(Some(line))) => line,
        Ok(Ok(None)) => return,
        Ok(Err(ControlError::LineTooLong { max_bytes })) => {
            let resp = ControlResponse::Err(format!(
                "control request exceeded maximum length of {max_bytes} bytes"
            ));
            let _ = write_response_async(&mut write_half, &resp, timeout).await;
            return;
        }
        Ok(Err(ControlError::Protocol(msg))) => {
            let resp = ControlResponse::Err(msg);
            let _ = write_response_async(&mut write_half, &resp, timeout).await;
            return;
        }
        Ok(Err(err)) => {
            tracing::debug!(error = %err, "control client read failed");
            return;
        }
        Err(_) => {
            tracing::debug!(?timeout, "control client timed out before sending request");
            return;
        }
    };

    let request = match serde_json::from_str::<ControlRequest>(&line) {
        Ok(req) => req,
        Err(err) => {
            let resp = ControlResponse::Err(format!("invalid control request: {err}"));
            let _ = write_response_async(&mut write_half, &resp, timeout).await;
            return;
        }
    };

    let (reply_tx, reply_rx) = oneshot::channel();
    let response = match tokio::time::timeout(timeout, handler_tx.send((request, reply_tx))).await {
        Ok(Ok(())) => match tokio::time::timeout(timeout, reply_rx).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(_)) => {
                ControlResponse::Err("daemon closed request without a response".to_owned())
            }
            Err(_) => ControlResponse::Err("daemon timed out handling request".to_owned()),
        },
        Ok(Err(_)) => ControlResponse::Err("daemon control handler is shutting down".to_owned()),
        Err(_) => ControlResponse::Err("daemon timed out accepting control request".to_owned()),
    };

    if let Err(err) = write_response_async(&mut write_half, &response, timeout).await {
        tracing::debug!(error = %err, "failed to write control response");
    }
}

async fn write_response_async<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    response: &ControlResponse,
    timeout: Duration,
) -> Result<(), ControlError> {
    let mut payload = serde_json::to_string(response)?;
    payload.push('\n');

    tokio::time::timeout(timeout, async {
        writer.write_all(payload.as_bytes()).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| ControlError::Protocol("timed out writing control response".to_owned()))?
    .map_err(|err| ControlError::Protocol(format!("failed writing control response: {err}")))
}

async fn read_bounded_line_async<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, ControlError> {
    let mut out = Vec::new();

    loop {
        let buf = reader
            .fill_buf()
            .await
            .map_err(|err| ControlError::Protocol(format!("read error: {err}")))?;

        if buf.is_empty() {
            if out.is_empty() {
                return Ok(None);
            }
            return finalize_line(out).map(Some);
        }

        if let Some(newline_pos) = buf.iter().position(|&b| b == b'\n') {
            if out.len() + newline_pos > max_bytes {
                reader.consume(newline_pos + 1);
                return Err(ControlError::LineTooLong { max_bytes });
            }
            out.extend_from_slice(&buf[..newline_pos]);
            reader.consume(newline_pos + 1);
            return finalize_line(out).map(Some);
        }

        if out.len() + buf.len() > max_bytes {
            return Err(ControlError::LineTooLong { max_bytes });
        }

        let len = buf.len();
        out.extend_from_slice(buf);
        reader.consume(len);
    }
}

fn remaining_timeout(
    path: &Path,
    timeout: Duration,
    deadline: Instant,
) -> Result<Duration, ControlError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| ControlError::Timeout {
            path: path.to_path_buf(),
            timeout,
        })
}

fn map_client_io_error(path: &Path, timeout: Duration, source: io::Error) -> ControlError {
    match source.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => ControlError::Timeout {
            path: path.to_path_buf(),
            timeout,
        },
        _ => ControlError::Io {
            path: path.to_path_buf(),
            source,
        },
    }
}

fn write_all_with_deadline(
    stream: &mut StdUnixStream,
    mut bytes: &[u8],
    path: &Path,
    timeout: Duration,
    deadline: Instant,
) -> Result<(), ControlError> {
    while !bytes.is_empty() {
        let remaining = remaining_timeout(path, timeout, deadline)?;
        stream
            .set_write_timeout(Some(remaining))
            .map_err(|source| ControlError::Io {
                path: path.to_path_buf(),
                source,
            })?;

        match stream.write(bytes) {
            Ok(0) => {
                return Err(ControlError::Protocol(
                    "control socket closed while writing request".to_owned(),
                ));
            }
            Ok(written) => bytes = &bytes[written..],
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(source) => return Err(map_client_io_error(path, timeout, source)),
        }
    }

    let remaining = remaining_timeout(path, timeout, deadline)?;
    stream
        .set_write_timeout(Some(remaining))
        .map_err(|source| ControlError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    stream
        .flush()
        .map_err(|source| map_client_io_error(path, timeout, source))
}

fn read_bounded_line_sync(
    reader: &mut StdBufReader<&StdUnixStream>,
    max_bytes: usize,
    path: &Path,
    timeout: Duration,
    deadline: Instant,
) -> Result<Option<String>, ControlError> {
    let mut out = Vec::new();

    loop {
        let remaining = remaining_timeout(path, timeout, deadline)?;
        reader
            .get_ref()
            .set_read_timeout(Some(remaining))
            .map_err(|source| ControlError::Io {
                path: path.to_path_buf(),
                source,
            })?;

        let buf = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(source) => return Err(map_client_io_error(path, timeout, source)),
        };

        if buf.is_empty() {
            if out.is_empty() {
                return Ok(None);
            }
            return finalize_line(out).map(Some);
        }

        if let Some(newline_pos) = buf.iter().position(|&b| b == b'\n') {
            if out.len() + newline_pos > max_bytes {
                reader.consume(newline_pos + 1);
                return Err(ControlError::LineTooLong { max_bytes });
            }
            out.extend_from_slice(&buf[..newline_pos]);
            reader.consume(newline_pos + 1);
            return finalize_line(out).map(Some);
        }

        if out.len() + buf.len() > max_bytes {
            return Err(ControlError::LineTooLong { max_bytes });
        }

        let len = buf.len();
        out.extend_from_slice(buf);
        reader.consume(len);
    }
}

fn finalize_line(mut bytes: Vec<u8>) -> Result<String, ControlError> {
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    String::from_utf8(bytes)
        .map_err(|err| ControlError::Protocol(format!("invalid UTF-8 in control line: {err}")))
}
