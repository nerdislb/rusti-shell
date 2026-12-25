//! Async Unix-socket JSON-lines client for Umbriel 1.0 IPC.

use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::watch;

use crate::protocol::{UmbrielAction, UmbrielEvent, Window, Workspace};

/// Maximum permitted byte length (excluding newline) of a single IPC JSON line.
pub const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Default timeout covering connect, write, and reply read for [`UmbrielClient::send_action`].
pub const DEFAULT_ACTION_TIMEOUT: Duration = Duration::from_secs(5);

const INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_millis(100);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(2);
const SUBSCRIBE_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ERROR_LOG_CHARS: usize = 256;

/// Errors produced by Umbriel socket resolution and IPC requests.
#[derive(Debug, Error)]
pub enum UmbrielError {
    /// Neither `UMBRIEL_SOCKET` nor both `XDG_RUNTIME_DIR` and `WAYLAND_DISPLAY` were set.
    #[error(
        "cannot resolve Umbriel socket path: set UMBRIEL_SOCKET or both XDG_RUNTIME_DIR and WAYLAND_DISPLAY"
    )]
    MissingSocketEnv,

    /// I/O error while connecting to, writing to, or reading from the Umbriel socket.
    #[error("Umbriel IPC I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    /// A one-shot IPC request did not complete within the configured timeout.
    #[error("Umbriel IPC request on {path} timed out after {timeout:?}")]
    Timeout { path: PathBuf, timeout: Duration },

    /// Failed to serialize a request or parse a JSON reply.
    #[error("Umbriel IPC JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Umbriel rejected the action with an `{"err":"..."}` reply.
    #[error("Umbriel rejected action: {0}")]
    Remote(String),

    /// Peer closed the stream or violated the expected reply schema.
    #[error("Umbriel IPC protocol error: {0}")]
    Protocol(String),
}

/// Resolves the Umbriel Unix IPC socket path from explicit environment values.
///
/// A non-empty `UMBRIEL_SOCKET` value takes precedence over the fallback
/// `$XDG_RUNTIME_DIR/umbriel-$WAYLAND_DISPLAY.sock`.
pub fn resolve_socket_path(
    umbriel_socket_env: Option<&str>,
    xdg_runtime_dir: Option<&str>,
    wayland_display: Option<&str>,
) -> Result<PathBuf, UmbrielError> {
    if let Some(socket) = umbriel_socket_env.filter(|value| !value.trim().is_empty()) {
        return Ok(PathBuf::from(socket));
    }

    let runtime_dir = xdg_runtime_dir.filter(|value| !value.trim().is_empty());
    let display = wayland_display.filter(|value| !value.trim().is_empty());

    match (runtime_dir, display) {
        (Some(dir), Some(display)) => {
            Ok(PathBuf::from(dir).join(format!("umbriel-{display}.sock")))
        }
        _ => Err(UmbrielError::MissingSocketEnv),
    }
}

/// Resolves the Umbriel Unix IPC socket path from the current process environment.
pub fn resolve_socket_path_from_env() -> Result<PathBuf, UmbrielError> {
    let umbriel_socket = env::var("UMBRIEL_SOCKET").ok();
    let xdg_runtime_dir = env::var("XDG_RUNTIME_DIR").ok();
    let wayland_display = env::var("WAYLAND_DISPLAY").ok();

    resolve_socket_path(
        umbriel_socket.as_deref(),
        xdg_runtime_dir.as_deref(),
        wayland_display.as_deref(),
    )
}

#[derive(Serialize)]
struct SubscribeRequest<'a> {
    cmd: &'static str,
    events: &'a [&'a str],
}

/// Async JSON-lines client for Umbriel's Unix domain IPC socket.
#[derive(Debug, Clone)]
pub struct UmbrielClient {
    socket_path: PathBuf,
    action_timeout: Duration,
    max_line_bytes: usize,
}

