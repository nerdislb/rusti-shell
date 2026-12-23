//! Event-driven PipeWire / PulseAudio backend powered by `pactl`.
//!
//! Every `pactl` invocation runs under `LC_ALL=C` to prevent localized strings on
//! non-English hosts, spawns with `Stdio::null()` stdin and `.kill_on_drop(true)`,
//! and explicitly kills and reaps long-lived child processes on shutdown.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};

use crate::{
    AudioSink, AudioState, AudioStream, ServiceCommand, ServiceEvent, run_cancellable,
    send_cancellable, sleep_cancellable,
};

const SUBSCRIBE_DEBOUNCE: Duration = Duration::from_millis(50);
const CHILD_REAP_TIMEOUT: Duration = Duration::from_millis(250);
const PACTL_CMD_TIMEOUT: Duration = Duration::from_secs(5);
const INITIAL_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(10);
const STABLE_SESSION_THRESHOLD: Duration = Duration::from_secs(5);
const MAX_AUDIO_STREAMS: usize = 32;
const MAX_LABEL_CHARS: usize = 64;

#[derive(Debug, Deserialize)]
struct PactlSinkEntry {
    #[serde(default)]
    index: Option<u32>,
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    mute: Option<bool>,
    #[serde(default)]
    volume: Option<HashMap<String, PactlChannelVolume>>,
}

#[derive(Debug, Deserialize)]
struct PactlSinkInputEntry {
    index: u32,
    #[serde(default)]
    sink: Option<u32>,
    #[serde(default)]
    mute: Option<bool>,
    #[serde(default)]
    has_volume: Option<bool>,
    #[serde(default)]
    volume_writable: Option<bool>,
    #[serde(default)]
    volume: Option<HashMap<String, PactlChannelVolume>>,
    #[serde(default)]
    properties: Option<HashMap<String, serde_json::Value>>,
}

#[derive(Debug, Deserialize)]
struct PactlChannelVolume {
    #[serde(default)]
    value: Option<u64>,
    #[serde(default)]
    value_percent: Option<String>,
}

fn sanitize_audio_label(raw: &str, max_chars: usize) -> Option<String> {
    let mut out = String::new();
    let mut count = 0usize;
    let mut pending_space = false;

    for ch in raw.chars() {
        if matches!(
            ch,
            '\u{061c}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}'
        ) {
            continue;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if count + 1 >= max_chars {
                break;
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= max_chars {
            break;
        }
        out.push(ch);
        count += 1;
    }

    (!out.is_empty()).then_some(out)
}

/// Parses `pactl --format=json list sinks` output and selects the active default sink.
///
/// Channel percentages in `volume` are averaged with rounding (empty map -> `0`).
/// If `default_sink` is empty or unmatched, falls back to the first sink in the array
/// for display without changing the server's audio route.
pub fn parse_pactl_sinks_json(json: &str, default_sink: &str) -> Result<AudioState, String> {
    let entries: Vec<PactlSinkEntry> = serde_json::from_str(json)
        .map_err(|err| format!("failed to parse pactl sinks JSON: {err}"))?;

    if entries.is_empty() {
        return Ok(AudioState::default());
    }

    let trimmed_default = default_sink.trim();
    let selected_idx = entries
        .iter()
        .position(|sink| !trimmed_default.is_empty() && sink.name == trimmed_default)
        .unwrap_or(0);

    let selected = &entries[selected_idx];
    let volume_percent = selected
        .volume
        .as_ref()
        .map_or(0, average_channel_volume_percent);

    let sinks = entries
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            let description = entry
                .description
                .as_deref()
                .and_then(|desc| sanitize_audio_label(desc, MAX_LABEL_CHARS))
                .or_else(|| sanitize_audio_label(&entry.name, MAX_LABEL_CHARS))
                .unwrap_or_else(|| entry.name.clone());
            AudioSink {
                index: entry.index.unwrap_or(0),
                name: entry.name.clone(),
                description,
                is_default: idx == selected_idx,
            }
        })
        .collect();

    Ok(AudioState {
        default_sink: selected.name.clone(),
        volume_percent,
        muted: selected.mute.unwrap_or(false),
        mic_muted: false,
        sinks,
        streams: Vec::new(),
    })
}

