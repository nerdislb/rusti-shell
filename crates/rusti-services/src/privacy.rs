//! Observe the PipeWire graph, never the media. Keep only active endpoints and IDs.
use std::{collections::HashMap, process::Stdio, time::Duration};

use async_channel::Sender;
use serde::Deserialize;
use serde_json::Value;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Command,
    sync::watch,
};

use crate::{ServiceEvent, run_cancellable, sleep_cancellable};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrivacyState {
    /// False until the first complete graph and again on EOF or malformed input.
    pub known: bool,
    pub microphone: bool,
    pub camera: bool,
    /// Last confirmed sharing status. A lost graph is not proof of capture ending.
    pub screen: bool,
}

#[derive(Deserialize)]
struct Object {
    id: u32,
    #[serde(rename = "type")]
    kind: Option<String>,
    info: Option<Info>,
}

#[derive(Deserialize)]
struct Info {
    #[serde(default)]
    state: Value,
    #[serde(rename = "output-node-id")]
    output: Option<u32>,
    #[serde(default)]
    props: Value,
}

enum Endpoint {
    Microphone,
    Camera,
    Screen,
    Link(u32),
}

impl Object {
    fn endpoint(&self) -> Option<Endpoint> {
        let info = self.info.as_ref()?;
        match (self.kind.as_deref()?, info.state.as_str()?) {
            ("PipeWire:Interface:Link", "active") => return Some(Endpoint::Link(info.output?)),
            ("PipeWire:Interface:Node", "running") => {}
            _ => return None,
        }
        let prop = |name: &str| info.props[name].as_str().unwrap_or_default();
        let api = prop("device.api");
        let role = prop("media.role");
        let bluetooth_input =
            matches!(api, "bluez5" | "bluez") && !prop("api.bluez5.profile").starts_with("a2dp");
        match prop("media.class") {
            "Audio/Source"
                if matches!(api, "alsa" | "oss") || bluetooth_input || role == "Microphone" =>
            {
                Some(Endpoint::Microphone)
            }
            "Video/Source" | "Video/Source/Virtual"
                if matches!(role, "Screen" | "Screencast")
                    || matches!(
                        prop("node.name"),
                        "umbriel-screen-capture" | "xdg-desktop-portal-wlr"
                    ) =>
            {
                Some(Endpoint::Screen)
            }
            "Video/Source" if role == "Camera" || matches!(api, "v4l2" | "libcamera") => {
                Some(Endpoint::Camera)
            }
            _ => None,
        }
    }
}

#[derive(Default)]
struct Graph(HashMap<u32, Endpoint>);

impl Graph {
    fn update(&mut self, batch: &[u8]) -> Option<PrivacyState> {
        // pw-dump emits complete changed objects, even for a state-only change;
        // removals contain only an ID and null info. Publish once per batch.
        for item in serde_json::from_slice::<Vec<Object>>(batch).ok()? {
            if let Some(endpoint) = item.endpoint() {
                self.0.insert(item.id, endpoint);
                if self.0.len() > 8192 {
                    return None;
                }
            } else {
                self.0.remove(&item.id);
            }
        }
        let mut state = PrivacyState {
            known: true,
            ..Default::default()
        };
        for item in self.0.values() {
            let Endpoint::Link(output) = item else {
                continue;
            };
            match self.0.get(output) {
                Some(Endpoint::Microphone) => state.microphone = true,
                Some(Endpoint::Camera) => state.camera = true,
                Some(Endpoint::Screen) => state.screen = true,
                _ => {}
            }
        }
        Some(state)
    }
}

const MAX_BATCH: usize = 8 * 1024 * 1024;

async fn next_batch(
    reader: &mut (impl AsyncBufRead + Unpin),
    graph: &mut Graph,
) -> Option<PrivacyState> {
    // Only the top-level closing bracket is unindented in pw-dump -m -N.
    let mut batch = Vec::new();
    let mut limited = reader.take(MAX_BATCH as u64);
    loop {
        let start = batch.len();
        if limited.read_until(b'\n', &mut batch).await.ok()? == 0 {
            return None;
        }
        if matches!(&batch[start..], b"]\n" | b"[]\n" | b"[ ]\n") {
            return graph.update(&batch);
        }
    }
}

