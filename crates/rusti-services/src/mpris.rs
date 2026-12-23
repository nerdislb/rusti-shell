//! MPRIS2 media player discovery, metadata extraction, and playback control over session D-Bus.

use std::collections::HashMap;
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::JoinSet;
use zbus::OwnedVariant;
use zbus::fdo::{DBusProxy, PropertiesProxy};
use zbus::names::InterfaceName;
use zbus::proxy::CacheProperties;

use crate::{
    DBUS_CALL_TIMEOUT, DBUS_METHOD_TIMEOUT, MediaState, PlaybackStatus, ServiceCommand,
    ServiceEvent, drop_stream_bounded, next_stream_item, run_cancellable, run_cancellable_timeout,
    send_cancellable, variant_bool, variant_str,
};

const MPRIS_BUS_PREFIX: &str = "org.mpris.MediaPlayer2.";
const MPRIS_BUS_NAMESPACE: &str = "org.mpris.MediaPlayer2";
const MPRIS_OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";
const MPRIS_PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
const SIGNAL_DEBOUNCE: Duration = Duration::from_millis(50);

#[zbus::proxy(
    interface = "org.mpris.MediaPlayer2.Player",
    default_path = "/org/mpris/MediaPlayer2"
)]
trait MprisPlayer {
    #[zbus(name = "Play")]
    fn play(&self) -> zbus::Result<()>;

    #[zbus(name = "PlayPause")]
    fn play_pause(&self) -> zbus::Result<()>;

    #[zbus(name = "Next")]
    fn next(&self) -> zbus::Result<()>;

    #[zbus(name = "Previous")]
    fn previous(&self) -> zbus::Result<()>;
}

fn sanitize_media_text(raw: &str, max_chars: usize) -> String {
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

    out
}

/// Extracts a [`MediaState`] snapshot from an MPRIS player name, `PlaybackStatus` string,
/// and `Metadata` (`a{sv}`) dictionary.
///
/// Joins `xesam:artist` (`Vec<String>`) entries with `", "`, falling back cleanly to
/// `xesam:albumArtist` or `""` when artist metadata is absent or malformed.
#[must_use]
pub fn extract_mpris_media(
    player_name: &str,
    playback_status: &str,
    metadata: &HashMap<String, OwnedVariant>,
) -> MediaState {
    let status = parse_playback_status(playback_status);
    let title = variant_str(metadata, "xesam:title")
        .map(|s| sanitize_media_text(s, 128))
        .unwrap_or_default();
    let artist = extract_artist_list(metadata, "xesam:artist")
        .or_else(|| extract_artist_list(metadata, "xesam:albumArtist"))
        .map(|s| sanitize_media_text(&s, 128))
        .unwrap_or_default();

    MediaState {
        art_url: variant_str(metadata, "mpris:artUrl")
            .filter(|s| {
                s.len() <= 4096
                    && s.starts_with("file:///")
                    && !s.contains(['?', '#'])
                    && !s.chars().any(char::is_control)
            })
            .map(|s| crate::ArtUrl(s.to_owned())),
        player_name: player_name.to_owned(),
        title,
        artist,
        status,
        can_control: true,
        can_play_pause: true,
        can_go_next: true,
        can_go_previous: true,
    }
}

/// Applies MPRIS2 capability booleans from `GetAll(org.mpris.MediaPlayer2.Player)` onto `media`.
///
/// Missing capability properties fail closed (`false`) so unsupported actions are disabled
/// rather than blindly offered.
pub fn apply_mpris_capabilities(media: &mut MediaState, props: &HashMap<String, OwnedVariant>) {
    let can_control = variant_bool(props, "CanControl").unwrap_or(false);
    let can_play = variant_bool(props, "CanPlay").unwrap_or(false);
    let can_pause = variant_bool(props, "CanPause").unwrap_or(false);
    media.can_control = can_control;
    media.can_play_pause = can_control
        && match media.status {
            PlaybackStatus::Playing => can_pause,
            PlaybackStatus::Paused | PlaybackStatus::Stopped => can_play,
        };
    media.can_go_next = can_control && variant_bool(props, "CanGoNext").unwrap_or(false);
    media.can_go_previous = can_control && variant_bool(props, "CanGoPrevious").unwrap_or(false);
}