/// Parses `pactl --format=json list sink-inputs` into sorted controllable playback streams.
///
/// Streams that explicitly disable volume control (`has_volume: false` or
/// `volume_writable: false`) are omitted. Labels are sanitized against control and
/// bidirectional formatting characters, and the list is capped to keep UI rendering bounded.
pub fn parse_pactl_sink_inputs_json(json: &str) -> Result<Vec<AudioStream>, String> {
    let entries: Vec<PactlSinkInputEntry> = serde_json::from_str(json)
        .map_err(|err| format!("failed to parse pactl sink-inputs JSON: {err}"))?;

    let mut streams = Vec::new();
    for entry in entries {
        if entry.has_volume == Some(false) || entry.volume_writable == Some(false) {
            continue;
        }
        let prop_str = |key: &str| {
            entry
                .properties
                .as_ref()
                .and_then(|props| props.get(key))
                .and_then(serde_json::Value::as_str)
                .and_then(|val| sanitize_audio_label(val, MAX_LABEL_CHARS))
        };
        let app_name = prop_str("application.name")
            .or_else(|| prop_str("node.description"))
            .or_else(|| prop_str("application.process.binary"))
            .or_else(|| prop_str("media.name"))
            .unwrap_or_else(|| format!("Stream #{}", entry.index));
        let media_name =
            prop_str("media.name").filter(|media| !media.eq_ignore_ascii_case(&app_name));
        let volume_percent = entry
            .volume
            .as_ref()
            .map_or(0, average_channel_volume_percent);

        streams.push(AudioStream {
            index: entry.index,
            app_name,
            media_name,
            sink_index: entry.sink,
            volume_percent,
            muted: entry.mute.unwrap_or(false),
        });
    }

    streams.sort_by(|a, b| {
        (a.app_name.to_ascii_lowercase(), a.index).cmp(&(b.app_name.to_ascii_lowercase(), b.index))
    });
    streams.truncate(MAX_AUDIO_STREAMS);
    Ok(streams)
}

fn average_channel_volume_percent(channels: &HashMap<String, PactlChannelVolume>) -> u16 {
    if channels.is_empty() {
        return 0;
    }

    let mut sum: u64 = 0;
    let mut count: u64 = 0;

    for channel in channels.values() {
        if let Some(pct) = parse_channel_percent(channel) {
            sum = sum.saturating_add(u64::from(pct));
            count += 1;
        }
    }

    if count == 0 {
        return 0;
    }

    let avg = (sum + count / 2) / count;
    avg.min(u64::from(u16::MAX)) as u16
}

fn parse_channel_percent(channel: &PactlChannelVolume) -> Option<u32> {
    if let Some(raw_pct) = channel.value_percent.as_deref() {
        let stripped = raw_pct.trim().trim_end_matches('%').trim();
        if let Ok(parsed) = stripped.parse::<u32>() {
            return Some(parsed);
        }
    }
    channel
        .value
        .map(|val| ((u128::from(val) * 100 + 32_768) / 65_536).min(u128::from(u32::MAX)) as u32)
}

/// Parses `LC_ALL=C pactl get-source-mute ...` output (`"Mute: yes"` / `"Mute: no"`).
#[must_use]
pub fn parse_pactl_mute_output(output: &str) -> Option<bool> {
    for line in output.lines() {
        if let Some(rest) = line.trim().strip_prefix("Mute:") {
            return match rest.trim() {
                "yes" => Some(true),
                "no" => Some(false),
                _ => None,
            };
        }
    }
    None
}

/// Computes a volume adjustment clamped strictly to `0..=max_volume_percent`.
#[must_use]
pub fn clamp_adjusted_volume(current: u16, delta: i16, max_volume_percent: u16) -> u16 {
    let adjusted = i32::from(current).saturating_add(i32::from(delta));
    adjusted.clamp(0, i32::from(max_volume_percent)) as u16
}

/// Returns `true` when an `LC_ALL=C pactl subscribe` event line affects output sinks,
/// playback streams (`sink-input`), input sources, or server defaults, ignoring noisy
/// `source-output`, `client`, and `module` events.
#[must_use]
pub fn parse_pactl_subscribe_event(line: &str) -> bool {
    let trimmed = line.trim();
    let Some(rest) = trimmed.strip_prefix("Event '") else {
        return false;
    };
    let Some((kind, after_kind)) = rest.split_once("' on ") else {
        return false;
    };
    if !matches!(kind, "new" | "change" | "remove") {
        return false;
    }
    let target = after_kind.split_whitespace().next().unwrap_or("");
    matches!(target, "sink" | "sink-input" | "source" | "server")
}