async fn consume(mut reader: impl AsyncBufRead + Unpin, tx: &Sender<ServiceEvent>) {
    let mut graph = Graph::default();
    let mut last = PrivacyState::default();
    while let Some(next) = next_batch(&mut reader, &mut graph).await {
        if next != last {
            if tx.send(ServiceEvent::Privacy(next)).await.is_err() {
                return;
            }
            last = next;
        }
    }
    if last != PrivacyState::default() {
        let _ = tx
            .send(ServiceEvent::Privacy(PrivacyState {
                screen: last.screen,
                ..PrivacyState::default()
            }))
            .await;
    }
}

pub(crate) async fn watch(tx: Sender<ServiceEvent>, mut shutdown: watch::Receiver<bool>) {
    let mut delay = Duration::from_secs(2);
    while !*shutdown.borrow() && !tx.is_closed() {
        let started = tokio::time::Instant::now();
        let result = Command::new("pw-dump")
            .args(["-m", "-N"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn();
        match result {
            Ok(mut child) => {
                if let Some(stdout) = child.stdout.take() {
                    run_cancellable(&mut shutdown, consume(BufReader::new(stdout), &tx)).await;
                }
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => {}
        }
        if started.elapsed() >= Duration::from_secs(60) {
            delay = Duration::from_secs(2);
        }
        if tx.is_closed() || !sleep_cancellable(delay, &mut shutdown).await {
            return;
        }
        delay = (delay * 2).min(Duration::from_secs(300));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn quiet() -> PrivacyState {
        PrivacyState {
            known: true,
            ..Default::default()
        }
    }

    fn node(id: u32, class: &str, api: &str, role: &str, state: &str) -> Value {
        json!({"id":id,"type":"PipeWire:Interface:Node","info":{"state":state,"props":{
            "device.api":api,"media.class":class,"media.role":role}}})
    }
    fn link(id: u32, source: u32, state: &str) -> Value {
        json!({"id":id,"type":"PipeWire:Interface:Link","info":{"output-node-id":source,"state":state}})
    }
    fn apply(g: &mut Graph, events: Value) -> PrivacyState {
        g.update(&serde_json::to_vec(&events).expect("serialize events"))
            .expect("valid graph")
    }

    #[test]
    fn requires_running_source_and_active_outgoing_link() {
        let mut g = Graph::default();
        let mic = node(1, "Audio/Source", "alsa", "", "running");
        assert_eq!(
            apply(
                &mut g,
                json!([mic, link(3, 1, "paused"), link(4, 2, "active")])
            ),
            quiet()
        );
        assert!(apply(&mut g, json!([link(3, 1, "active"), link(5, 1, "active")])).microphone);
        assert!(apply(&mut g, json!([{"id":3,"info":null}])).microphone);
        assert!(!apply(&mut g, json!([node(1, "Audio/Source", "alsa", "", "idle")])).microphone);
        assert!(apply(&mut g, json!([mic])).microphone);
        assert!(!apply(&mut g, json!([{"id":5,"info":null}])).microphone);
    }

    #[test]
    fn distinguishes_camera_and_screen_and_forgets_removed_ids() {
        let mut g = Graph::default();
        let camera = node(1, "Video/Source", "v4l2", "", "running");
        let screen = node(2, "Video/Source", "", "Screen", "running");
        assert_eq!(
            apply(
                &mut g,
                json!([link(3, 1, "active"), link(4, 2, "active"), screen, camera])
            ),
            PrivacyState {
                camera: true,
                screen: true,
                microphone: false,
                known: true
            }
        );
        assert_eq!(
            apply(
                &mut g,
                json!([{"id":1,"info":null},node(1,"Audio/Sink","alsa","","running")])
            ),
            PrivacyState {
                screen: true,
                ..quiet()
            }
        );
        assert_eq!(apply(&mut g, json!([link(4, 2, "paused")])), quiet());
    }

    #[test]
    fn ignores_playback_monitor_unknown_video_and_suspended_devices() {
        for n in [
            node(1, "Audio/Sink", "alsa", "", "running"),
            node(1, "Audio/Source/Virtual", "", "", "running"),
            node(1, "Stream/Output/Audio", "", "", "running"),
            node(1, "Video/Source", "", "", "running"),
            node(1, "Video/Source", "libcamera", "Camera", "suspended"),
        ] {
            assert_eq!(
                apply(&mut Graph::default(), json!([n, link(2, 1, "active")])),
                quiet()
            );
        }
    }

    #[test]
    fn distinguishes_bluetooth_headsets_from_music_sources() {
        let mut source = node(1, "Audio/Source", "bluez5", "", "running");
        for (profile, expected) in [
            ("a2dp-source", false),
            ("a2dp_sink", false),
            ("headset-head-unit", true),
            ("hfp_hf", true),
        ] {
            source["info"]["props"]["api.bluez5.profile"] = json!(profile);
            assert_eq!(
                apply(&mut Graph::default(), json!([source, link(2, 1, "active")])).microphone,
                expected
            );
        }
    }

    #[test]
    fn other_interfaces_cannot_hide_a_running_umbriel_capture() {
        let mut source = node(1, "Video/Source", "", "", "running");
        source["info"]["props"]["node.name"] = json!("umbriel-screen-capture");
        assert!(
            apply(
                &mut Graph::default(),
                json!([source,link(2,1,"active"),{"id":9,"type":"other","info":{"state":1}}])
            )
            .screen
        );
    }

    #[tokio::test]
    async fn rejects_invalid_and_oversized_batches() {
        let mut graph = Graph::default();
        assert!(graph.update(b"[broken]").is_none());
        let links: Vec<_> = (0..=8192).map(|i| link(i, 9999, "active")).collect();
        assert!(
            graph
                .update(&serde_json::to_vec(&links).expect("serialize links"))
                .is_none()
        );
        let full = vec![b' '; MAX_BATCH + 1];
        let mut bytes = full.as_slice();
        assert!(
            next_batch(&mut bytes, &mut Graph::default())
                .await
                .is_none()
        );
        assert_eq!(bytes.len(), 1);
    }

    #[tokio::test]
    async fn sharing_survives_eof_or_broken_input_until_a_complete_graph() {
        let graph = serde_json::to_string_pretty(&json!([
            node(1, "Video/Source", "", "Screen", "running"),
            link(2, 1, "active")
        ]))
        .expect("serialize active share");
        for tail in ["", "[broken\n]\n"] {
            let (tx, rx) = async_channel::unbounded();
            consume(format!("{graph}\n{tail}").as_bytes(), &tx).await;
            assert!(matches!(rx.try_recv(),Ok(ServiceEvent::Privacy(p)) if p.known && p.screen));
            assert!(matches!(rx.try_recv(),Ok(ServiceEvent::Privacy(p)) if !p.known && p.screen));
            consume(b"[bad\n]\n".as_slice(), &tx).await;
            assert!(rx.is_empty());
            consume(b"[]\n".as_slice(), &tx).await;
            assert!(matches!(rx.try_recv(),Ok(ServiceEvent::Privacy(p)) if p == quiet()));
            assert!(
                matches!(rx.try_recv(),Ok(ServiceEvent::Privacy(p)) if p == PrivacyState::default())
            );
        }
    }

    #[tokio::test]
    async fn framed_batches_ignore_nested_arrays_and_clear_on_eof() {
        let (tx, rx) = async_channel::bounded(4);
        let data = [
            json!([node(1,"Audio/Source","bluez5","","running"),{"id":9,"metadata":[1,2]}]),
            json!([link(2, 1, "active")]),
            json!([link(2, 1, "active")]),
        ]
        .into_iter()
        .map(|v| serde_json::to_string_pretty(&v).expect("serialize batch") + "\n")
        .collect::<String>();
        consume(data.as_bytes(), &tx).await;
        assert!(matches!(rx.try_recv(),Ok(ServiceEvent::Privacy(p)) if p==quiet()));
        assert!(matches!(rx.try_recv(),Ok(ServiceEvent::Privacy(p)) if p.microphone && p.known));
        assert!(matches!(rx.try_recv(),Ok(ServiceEvent::Privacy(p)) if p==PrivacyState::default()));
        assert!(rx.is_empty());
    }
}