fn parse_playback_status(raw: &str) -> PlaybackStatus {
    match raw.trim() {
        s if s.eq_ignore_ascii_case("Playing") => PlaybackStatus::Playing,
        s if s.eq_ignore_ascii_case("Paused") => PlaybackStatus::Paused,
        _ => PlaybackStatus::Stopped,
    }
}

fn extract_artist_list(metadata: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    let val = metadata.get(key)?;
    if let Ok(arr) = <&zbus::Array<'_>>::try_from(val) {
        let parts: Vec<&str> = arr
            .inner()
            .iter()
            .filter_map(|elem| <&str>::try_from(elem).ok())
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect();
        if !parts.is_empty() {
            return Some(parts.join(", "));
        }
        return None;
    }
    if let Ok(single) = <&str>::try_from(val) {
        let trimmed = single.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

/// Discovers `org.mpris.MediaPlayer2.*` players on `session_conn` and publishes the
/// preferred active player via [`ServiceEvent::Media`].
///
/// Prefers a `Playing` player over `Paused`, then `Stopped`, and emits `None` cleanly
/// when no players exist.
pub async fn run_mpris_watcher(
    session_conn: zbus::Connection,
    tx: async_channel::Sender<ServiceEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    if *shutdown.borrow_and_update() || tx.is_closed() {
        return;
    }

    let mut last_emitted: Option<Option<MediaState>> = None;

    let owner_rule = match zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .arg0ns(MPRIS_BUS_NAMESPACE)
        .build()
    {
        Ok(rule) => rule,
        Err(err) => {
            tracing::warn!(error = %err, "failed to construct MPRIS NameOwnerChanged match rule");
            let _ = emit_if_changed(&tx, &mut last_emitted, None, &mut shutdown).await;
            return;
        }
    };

    let Some(Ok(mut owner_stream)) = run_cancellable(
        &mut shutdown,
        zbus::MessageStream::for_match_rule(owner_rule, &session_conn, None),
    )
    .await
    .map(|res| {
        res.inspect_err(|err| {
            tracing::warn!(error = %err, "failed to watch MPRIS bus ownership");
        })
    }) else {
        return;
    };

    let props_rule = match zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .path(MPRIS_OBJECT_PATH)
        .interface("org.freedesktop.DBus.Properties")
        .member("PropertiesChanged")
        .add_arg(MPRIS_PLAYER_INTERFACE)
        .build()
    {
        Ok(rule) => rule,
        Err(err) => {
            tracing::warn!(error = %err, "failed to construct MPRIS PropertiesChanged match rule");
            drop_stream_bounded(owner_stream).await;
            return;
        }
    };

    let Some(Ok(mut props_stream)) = run_cancellable(
        &mut shutdown,
        zbus::MessageStream::for_match_rule(props_rule, &session_conn, None),
    )
    .await
    .map(|res| {
        res.inspect_err(|err| {
            tracing::warn!(error = %err, "failed to subscribe to MPRIS PropertiesChanged");
        })
    }) else {
        drop_stream_bounded(owner_stream).await;
        return;
    };

    let Some(initial) = fetch_preferred_player(&session_conn, &mut shutdown).await else {
        drop_stream_bounded(props_stream).await;
        drop_stream_bounded(owner_stream).await;
        return;
    };

    if !emit_if_changed(&tx, &mut last_emitted, initial, &mut shutdown).await {
        drop_stream_bounded(props_stream).await;
        drop_stream_bounded(owner_stream).await;
        return;
    }

    let mut pending = false;
    let coalesce_timer = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(coalesce_timer);

    loop {
        if *shutdown.borrow_and_update() || tx.is_closed() {
            break;
        }

        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            () = &mut coalesce_timer, if pending => {
                pending = false;
                let Some(next) = fetch_preferred_player(&session_conn, &mut shutdown).await else {
                    break;
                };
                if !emit_if_changed(&tx, &mut last_emitted, next, &mut shutdown).await {
                    break;
                }
            }
            maybe_owner = next_stream_item(&mut owner_stream) => {
                let Some(Ok(_msg)) = maybe_owner else {
                    break;
                };
                pending = false;
                let Some(next) = fetch_preferred_player(&session_conn, &mut shutdown).await else {
                    break;
                };
                if !emit_if_changed(&tx, &mut last_emitted, next, &mut shutdown).await {
                    break;
                }
            }
            maybe_prop = next_stream_item(&mut props_stream) => {
                let Some(Ok(msg)) = maybe_prop else {
                    break;
                };
                if is_relevant_mpris_property_change(&msg) && !pending {
                    pending = true;
                    coalesce_timer
                        .as_mut()
                        .reset(tokio::time::Instant::now() + SIGNAL_DEBOUNCE);
                }
            }
        }
    }

    drop_stream_bounded(props_stream).await;
    drop_stream_bounded(owner_stream).await;
}