/// Spawns a long-lived child command (such as `pactl subscribe`) with `LC_ALL=C`,
/// `Stdio::null()` stdin, piped stdout, and `.kill_on_drop(true)`.
///
/// Reads stdout lines while cancelling promptly on `shutdown` (or when `burst_tx` closes),
/// coalesces bursts of lines accepted by `filter`, signals `burst_tx`, and guarantees the
/// child process is explicitly killed and reaped before returning.
pub async fn run_child_event_watcher<Filter>(
    program: &str,
    args: &[&str],
    debounce: Duration,
    mut shutdown: watch::Receiver<bool>,
    pid_observer: Option<watch::Sender<Option<u32>>>,
    mut filter: Filter,
    burst_tx: mpsc::Sender<()>,
) -> Result<(), String>
where
    Filter: FnMut(&str) -> bool,
{
    if *shutdown.borrow_and_update() || burst_tx.is_closed() {
        return Ok(());
    }

    let mut child = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| format!("failed to spawn `{program}`: {err}"))?;

    if let Some(ref observer) = pid_observer {
        let _ = observer.send(child.id());
    }

    let Some(stdout) = child.stdout.take() else {
        reap_child(&mut child).await;
        return Err(format!("`{program}` stdout pipe was unavailable"));
    };

    let mut lines = BufReader::new(stdout).lines();
    let mut pending = false;
    let coalesce_timer = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(coalesce_timer);
    let mut stream_err: Option<String> = None;

    loop {
        if *shutdown.borrow_and_update() || burst_tx.is_closed() {
            break;
        }

        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            () = burst_tx.closed() => {
                break;
            }
            () = &mut coalesce_timer, if pending => {
                pending = false;
                match burst_tx.try_send(()) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(())) => {}
                    Err(mpsc::error::TrySendError::Closed(())) => break,
                }
            }
            line_res = lines.next_line() => {
                match line_res {
                    Ok(Some(line)) => {
                        if filter(&line) && !pending {
                            pending = true;
                            coalesce_timer
                                .as_mut()
                                .reset(tokio::time::Instant::now() + debounce);
                        }
                    }
                    Ok(None) => {
                        stream_err = Some(format!("`{program}` exited unexpectedly"));
                        break;
                    }
                    Err(err) => {
                        stream_err = Some(format!("failed reading `{program}` stdout: {err}"));
                        break;
                    }
                }
            }
        }
    }

    reap_child(&mut child).await;
    if *shutdown.borrow_and_update() || burst_tx.is_closed() {
        return Ok(());
    }
    match stream_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

async fn reap_child(child: &mut Child) {
    let _ = child.start_kill();
    let _ = tokio::time::timeout(CHILD_REAP_TIMEOUT, child.wait()).await;
}

/// Shared serializer coordinating `pactl` snapshot queries and audio commands so
/// a slower background watcher refresh can never emit a stale [`AudioState`] after
/// a newer command completes.
#[derive(Debug, Clone, Default)]
pub struct AudioSync {
    last_emitted: Arc<AsyncMutex<Option<Option<AudioState>>>>,
}