impl UmbrielClient {
    /// Creates a new client targeting `socket_path` with default timeout and line-size bounds.
    #[must_use]
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            action_timeout: DEFAULT_ACTION_TIMEOUT,
            max_line_bytes: MAX_LINE_BYTES,
        }
    }

    /// Overrides the timeout applied to [`Self::send_action`].
    #[must_use]
    pub fn with_action_timeout(mut self, timeout: Duration) -> Self {
        self.action_timeout = timeout;
        self
    }

    /// Returns the configured Umbriel IPC socket path.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Sends a single typed action to Umbriel and validates its `{"ok":...}` / `{"err":"..."}` reply.
    pub async fn send_action(&self, action: UmbrielAction) -> Result<(), UmbrielError> {
        let mut payload = serde_json::to_string(&action)?;
        payload.push('\n');
        self.request(&payload).await.map(drop)
    }

    /// Reads the current workspaces once, for decisions that must not use an older event snapshot.
    pub async fn workspaces(&self) -> Result<Vec<Workspace>, UmbrielError> {
        let reply = self.request("{\"cmd\":\"workspaces\"}\n").await?;
        Ok(serde_json::from_value(reply)?)
    }

    /// Reads window membership for a one-off workspace occupancy check.
    pub async fn windows(&self) -> Result<Vec<Window>, UmbrielError> {
        let reply = self.request("{\"cmd\":\"windows\"}\n").await?;
        Ok(serde_json::from_value(reply)?)
    }

    /// Sends one JSON line and returns the value of its `{"ok":...}` reply.
    async fn request(&self, payload: &str) -> Result<serde_json::Value, UmbrielError> {
        let timeout = self.action_timeout;
        tokio::time::timeout(timeout, self.request_inner(payload))
            .await
            .map_err(|_| UmbrielError::Timeout {
                path: self.socket_path.clone(),
                timeout,
            })?
    }

    async fn request_inner(&self, payload: &str) -> Result<serde_json::Value, UmbrielError> {
        let mut stream = UnixStream::connect(&self.socket_path)
            .await
            .map_err(|source| UmbrielError::Io {
                path: self.socket_path.clone(),
                source,
            })?;

        stream
            .write_all(payload.as_bytes())
            .await
            .map_err(|source| UmbrielError::Io {
                path: self.socket_path.clone(),
                source,
            })?;
        stream.flush().await.map_err(|source| UmbrielError::Io {
            path: self.socket_path.clone(),
            source,
        })?;

        let mut reader = BufReader::new(stream);
        match read_bounded_line(&mut reader, self.max_line_bytes)
            .await
            .map_err(|source| UmbrielError::Io {
                path: self.socket_path.clone(),
                source,
            })? {
            BoundedLine::Eof => Err(UmbrielError::Protocol(
                "compositor closed connection before replying".to_owned(),
            )),
            BoundedLine::Oversized { bytes_discarded } => Err(UmbrielError::Protocol(format!(
                "compositor reply exceeded maximum line size ({bytes_discarded} bytes)"
            ))),
            BoundedLine::Line(bytes) => parse_reply(&bytes),
        }
    }

    /// Subscribes to Umbriel event families and streams parsed [`UmbrielEvent`] snapshots into `tx`.
    ///
    /// Malformed JSON lines and lines exceeding [`MAX_LINE_BYTES`] are logged and skipped without
    /// terminating the stream. If the compositor rejects the subscription with a JSON `{"err":...}`
    /// reply, the error is logged and the loop exits immediately without reconnecting. On
    /// connection failure or EOF, the loop reconnects with bounded exponential backoff (`100ms` up
    /// to `2s`) until `shutdown` becomes `true` or `tx` closes.
    pub async fn subscribe_loop(
        &self,
        events: &[&str],
        tx: async_channel::Sender<UmbrielEvent>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let subscribe_payload = match serde_json::to_string(&SubscribeRequest {
            cmd: "subscribe",
            events,
        }) {
            Ok(mut serialized) => {
                serialized.push('\n');
                serialized
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to serialize Umbriel subscribe request");
                return;
            }
        };

        let mut backoff = INITIAL_RECONNECT_BACKOFF;

        loop {
            if *shutdown.borrow_and_update() || tx.is_closed() {
                break;
            }

            let connect_res = tokio::select! {
                biased;
                () = wait_for_shutdown(&mut shutdown) => break,
                res = UnixStream::connect(&self.socket_path) => res,
            };

            let mut stream = match connect_res {
                Ok(stream) => stream,
                Err(err) => {
                    tracing::warn!(
                        path = %self.socket_path.display(),
                        error = %err,
                        delay_ms = backoff.as_millis(),
                        "failed to connect to Umbriel socket; backing off"
                    );
                    if !sleep_or_shutdown(backoff, &mut shutdown).await {
                        break;
                    }
                    backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
                    continue;
                }
            };

            let write_res = tokio::select! {
                biased;
                () = wait_for_shutdown(&mut shutdown) => break,
                res = tokio::time::timeout(SUBSCRIBE_WRITE_TIMEOUT, async {
                    stream.write_all(subscribe_payload.as_bytes()).await?;
                    stream.flush().await
                }) => res,
            };

            match write_res {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    tracing::warn!(
                        path = %self.socket_path.display(),
                        error = %err,
                        delay_ms = backoff.as_millis(),
                        "failed to send Umbriel subscribe request; reconnecting"
                    );
                    if !sleep_or_shutdown(backoff, &mut shutdown).await {
                        break;
                    }
                    backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
                    continue;
                }
                Err(_) => {
                    tracing::warn!(
                        path = %self.socket_path.display(),
                        timeout_ms = SUBSCRIBE_WRITE_TIMEOUT.as_millis(),
                        delay_ms = backoff.as_millis(),
                        "timed out sending Umbriel subscribe request; reconnecting"
                    );
                    if !sleep_or_shutdown(backoff, &mut shutdown).await {
                        break;
                    }
                    backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
                    continue;
                }
            }

            let mut reader = BufReader::new(stream);
            loop {
                let line_res = tokio::select! {
                    biased;
                    () = wait_for_shutdown(&mut shutdown) => return,
                    res = read_bounded_line(&mut reader, self.max_line_bytes) => res,
                };

                match line_res {
                    Ok(BoundedLine::Eof) => {
                        tracing::warn!(
                            path = %self.socket_path.display(),
                            "Umbriel IPC subscription closed (EOF); reconnecting"
                        );
                        break;
                    }
                    Ok(BoundedLine::Oversized { bytes_discarded }) => {
                        tracing::warn!(
                            path = %self.socket_path.display(),
                            bytes_discarded,
                            max_bytes = self.max_line_bytes,
                            "skipping oversized Umbriel IPC event line"
                        );
                    }
                    Ok(BoundedLine::Line(line)) => {
                        if line.iter().all(u8::is_ascii_whitespace) {
                            continue;
                        }
                        if let Some(msg) = extract_error_reply(&line) {
                            tracing::error!(
                                path = %self.socket_path.display(),
                                error = %msg,
                                "Umbriel rejected subscription"
                            );
                            return;
                        }
                        match serde_json::from_slice::<UmbrielEvent>(&line) {
                            Ok(event) => {
                                backoff = INITIAL_RECONNECT_BACKOFF;
                                let send_res = tokio::select! {
                                    biased;
                                    () = wait_for_shutdown(&mut shutdown) => return,
                                    res = tx.send(event) => res,
                                };
                                if send_res.is_err() {
                                    tracing::debug!(
                                        "Umbriel event channel closed; stopping subscribe loop"
                                    );
                                    return;
                                }
                            }
                            Err(err) => {
                                tracing::warn!(
                                    path = %self.socket_path.display(),
                                    error = %err,
                                    line_bytes = line.len(),
                                    "skipping malformed Umbriel IPC JSON line"
                                );
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            path = %self.socket_path.display(),
                            error = %err,
                            "Umbriel IPC read error; reconnecting"
                        );
                        break;
                    }
                }
            }

            if *shutdown.borrow_and_update() || tx.is_closed() {
                break;
            }
            if !sleep_or_shutdown(backoff, &mut shutdown).await {
                break;
            }
            backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
        }
    }
}