fn is_relevant_mpris_property_change(msg: &zbus::Message) -> bool {
    let Ok((iface, changed, invalidated)) =
        msg.body()
            .deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
    else {
        return true;
    };
    if iface != MPRIS_PLAYER_INTERFACE {
        return false;
    }
    const RELEVANT_KEYS: &[&str] = &[
        "PlaybackStatus",
        "Metadata",
        "CanControl",
        "CanPlay",
        "CanPause",
        "CanGoNext",
        "CanGoPrevious",
    ];
    RELEVANT_KEYS
        .iter()
        .any(|k| changed.contains_key(*k) || invalidated.iter().any(|inv| inv == k))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MprisAction {
    PlayPause,
    Next,
    Previous,
}

/// Dispatches an MPRIS playback command (`MediaPlayPause`, `MediaNext`, `MediaPrevious`)
/// to `player_name` on `session_conn` after resolving its unique owner and checking its
/// live capabilities.
pub async fn send_mpris_command(
    session_conn: &zbus::Connection,
    player_name: &str,
    cmd: ServiceCommand,
) -> Result<(), String> {
    let action = match cmd {
        ServiceCommand::MediaPlayPause => MprisAction::PlayPause,
        ServiceCommand::MediaNext => MprisAction::Next,
        ServiceCommand::MediaPrevious => MprisAction::Previous,
        other => return Err(format!("unsupported MPRIS command: {other:?}")),
    };

    let trimmed = player_name.trim();
    if trimmed.is_empty() {
        return Err("MPRIS player name is empty".to_owned());
    }
    let bus_name = if trimmed.starts_with(MPRIS_BUS_PREFIX) {
        trimmed.to_owned()
    } else {
        format!("{MPRIS_BUS_PREFIX}{trimmed}")
    };

    let Some(owner) = resolve_bus_owner_once(session_conn, &bus_name).await else {
        return Err(format!("MPRIS player `{bus_name}` is unavailable"));
    };
    let Some(live_state) =
        fetch_player_state_for_owner(session_conn.clone(), bus_name.clone(), owner.clone()).await
    else {
        return Err(format!("MPRIS player `{bus_name}` is unavailable"));
    };
    let supported = match action {
        MprisAction::PlayPause => live_state.supports_command(&ServiceCommand::MediaPlayPause),
        MprisAction::Next => live_state.supports_command(&ServiceCommand::MediaNext),
        MprisAction::Previous => live_state.supports_command(&ServiceCommand::MediaPrevious),
    };
    if !supported {
        return Err(format!(
            "MPRIS player `{bus_name}` does not support `{action:?}`"
        ));
    }

    let proxy = MprisPlayerProxy::builder(session_conn)
        .destination(owner.as_str())
        .path(MPRIS_OBJECT_PATH)
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .map_err(|err| format!("failed to build MPRIS proxy for `{bus_name}`: {err}"))?;

    match action {
        // PlayPause requires CanPause even when resuming a playable stream.
        MprisAction::PlayPause if live_state.status != PlaybackStatus::Playing => {
            tokio::time::timeout(DBUS_METHOD_TIMEOUT, proxy.play())
                .await
                .map_err(|_| format!("MPRIS Play timed out for `{bus_name}`"))?
                .map_err(|err| format!("MPRIS Play failed for `{bus_name}`: {err}"))
        }
        MprisAction::PlayPause => tokio::time::timeout(DBUS_METHOD_TIMEOUT, proxy.play_pause())
            .await
            .map_err(|_| format!("MPRIS PlayPause timed out for `{bus_name}`"))?
            .map_err(|err| format!("MPRIS PlayPause failed for `{bus_name}`: {err}")),
        MprisAction::Next => tokio::time::timeout(DBUS_METHOD_TIMEOUT, proxy.next())
            .await
            .map_err(|_| format!("MPRIS Next timed out for `{bus_name}`"))?
            .map_err(|err| format!("MPRIS Next failed for `{bus_name}`: {err}")),
        MprisAction::Previous => tokio::time::timeout(DBUS_METHOD_TIMEOUT, proxy.previous())
            .await
            .map_err(|_| format!("MPRIS Previous timed out for `{bus_name}`"))?
            .map_err(|err| format!("MPRIS Previous failed for `{bus_name}`: {err}")),
    }
}

async fn emit_if_changed(
    tx: &async_channel::Sender<ServiceEvent>,
    last_emitted: &mut Option<Option<MediaState>>,
    next: Option<MediaState>,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    if last_emitted.as_ref() == Some(&next) {
        return true;
    }
    *last_emitted = Some(next.clone());
    send_cancellable(tx, ServiceEvent::Media(next), shutdown).await
}

async fn fetch_preferred_player(
    conn: &zbus::Connection,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<Option<MediaState>> {
    let dbus =
        match run_cancellable_timeout(shutdown, DBUS_CALL_TIMEOUT, DBusProxy::new(conn)).await? {
            Ok(Ok(proxy)) => proxy,
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "failed to create DBus proxy for MPRIS discovery");
                return Some(None);
            }
            Err(_) => {
                tracing::debug!("timed out creating DBus proxy for MPRIS discovery");
                return Some(None);
            }
        };

    let names =
        match run_cancellable_timeout(shutdown, DBUS_CALL_TIMEOUT, dbus.list_names()).await? {
            Ok(Ok(names)) => names,
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "failed to list session bus names for MPRIS");
                return Some(None);
            }
            Err(_) => {
                tracing::debug!("timed out listing session bus names for MPRIS");
                return Some(None);
            }
        };

    let mut player_names: Vec<String> = names
        .into_iter()
        .map(|name| name.as_str().to_owned())
        .filter(|name| name.starts_with(MPRIS_BUS_PREFIX))
        .collect();
    player_names.sort();

    if player_names.is_empty() {
        return Some(None);
    }

    // Query all players concurrently with a bounded per-player timeout so a single hung
    // player never blocks healthy players or stalls the shared D-Bus connection.
    let mut queries = JoinSet::new();
    for bus_name in player_names {
        let conn = conn.clone();
        queries.spawn(async move { fetch_player_state_bounded(conn, bus_name).await });
    }

    let snapshots = run_cancellable(shutdown, async {
        let mut collected = Vec::new();
        while let Some(res) = queries.join_next().await {
            if let Ok(Some(state)) = res {
                collected.push(state);
            }
        }
        collected
    })
    .await?;

    Some(select_best_player(snapshots))
}