impl AudioSync {
    /// Creates a fresh [`AudioSync`] coordinator with no previously emitted snapshot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

enum RefreshOutcome {
    Updated,
    Cancelled,
    Failed(String),
}

enum ApplyAudioOutcome {
    Updated(AudioState),
    NotAudio,
    Cancelled,
}

/// Watches PipeWire / PulseAudio state via `pactl subscribe` and publishes coalesced
/// [`ServiceEvent::Audio`] snapshots.
///
/// Backs off cleanly (capped at 10 s) when `pactl` or the audio daemon is unavailable,
/// and reaps the `pactl subscribe` child cleanly on `shutdown`.
pub async fn run_audio_watcher(
    tx: async_channel::Sender<ServiceEvent>,
    shutdown: watch::Receiver<bool>,
) {
    run_audio_watcher_with_sync(tx, shutdown, AudioSync::new()).await;
}

/// Watches PipeWire / PulseAudio state via `pactl subscribe` while coordinating
/// snapshots and deduplication with command execution through `sync`.
pub async fn run_audio_watcher_with_sync(
    tx: async_channel::Sender<ServiceEvent>,
    shutdown: watch::Receiver<bool>,
    sync: AudioSync,
) {
    run_audio_watcher_with_program_and_sync("pactl", tx, shutdown, sync).await;
}

/// Watches audio state using an explicit `pactl`-compatible `program` path and
/// shared [`AudioSync`] coordinator (primarily for isolated fixture tests).
pub async fn run_audio_watcher_with_program_and_sync(
    program: &str,
    tx: async_channel::Sender<ServiceEvent>,
    mut shutdown: watch::Receiver<bool>,
    sync: AudioSync,
) {
    let mut backoff = INITIAL_BACKOFF;
    let mut logged_failure = false;

    loop {
        if *shutdown.borrow_and_update() || tx.is_closed() {
            return;
        }

        match refresh_audio_snapshot(program, &tx, &sync, &mut shutdown).await {
            RefreshOutcome::Cancelled => return,
            RefreshOutcome::Updated => {}
            RefreshOutcome::Failed(err) => {
                if !logged_failure {
                    tracing::warn!(error = %err, "audio snapshot via pactl failed; backing off");
                    logged_failure = true;
                }
                if !sleep_cancellable(backoff, &mut shutdown).await {
                    return;
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        }

        let started_at = Instant::now();
        let (burst_tx, mut burst_rx) = mpsc::channel::<()>(1);
        let watcher_fut = run_child_event_watcher(
            program,
            &["subscribe"],
            SUBSCRIBE_DEBOUNCE,
            shutdown.clone(),
            None,
            parse_pactl_subscribe_event,
            burst_tx,
        );
        tokio::pin!(watcher_fut);

        // pactl has no subscription-ready message. Reconcile once after startup
        // to capture changes between the initial snapshot and the live stream.
        // The first real burst can serve as that reconciliation instead.
        let mut startup = true;
        let watcher_res = loop {
            tokio::select! {
                biased;
                res = &mut watcher_fut => break res,
                maybe_burst = async {
                    if startup {
                        tokio::time::timeout(SUBSCRIBE_DEBOUNCE, burst_rx.recv()).await.unwrap_or(Some(()))
                    } else {
                        burst_rx.recv().await
                    }
                } => {
                    startup = false;
                    if maybe_burst.is_none() {
                        break watcher_fut.await;
                    }
                    match refresh_audio_snapshot(program, &tx, &sync, &mut shutdown).await {
                        RefreshOutcome::Cancelled => {
                            drop(burst_rx);
                            let _ = watcher_fut.await;
                            return;
                        }
                        RefreshOutcome::Updated => {}
                        RefreshOutcome::Failed(err) => {
                            tracing::debug!(error = %err, "audio refresh after pactl event failed");
                        }
                    }
                }
            }
        };

        if *shutdown.borrow_and_update() || tx.is_closed() {
            return;
        }

        if started_at.elapsed() >= STABLE_SESSION_THRESHOLD {
            backoff = INITIAL_BACKOFF;
            logged_failure = false;
        }

        if let Err(err) = watcher_res {
            if !logged_failure {
                tracing::warn!(error = %err, "pactl subscribe stopped; restarting after backoff");
                logged_failure = true;
            }
            if !sleep_cancellable(backoff, &mut shutdown).await {
                return;
            }
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }
}

async fn refresh_audio_snapshot(
    program: &str,
    tx: &async_channel::Sender<ServiceEvent>,
    sync: &AudioSync,
    shutdown: &mut watch::Receiver<bool>,
) -> RefreshOutcome {
    let Some(mut last_emitted) = run_cancellable(shutdown, sync.last_emitted.lock()).await else {
        return RefreshOutcome::Cancelled;
    };
    match query_audio_state_cancellable_with_program(program, Some(shutdown)).await {
        Ok(None) => RefreshOutcome::Cancelled,
        Ok(Some(state)) => {
            if emit_if_changed(tx, &mut last_emitted, Some(state), shutdown).await {
                RefreshOutcome::Updated
            } else {
                RefreshOutcome::Cancelled
            }
        }
        Err(err) => {
            if emit_if_changed(tx, &mut last_emitted, None, shutdown).await {
                RefreshOutcome::Failed(err)
            } else {
                RefreshOutcome::Cancelled
            }
        }
    }
}

async fn emit_if_changed(
    tx: &async_channel::Sender<ServiceEvent>,
    last_emitted: &mut Option<Option<AudioState>>,
    next: Option<AudioState>,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    if last_emitted.as_ref() == Some(&next) {
        return true;
    }
    *last_emitted = Some(next.clone());
    send_cancellable(tx, ServiceEvent::Audio(next), shutdown).await
}

/// Applies an audio [`ServiceCommand`] via `pactl`, clamping volume adjustments strictly
/// to `0..=max_volume_percent`, and returns the updated [`AudioState`] snapshot.
///
/// Disappearing playback streams and unplugged outputs are reconciled cleanly by returning
/// the refreshed [`AudioState`] snapshot rather than failing with stale state. Explicit
/// `SetDefaultSink` only changes the server default sink and never auto-moves existing
/// streams. Non-audio [`ServiceCommand`] variants return `Ok(None)`.
pub async fn apply_audio_command(
    cmd: ServiceCommand,
    max_volume_percent: u16,
) -> Result<Option<AudioState>, String> {
    match apply_audio_command_inner("pactl", cmd, max_volume_percent, None).await? {
        ApplyAudioOutcome::Updated(state) => Ok(Some(state)),
        ApplyAudioOutcome::NotAudio => Ok(None),
        ApplyAudioOutcome::Cancelled => Err("audio command cancelled".to_owned()),
    }
}

/// Applies an audio [`ServiceCommand`] via `pactl` while holding `sync` across both
/// state mutation/query and event emission so background watcher refreshes stay strictly
/// ordered with command results.
///
/// Returns `Ok(true)` to continue the command loop, `Ok(false)` if shutdown or channel
/// closure cancelled execution, or `Err` if `pactl` failed.
pub async fn execute_audio_command_with_sync(
    cmd: ServiceCommand,
    max_volume_percent: u16,
    sync: &AudioSync,
    tx: &async_channel::Sender<ServiceEvent>,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<bool, String> {
    execute_audio_command_with_program("pactl", cmd, max_volume_percent, sync, tx, shutdown).await
}

/// Applies an audio [`ServiceCommand`] using an explicit `pactl`-compatible `program`
/// path while holding `sync` across mutation, query, and event emission.
pub async fn execute_audio_command_with_program(
    program: &str,
    cmd: ServiceCommand,
    max_volume_percent: u16,
    sync: &AudioSync,
    tx: &async_channel::Sender<ServiceEvent>,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<bool, String> {
    if !matches!(
        cmd,
        ServiceCommand::SetVolume(_)
            | ServiceCommand::AdjustVolume(_)
            | ServiceCommand::ToggleMute
            | ServiceCommand::ToggleMicMute
            | ServiceCommand::SetDefaultSink(_)
            | ServiceCommand::SetStreamVolume { .. }
            | ServiceCommand::ToggleStreamMute(_)
    ) {
        return Ok(true);
    }

    let Some(mut last_emitted) = run_cancellable(shutdown, sync.last_emitted.lock()).await else {
        return Ok(false);
    };
    match apply_audio_command_inner(program, cmd, max_volume_percent, Some(shutdown)).await? {
        ApplyAudioOutcome::Updated(state) => {
            Ok(emit_if_changed(tx, &mut last_emitted, Some(state), shutdown).await)
        }
        ApplyAudioOutcome::NotAudio => Ok(true),
        ApplyAudioOutcome::Cancelled => Ok(false),
    }
}

async fn apply_audio_command_inner(
    program: &str,
    cmd: ServiceCommand,
    max_volume_percent: u16,
    mut shutdown: Option<&mut watch::Receiver<bool>>,
) -> Result<ApplyAudioOutcome, String> {
    match cmd {
        ServiceCommand::SetVolume(target) => {
            let clamped = target.min(max_volume_percent);
            let pct_arg = format!("{clamped}%");
            if run_pactl_cancellable_with_program(
                program,
                &["set-sink-volume", "@DEFAULT_SINK@", &pct_arg],
                shutdown.as_deref_mut(),
            )
            .await?
            .is_none()
            {
                return Ok(ApplyAudioOutcome::Cancelled);
            }
            match query_audio_state_cancellable_with_program(program, shutdown).await? {
                Some(state) => Ok(ApplyAudioOutcome::Updated(state)),
                None => Ok(ApplyAudioOutcome::Cancelled),
            }
        }
        ServiceCommand::AdjustVolume(delta) => {
            let Some(current) =
                query_audio_state_cancellable_with_program(program, shutdown.as_deref_mut())
                    .await?
            else {
                return Ok(ApplyAudioOutcome::Cancelled);
            };
            let target = clamp_adjusted_volume(current.volume_percent, delta, max_volume_percent);
            let pct_arg = format!("{target}%");
            if run_pactl_cancellable_with_program(
                program,
                &["set-sink-volume", "@DEFAULT_SINK@", &pct_arg],
                shutdown.as_deref_mut(),
            )
            .await?
            .is_none()
            {
                return Ok(ApplyAudioOutcome::Cancelled);
            }
            match query_audio_state_cancellable_with_program(program, shutdown).await? {
                Some(state) => Ok(ApplyAudioOutcome::Updated(state)),
                None => Ok(ApplyAudioOutcome::Cancelled),
            }
        }
        ServiceCommand::ToggleMute => {
            if run_pactl_cancellable_with_program(
                program,
                &["set-sink-mute", "@DEFAULT_SINK@", "toggle"],
                shutdown.as_deref_mut(),
            )
            .await?
            .is_none()
            {
                return Ok(ApplyAudioOutcome::Cancelled);
            }
            match query_audio_state_cancellable_with_program(program, shutdown).await? {
                Some(state) => Ok(ApplyAudioOutcome::Updated(state)),
                None => Ok(ApplyAudioOutcome::Cancelled),
            }
        }
        ServiceCommand::ToggleMicMute => {
            if run_pactl_cancellable_with_program(
                program,
                &["set-source-mute", "@DEFAULT_SOURCE@", "toggle"],
                shutdown.as_deref_mut(),
            )
            .await?
            .is_none()
            {
                return Ok(ApplyAudioOutcome::Cancelled);
            }
            match query_audio_state_cancellable_with_program(program, shutdown).await? {
                Some(state) => Ok(ApplyAudioOutcome::Updated(state)),
                None => Ok(ApplyAudioOutcome::Cancelled),
            }
        }
        ServiceCommand::SetDefaultSink(sink) => {
            let trimmed = sink.trim();
            if trimmed.is_empty() || trimmed.starts_with('-') {
                return Err("invalid audio sink name".to_owned());
            }
            update_audio_target(program, &["set-default-sink", trimmed], shutdown, |state| {
                state.sinks.iter().any(|sink| sink.name == trimmed)
            })
            .await
        }
        ServiceCommand::SetStreamVolume { index, percent } => {
            let volume = format!("{}%", percent.min(max_volume_percent));
            update_audio_target(
                program,
                &["set-sink-input-volume", &index.to_string(), &volume],
                shutdown,
                |state| state.streams.iter().any(|stream| stream.index == index),
            )
            .await
        }
        ServiceCommand::ToggleStreamMute(index) => {
            update_audio_target(
                program,
                &["set-sink-input-mute", &index.to_string(), "toggle"],
                shutdown,
                |state| state.streams.iter().any(|stream| stream.index == index),
            )
            .await
        }
        _ => Ok(ApplyAudioOutcome::NotAudio),
    }
}

// A stream or output may disappear between a user gesture and pactl's reply.
async fn update_audio_target(
    program: &str,
    args: &[&str],
    mut shutdown: Option<&mut watch::Receiver<bool>>,
    still_present: impl FnOnce(&AudioState) -> bool,
) -> Result<ApplyAudioOutcome, String> {
    let result = run_pactl_cancellable_with_program(program, args, shutdown.as_deref_mut()).await;
    if matches!(result, Ok(None)) {
        return Ok(ApplyAudioOutcome::Cancelled);
    }
    let Some(state) = query_audio_state_cancellable_with_program(program, shutdown).await? else {
        return Ok(ApplyAudioOutcome::Cancelled);
    };
    if let Err(err) = result
        && still_present(&state)
    {
        return Err(err);
    }
    Ok(ApplyAudioOutcome::Updated(state))
}

async fn query_audio_state_cancellable_with_program(
    program: &str,
    mut shutdown: Option<&mut watch::Receiver<bool>>,
) -> Result<Option<AudioState>, String> {
    let Some(sinks_json) = run_pactl_cancellable_with_program(
        program,
        &["--format=json", "list", "sinks"],
        shutdown.as_deref_mut(),
    )
    .await?
    else {
        return Ok(None);
    };

    let Some(default_sink) =
        run_pactl_cancellable_with_program(program, &["get-default-sink"], shutdown.as_deref_mut())
            .await?
    else {
        return Ok(None);
    };

    let mut state = parse_pactl_sinks_json(&sinks_json, &default_sink)?;

    // Hosts without a microphone may fail `get-source-mute @DEFAULT_SOURCE@`; degrade cleanly.
    match run_pactl_cancellable_with_program(
        program,
        &["get-source-mute", "@DEFAULT_SOURCE@"],
        shutdown.as_deref_mut(),
    )
    .await
    {
        Ok(None) => return Ok(None),
        Ok(Some(mute_out)) => {
            if let Some(mic_muted) = parse_pactl_mute_output(&mute_out) {
                state.mic_muted = mic_muted;
            }
        }
        Err(err) => {
            tracing::debug!(error = %err, "default audio source mute unavailable");
        }
    }

    // Per-app playback streams are optional; degrade cleanly if `list sink-inputs` is unsupported.
    match run_pactl_cancellable_with_program(
        program,
        &["--format=json", "list", "sink-inputs"],
        shutdown,
    )
    .await
    {
        Ok(None) => return Ok(None),
        Ok(Some(streams_json)) => match parse_pactl_sink_inputs_json(&streams_json) {
            Ok(streams) => state.streams = streams,
            Err(err) => {
                tracing::debug!(error = %err, "failed parsing pactl sink-inputs JSON");
            }
        },
        Err(err) => {
            tracing::debug!(error = %err, "audio playback streams unavailable");
        }
    }

    Ok(Some(state))
}

async fn run_pactl_cancellable_with_program(
    program: &str,
    args: &[&str],
    mut shutdown: Option<&mut watch::Receiver<bool>>,
) -> Result<Option<String>, String> {
    if let Some(rx) = shutdown.as_deref_mut()
        && *rx.borrow_and_update()
    {
        return Ok(None);
    }

    let mut child = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| format!("failed to spawn `{program} {}`: {err}", args.join(" ")))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let wait_outcome = {
        let collect_fut = async {
            let (out_bytes, err_bytes) = tokio::join!(read_pipe(stdout), read_pipe(stderr));
            let status = child.wait().await;
            (status, out_bytes, err_bytes)
        };
        match shutdown {
            Some(rx) => {
                run_cancellable(rx, tokio::time::timeout(PACTL_CMD_TIMEOUT, collect_fut)).await
            }
            None => Some(tokio::time::timeout(PACTL_CMD_TIMEOUT, collect_fut).await),
        }
    };

    match wait_outcome {
        None => {
            reap_child(&mut child).await;
            Ok(None)
        }
        Some(Err(_)) => {
            reap_child(&mut child).await;
            Err(format!("`{program} {}` timed out", args.join(" ")))
        }
        Some(Ok((status_res, out_bytes, err_bytes))) => {
            let status = status_res.map_err(|err| {
                format!("failed waiting on `{program} {}`: {err}", args.join(" "))
            })?;
            if !status.success() {
                let err_text = String::from_utf8_lossy(&err_bytes).trim().to_owned();
                return Err(format!(
                    "`{program} {}` failed ({status}): {err_text}",
                    args.join(" ")
                ));
            }
            Ok(Some(String::from_utf8_lossy(&out_bytes).into_owned()))
        }
    }
}

async fn read_pipe<R>(pipe: Option<R>) -> Vec<u8>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buf = Vec::new();
    if let Some(mut reader) = pipe {
        let _ = reader.read_to_end(&mut buf).await;
    }
    buf
}