#[derive(Deserialize)]
struct ErrorReplyEnvelope {
    err: serde_json::Value,
}

fn extract_error_reply(bytes: &[u8]) -> Option<String> {
    let envelope: ErrorReplyEnvelope = serde_json::from_slice(bytes).ok()?;
    let raw = envelope
        .err
        .as_str()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| envelope.err.to_string());
    Some(truncate_for_log(&raw, MAX_ERROR_LOG_CHARS))
}

fn truncate_for_log(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn parse_reply(bytes: &[u8]) -> Result<serde_json::Value, UmbrielError> {
    let mut value: serde_json::Value = serde_json::from_slice(bytes)?;
    let Some(obj) = value.as_object_mut() else {
        return Err(UmbrielError::Protocol(
            "expected JSON object reply from compositor".to_owned(),
        ));
    };

    if let Some(err_val) = obj.get("err") {
        let message = err_val
            .as_str()
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| err_val.to_string());
        return Err(UmbrielError::Remote(message));
    }

    if let Some(ok) = obj.remove("ok") {
        return Ok(ok);
    }

    Err(UmbrielError::Protocol(format!(
        "unexpected compositor reply without 'ok' or 'err' key: {value}"
    )))
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow_and_update() {
        return;
    }
    loop {
        if shutdown.changed().await.is_err() {
            return;
        }
        if *shutdown.borrow_and_update() {
            return;
        }
    }
}