async fn resolve_bus_owner_once(conn: &zbus::Connection, bus_name: &str) -> Option<String> {
    let dbus = tokio::time::timeout(DBUS_CALL_TIMEOUT, DBusProxy::new(conn))
        .await
        .ok()?
        .ok()?;
    let name = zbus::names::BusName::try_from(bus_name).ok()?;
    tokio::time::timeout(DBUS_CALL_TIMEOUT, dbus.get_name_owner(name))
        .await
        .ok()?
        .ok()
        .map(|owner| owner.as_str().to_owned())
}

async fn fetch_player_state_bounded(
    conn: zbus::Connection,
    bus_name: String,
) -> Option<MediaState> {
    let owner = resolve_bus_owner_once(&conn, &bus_name).await?;
    fetch_player_state_for_owner(conn, bus_name, owner).await
}

async fn fetch_player_state_for_owner(
    conn: zbus::Connection,
    bus_name: String,
    owner: String,
) -> Option<MediaState> {
    let query = async {
        let proxy = PropertiesProxy::builder(&conn)
            .destination(owner.as_str())
            .path(MPRIS_OBJECT_PATH)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(|err| err.to_string())?;
        let iface =
            InterfaceName::try_from(MPRIS_PLAYER_INTERFACE).map_err(|err| err.to_string())?;
        proxy.get_all(iface).await.map_err(|err| err.to_string())
    };

    let props = match tokio::time::timeout(DBUS_CALL_TIMEOUT, query).await {
        Ok(Ok(props)) => props,
        Ok(Err(err)) => {
            tracing::debug!(player = %bus_name, error = %err, "MPRIS player properties unavailable");
            return None;
        }
        Err(_) => {
            tracing::debug!(player = %bus_name, "MPRIS GetAll timed out; skipping unresponsive player");
            return None;
        }
    };

    let playback_status = variant_str(&props, "PlaybackStatus").unwrap_or("Stopped");
    let metadata = props
        .get("Metadata")
        .and_then(|val| HashMap::<String, OwnedVariant>::try_from(val.clone()).ok())
        .unwrap_or_default();

    let mut media = extract_mpris_media(&bus_name, playback_status, &metadata);
    apply_mpris_capabilities(&mut media, &props);

    Some(media)
}

fn select_best_player(mut players: Vec<MediaState>) -> Option<MediaState> {
    if players.is_empty() {
        return None;
    }
    players.sort_by(|a, b| {
        let key_a = (
            playback_priority(a.status),
            a.title.is_empty(),
            a.player_name.as_str(),
        );
        let key_b = (
            playback_priority(b.status),
            b.title.is_empty(),
            b.player_name.as_str(),
        );
        key_a.cmp(&key_b)
    });
    Some(players.remove(0))
}

#[test]
fn cover_uri_is_bounded_local_and_redacted() {
    let extract = |url: &str| {
        let meta = HashMap::from([(
            "mpris:artUrl".into(),
            OwnedVariant::from(zbus::Str::from(url.to_owned())),
        )]);
        extract_mpris_media("player", "Playing", &meta)
    };
    let url = "file:///cache/media-art/private.png";
    let media = extract(url);
    assert_eq!(media.art_url.as_ref().map(crate::ArtUrl::as_str), Some(url));
    assert!(!format!("{media:?}").contains("private"));
    for bad in [
        "https://example.org/a",
        "file://host/a",
        "file:///a\nb",
        &format!("file:///{}", "a".repeat(4096)),
    ] {
        assert!(extract(bad).art_url.is_none());
    }
}

fn playback_priority(status: PlaybackStatus) -> u8 {
    match status {
        PlaybackStatus::Playing => 0,
        PlaybackStatus::Paused => 1,
        PlaybackStatus::Stopped => 2,
    }
}