/// Sleeps for `delay`, returning `false` if shutdown fired before the timer elapsed.
async fn sleep_or_shutdown(delay: Duration, shutdown: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        biased;
        () = wait_for_shutdown(shutdown) => false,
        () = tokio::time::sleep(delay) => true,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum BoundedLine {
    Line(Vec<u8>),
    Oversized { bytes_discarded: usize },
    Eof,
}

fn reserve_bounded(buf: &mut Vec<u8>, total_len: usize, max_bytes: usize) {
    if total_len > buf.capacity() {
        let target_cap = buf
            .capacity()
            .saturating_mul(2)
            .max(total_len)
            .min(max_bytes);
        buf.reserve_exact(target_cap.saturating_sub(buf.len()));
    }
}

/// Reads a single newline-delimited line without allocating beyond `max_bytes`.
///
/// If a line exceeds `max_bytes`, accumulated bytes are dropped immediately and the remainder of
/// that line is drained up to the next `\n` (or EOF) so subsequent lines remain aligned.
async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<BoundedLine> {
    let mut buf = Vec::new();
    let mut oversized = false;
    let mut bytes_discarded: usize = 0;

    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if oversized {
                return Ok(BoundedLine::Oversized { bytes_discarded });
            }
            if buf.is_empty() {
                return Ok(BoundedLine::Eof);
            }
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(BoundedLine::Line(buf));
        }

        if let Some(newline_idx) = available.iter().position(|&byte| byte == b'\n') {
            let segment = &available[..newline_idx];
            let consume_len = newline_idx + 1;

            if oversized {
                bytes_discarded = bytes_discarded.saturating_add(segment.len());
                reader.consume(consume_len);
                return Ok(BoundedLine::Oversized { bytes_discarded });
            }

            let total_len = buf.len().saturating_add(segment.len());
            if total_len > max_bytes {
                reader.consume(consume_len);
                return Ok(BoundedLine::Oversized {
                    bytes_discarded: total_len,
                });
            }

            reserve_bounded(&mut buf, total_len, max_bytes);
            buf.extend_from_slice(segment);
            reader.consume(consume_len);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(BoundedLine::Line(buf));
        }

        let chunk_len = available.len();
        if oversized {
            bytes_discarded = bytes_discarded.saturating_add(chunk_len);
            reader.consume(chunk_len);
            continue;
        }

        let total_len = buf.len().saturating_add(chunk_len);
        if total_len > max_bytes {
            bytes_discarded = total_len;
            buf = Vec::new();
            oversized = true;
            reader.consume(chunk_len);
            continue;
        }

        reserve_bounded(&mut buf, total_len, max_bytes);
        buf.extend_from_slice(available);
        reader.consume(chunk_len);
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::BufReader;

    use super::{BoundedLine, MAX_ERROR_LOG_CHARS, extract_error_reply, read_bounded_line};

    #[test]
    fn extract_error_reply_handles_string_arbitrary_json_truncation_and_events() {
        assert_eq!(
            extract_error_reply(br#"{"err":"unknown event family"}"#).as_deref(),
            Some("unknown event family")
        );
        assert_eq!(
            extract_error_reply(br#"{"err":{"code":400,"detail":"bad"}}"#).as_deref(),
            Some(r#"{"code":400,"detail":"bad"}"#)
        );
        assert_eq!(
            extract_error_reply(br#"{"err":null}"#).as_deref(),
            Some("null")
        );

        let long_err = format!(r#"{{"err":"{}"}}"#, "ä".repeat(MAX_ERROR_LOG_CHARS + 20));
        let truncated =
            extract_error_reply(long_err.as_bytes()).expect("long err should extract cleanly");
        assert!(truncated.ends_with("..."));
        assert_eq!(truncated.chars().count(), MAX_ERROR_LOG_CHARS + 3);

        // Regular events (even with nested "err" inside "data") must not match.
        assert_eq!(
            extract_error_reply(br#"{"event":"custom","data":{"err":"nested"}}"#),
            None
        );
        assert_eq!(extract_error_reply(b"not-json"), None);
    }

    #[tokio::test]
    async fn read_bounded_line_enforces_exact_cap_and_recovers_alignment() {
        let input = b"12345678\r\n123456789\nok\n";
        // Use a tiny 3-byte reader buffer to force multi-chunk accumulation and draining.
        let mut reader = BufReader::with_capacity(3, &input[..]);

        // 8 payload bytes plus '\r' equals 9 bytes before '\n', fitting exactly at cap 9.
        let line1 = read_bounded_line(&mut reader, 9)
            .await
            .expect("read CRLF line at cap");
        match line1 {
            BoundedLine::Line(bytes) => {
                assert_eq!(bytes, b"12345678");
                assert!(bytes.capacity() <= 9);
            }
            other => panic!("expected Line, got {other:?}"),
        }

        // Next line is 9 bytes, read with cap 8 -> Oversized, drained up to '\n'.
        let line2 = read_bounded_line(&mut reader, 8)
            .await
            .expect("read oversized line");
        assert_eq!(line2, BoundedLine::Oversized { bytes_discarded: 9 });

        // Subsequent line remains cleanly aligned.
        let line3 = read_bounded_line(&mut reader, 8)
            .await
            .expect("read following line");
        assert_eq!(line3, BoundedLine::Line(b"ok".to_vec()));

        // Final read hits EOF.
        let eof = read_bounded_line(&mut reader, 8).await.expect("read EOF");
        assert_eq!(eof, BoundedLine::Eof);
    }

    #[tokio::test]
    async fn read_bounded_line_handles_oversized_line_at_eof_without_newline() {
        let input = b"abcdefghijk";
        let mut reader = BufReader::with_capacity(4, &input[..]);

        let oversized = read_bounded_line(&mut reader, 5)
            .await
            .expect("read oversized line hitting EOF");
        assert_eq!(
            oversized,
            BoundedLine::Oversized {
                bytes_discarded: 11
            }
        );

        let eof = read_bounded_line(&mut reader, 5).await.expect("read EOF");
        assert_eq!(eof, BoundedLine::Eof);
    }
}
