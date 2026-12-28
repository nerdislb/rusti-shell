//! One producer per configured ID, shared by every display.
use async_channel::{Receiver, Sender};
use rusti_core::{
    Config, ModuleId,
    widget::{MAX_WIDGET_BYTES, WidgetConfig, WidgetData, WidgetPanel, WidgetPanelState},
};
use std::{
    collections::{HashMap, HashSet},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Command,
    runtime::Handle,
    task::JoinHandle,
    time::{sleep, timeout},
};

pub(crate) struct Update {
    pub id: String,
    generation: u64,
    data: WidgetData,
}

struct Slot {
    config: WidgetConfig,
    generation: u64,
    last: Option<WidgetData>,
    received_at: Option<i64>,
    producer: Option<JoinHandle<()>>,
    action: Option<JoinHandle<()>>,
}

impl Slot {
    fn accept(&mut self, id: &str, data: WidgetData) -> bool {
        // Even identical reports are heartbeats. Keep this on the producer
        // slot so rebuilding a bar cannot make a silent stream appear fresh.
        if id == "ai-usage" && self.config.stream {
            self.received_at = Some(chrono::Utc::now().timestamp());
        }
        let data = self.display_data(id, data);
        if self.last.as_ref() == Some(&data) {
            return false;
        }
        self.last = Some(data);
        true
    }

    // The existing helper has no panel for zero or failed checks. Give those
    // two states a local retry affordance, without extending the IPC protocol.
    fn display_data(&self, id: &str, mut data: WidgetData) -> WidgetData {
        // This marker belongs to the local refresh lifecycle. A producer or
        // IPC push must not be able to latch the controls in a busy state.
        if id == "updates" && self.config.stream && data.class == "checking" {
            data.class.clear();
        }
        if id == "updates"
            && self.config.stream
            && self.config.on_click.is_empty()
            && data.panel.is_none()
        {
            let subtitle = match (data.class.as_str(), data.text.as_str()) {
                ("ready", "0") => "No repository updates available",
                ("unavailable", "?") => "Check failed. Refresh to try again.",
                _ => return data,
            };
            data.panel = Some(Box::new(WidgetPanel {
                title: "System updates".into(),
                subtitle: subtitle.into(),
                warning: String::new(),
                state: WidgetPanelState::Ready,
                sections: Vec::new(),
            }));
        }
        data
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        for task in [&self.producer, &self.action].into_iter().flatten() {
            task.abort();
        }
    }
}

pub(crate) struct Hub {
    runtime: Handle,
    slots: HashMap<String, Slot>,
    generation: u64,
    tx: Sender<Update>,
}

#[derive(Debug, Clone, Copy)]
pub enum Action {
    Click,
    ScrollUp,
    ScrollDown,
}

pub(crate) fn placed_ids(config: &Config) -> HashSet<String> {
    let bar = &config.bar;
    [&bar.start, &bar.center, &bar.end]
        .into_iter()
        .flat_map(|section| crate::bar::resolve_section_modules(section, &bar.groups))
        .filter_map(|m| match m {
            ModuleId::Widget(id) if config.widget_visibility.get(&id) != Some(&false) => Some(id),
            _ => None,
        })
        .collect()
}

impl Hub {
    pub fn new(runtime: Handle, config: &Config) -> (Self, Receiver<Update>) {
        let (tx, rx) = async_channel::bounded(32);
        let mut hub = Self {
            runtime,
            tx,
            slots: HashMap::new(),
            generation: 0,
        };
        hub.sync(config);
        (hub, rx)
    }

    pub fn sync(&mut self, config: &Config) {
        let placed = placed_ids(config);
        self.slots
            .retain(|id, slot| placed.contains(id) && config.widgets.get(id) == Some(&slot.config));
        for id in placed {
            let Some(cfg) = config.widgets.get(&id) else {
                continue;
            };
            if self.slots.contains_key(&id) {
                continue;
            }
            self.generation = self.generation.wrapping_add(1);
            let generation = self.generation;
            let producer = (!cfg.command.is_empty()).then(|| {
                self.runtime.spawn(produce(
                    id.clone(),
                    generation,
                    cfg.clone(),
                    self.tx.clone(),
                ))
            });
            self.slots.insert(
                id,
                Slot {
                    config: cfg.clone(),
                    generation,
                    last: None,
                    received_at: None,
                    producer,
                    action: None,
                },
            );
        }
    }

    pub fn recheck_updates(&mut self) -> Option<u64> {
        let slot = self.slots.get_mut("updates")?;
        let data = slot.last.as_mut()?;
        if !slot.config.stream || !slot.config.on_click.is_empty() || data.class == "checking" {
            return None;
        }
        // Preserve the last reading across the restart. The transient class
        // makes even a byte-identical result finish this particular refresh.
        data.class = "checking".into();
        data.tooltip = "Checking for updates…".into();
        if let Some(task) = slot.producer.take() {
            task.abort();
        }
        self.generation = self.generation.wrapping_add(1);
        slot.generation = self.generation;
        slot.producer = Some(self.runtime.spawn(produce(
            "updates".into(),
            slot.generation,
            slot.config.clone(),
            self.tx.clone(),
        )));
        Some(slot.generation)
    }

    pub fn expire_refresh(&mut self, generation: u64) -> bool {
        let Some(slot) = self.slots.get_mut("updates") else {
            return false;
        };
        if slot.generation != generation
            || !slot.last.as_ref().is_some_and(|d| d.class == "checking")
        {
            return false;
        }
        let Ok(data) = WidgetData::parse(
            r#"{"class":"unavailable","text":"?","tooltip":"Update check timed out"}"#,
        ) else {
            return false;
        };
        slot.last = Some(slot.display_data("updates", data));
        true
    }

    pub fn clear(&mut self) {
        self.slots.clear();
        self.tx.close();
    }

    pub fn get(&self, id: &str) -> Option<&WidgetData> {
        self.slots.get(id)?.last.as_ref()
    }

    pub fn has_click_command(&self, id: &str) -> bool {
        self.slots
            .get(id)
            .is_some_and(|slot| !slot.config.on_click.is_empty())
    }

    pub fn set(&mut self, id: &str, data: WidgetData) -> Result<(), &'static str> {
        let slot = self.slots.get_mut(id).ok_or("unknown or unplaced widget")?;
        data.validate()?;
        if id == "updates"
            && slot.config.stream
            && slot.last.as_ref().is_some_and(|d| d.class == "checking")
            && data.visible
        {
            return Err("update check in progress");
        }
        slot.accept(id, data);
        Ok(())
    }

    pub fn receive(&mut self, update: Update) -> bool {
        let Some(slot) = self.slots.get_mut(&update.id) else {
            return false;
        };
        if slot.generation != update.generation {
            return false;
        }
        slot.accept(&update.id, update.data)
    }

    /// The helper polls every five minutes. Allow two polls plus a minute
    /// for the provider timeouts. Wall time includes laptop suspend.
    pub fn expire_ai_usage(&mut self, now: i64) -> bool {
        let Some(slot) = self.slots.get_mut("ai-usage") else {
            return false;
        };
        let (Some(received), Some(data)) = (slot.received_at, slot.last.as_mut()) else {
            return false;
        };
        if (0..660).contains(&now.saturating_sub(received)) {
            return false;
        }
        slot.received_at = None;
        data.class = "stale".into();
        data.text = "AI?".into();
        data.tooltip = "AI limits · Awaiting update".into();
        data.percent = None;
        data.icon.clear();
        if let Some(panel) = &mut data.panel {
            panel.state = WidgetPanelState::Stale;
            panel.warning.clear();
            panel.subtitle = "Awaiting update".into();
            for section in &mut panel.sections {
                if section.state == WidgetPanelState::Unavailable {
                    continue;
                }
                section.state = WidgetPanelState::Stale;
                section.summary.clear();
                for meter in &mut section.meters {
                    meter.state = WidgetPanelState::Stale;
                    meter.percent = None;
                    meter.reset_at = None;
                    meter.detail.clear();
                }
            }
        }
        true
    }

    pub fn activate(&mut self, id: &str, action: Action) {
        let Some(slot) = self.slots.get_mut(id) else {
            return;
        };
        if slot.action.as_ref().is_some_and(|job| !job.is_finished())
            || !slot.last.as_ref().is_some_and(|d| d.visible)
        {
            return;
        }
        let argv = match action {
            Action::Click => &slot.config.on_click,
            Action::ScrollUp => &slot.config.on_scroll_up,
            Action::ScrollDown => &slot.config.on_scroll_down,
        };
        if argv.is_empty() {
            return;
        }
        let mut cmd = command(argv);
        slot.action = Some(self.runtime.spawn(async move {
            let result = timeout(Duration::from_secs(30), cmd.stdout(Stdio::null()).status()).await;
            if !matches!(result, Ok(Ok(status)) if status.success()) {
                tracing::warn!("widget action failed or timed out");
            }
        }));
    }
}

fn command(argv: &[String]) -> Command {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        // Older widget parsers reject unknown fields, including reset_at.
        .env("RUSTI_WIDGET_RESET_AT", "1")
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());
    cmd
}

async fn periodic(argv: &[String]) -> Option<WidgetData> {
    let mut child = command(argv).spawn().ok()?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()?
        .take(MAX_WIDGET_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if bytes.len() > MAX_WIDGET_BYTES || !child.wait().await.ok()?.success() {
        return None;
    }
    WidgetData::parse(std::str::from_utf8(&bytes).ok()?).ok()
}

async fn stream(argv: &[String], id: &str, generation: u64, tx: &Sender<Update>) -> Option<()> {
    let mut child = command(argv).spawn().ok()?;
    let mut reader = BufReader::new(child.stdout.take()?);
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        let len = (&mut reader)
            .take(MAX_WIDGET_BYTES as u64 + 2)
            .read_until(b'\n', &mut bytes)
            .await
            .ok()?;
        if len == 0 {
            break;
        }
        if len > MAX_WIDGET_BYTES + 1 {
            return None;
        }
        let line = std::str::from_utf8(&bytes).ok()?.trim_end_matches('\n');
        if let Ok(data) = WidgetData::parse(line) {
            tx.send(Update {
                id: id.to_owned(),
                generation,
                data,
            })
            .await
            .ok()?;
        }
        // Bound work for both the GTK loop and malformed, fast producers.
        sleep(Duration::from_millis(50)).await;
    }
    child.wait().await.ok()?.success().then_some(())
}

fn stream_delay(previous: Duration, uptime: Duration) -> Duration {
    if uptime >= Duration::from_secs(60) {
        Duration::from_secs(5)
    } else {
        (previous * 2).clamp(Duration::from_secs(5), Duration::from_secs(300))
    }
}

async fn produce(id: String, generation: u64, cfg: WidgetConfig, tx: Sender<Update>) {
    let mut delay = Duration::ZERO;
    while !tx.is_closed() {
        if cfg.stream {
            let started = tokio::time::Instant::now();
            let result = stream(&cfg.command, &id, generation, &tx).await;
            // A stream is expected to stay alive, even if it exits with status 0.
            delay = stream_delay(delay, started.elapsed());
            if result.is_none() {
                tracing::warn!(widget = %id, retry_seconds = delay.as_secs(), "widget stream failed");
            }
            sleep(delay).await;
        } else {
            match timeout(Duration::from_secs(10), periodic(&cfg.command)).await {
                Ok(Some(data)) => {
                    if tx
                        .send(Update {
                            id: id.clone(),
                            generation,
                            data,
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                _ => {
                    tracing::warn!(widget=%id,"widget command failed, timed out or returned invalid data")
                }
            }
            sleep(Duration::from_secs(cfg.interval_secs.unwrap_or(60))).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn short_lived_streams_back_off_and_reset_after_a_minute() {
        let mut delay = Duration::ZERO;
        for seconds in [5, 10, 20, 40, 80, 160, 300, 300] {
            delay = stream_delay(delay, Duration::from_secs(1));
            assert_eq!(delay.as_secs(), seconds);
        }
        assert_eq!(stream_delay(delay, Duration::from_secs(60)).as_secs(), 5);
    }

    fn settings() -> Config {
        let mut cfg = Config::default();
        let id = String::from("inbox");
        cfg.bar.end.push(ModuleId::Widget(id.clone()));
        cfg.bar.start.push(ModuleId::Widget(id.clone()));
        cfg.widgets.insert(id, WidgetConfig::default());
        cfg
    }

    #[tokio::test]
    async fn silent_quota_stream_expires_once_and_recovers_on_identical_input() {
        let config: Config = toml::from_str(
            "[bar]\nstart=['widget:ai-usage']\n[widgets.ai-usage]\nstream=true\ncommand=['/usr/bin/sleep','60']"
        ).expect("config");
        let (mut hub, _) = Hub::new(Handle::current(), &config);
        let id = "ai-usage";
        let generation = hub.slots[id].generation;
        let data = WidgetData::parse(
            r#"{
            "text":"97%", "class":"critical", "percent":97,
            "panel":{"title":"AI","warning":"low","state":"critical","sections":[
                {"title":"Grok","state":"critical","meters":[
                    {"label":"Weekly","percent":97,"state":"critical"}]}]}
        }"#,
        )
        .expect("reading");
        let report = |generation| Update {
            id: id.into(),
            generation,
            data: data.clone(),
        };
        assert!(hub.receive(report(generation)));
        hub.slots.get_mut(id).expect("AI slot").received_at = Some(100);
        assert!(!hub.receive(report(generation + 1)));
        assert_eq!(hub.slots[id].received_at, Some(100));
        assert!(!hub.receive(report(generation)));
        let t = hub.slots[id].received_at.expect("heartbeat");
        assert!(t > 100);
        assert!(!hub.expire_ai_usage(t + 659));
        assert!(hub.expire_ai_usage(t + 660));
        assert!(!hub.expire_ai_usage(t + 720));
        let cached = hub.get(id).expect("cached");
        assert_eq!(cached.class, "stale");
        let panel = cached.panel.as_ref().expect("panel");
        assert!(panel.warning.is_empty());
        assert_eq!(panel.sections[0].state, WidgetPanelState::Stale);
        assert_eq!(panel.sections[0].meters[0].percent, None);
        assert!(hub.receive(report(generation)));
        assert_eq!(hub.get(id), Some(&data));
        assert!(hub.expire_ai_usage(t - 1));
    }

    #[tokio::test]
    async fn updates_stream_keeps_refresh_available_without_packages() {
        let config: Config = toml::from_str("[bar]\nstart=['widget:updates']\n[widgets.updates]\nstream=true\ncommand=['/usr/bin/sleep','60']").expect("config");
        let (mut hub, _) = Hub::new(Handle::current(), &config);
        let id = String::from("updates");
        let generation = hub.slots[&id].generation;
        let empty = WidgetData::parse(r#"{"class":"ready","text":"0"}"#).expect("zero");
        assert!(hub.receive(Update {
            id: id.clone(),
            generation,
            data: empty.clone()
        }));
        assert!(hub.get(&id).expect("zero").panel.is_some());
        let next = hub.recheck_updates().expect("start check");
        assert_ne!(generation, next);
        assert_eq!(hub.get(&id).expect("busy").class, "checking");
        assert!(hub.recheck_updates().is_none());
        assert!(hub.set(&id, empty.clone()).is_err());
        assert!(!hub.expire_refresh(generation));
        assert_eq!(hub.slots[&id].generation, next);
        assert!(!hub.receive(Update {
            id: id.clone(),
            generation,
            data: empty.clone()
        }));
        assert!(hub.receive(Update {
            id: id.clone(),
            generation: next,
            data: empty
        }));
        assert_eq!(hub.get(&id).expect("same result").class, "ready");
        assert!(!hub.expire_refresh(next));
        let error = WidgetData::parse(r#"{"class":"unavailable","text":"?"}"#).expect("error");
        assert!(hub.receive(Update {
            id: id.clone(),
            generation: next,
            data: error
        }));
        assert!(hub.get(&id).expect("error").panel.is_some());
        let retry = hub.recheck_updates().expect("retry");
        assert!(hub.expire_refresh(retry));
        assert_eq!(hub.get(&id).expect("timeout").text, "?");
        let spoof = WidgetData::parse(r#"{"class":"checking","text":"0"}"#).expect("input");
        hub.set(&id, spoof).expect("push");
        assert_ne!(hub.get(&id).expect("push").class, "checking");
    }

    #[tokio::test]
    async fn settings_hide_widgets_without_losing_placement() {
        let source = "[bar]\nstart=['widget:inbox']\n[widgets.inbox]\n";
        let original: Config = toml::from_str(source).expect("initial");
        let (mut hub, _) = Hub::new(Handle::current(), &original);
        let before = hub.slots["inbox"].generation;
        let hidden: Config =
            toml::from_str(&format!("{source}[widget_visibility]\ninbox=false")).expect("hidden");
        hub.sync(&hidden);
        assert!(hub.slots.is_empty());
        hub.sync(&original);
        assert_ne!(before, hub.slots["inbox"].generation);
    }

    #[tokio::test]
    async fn widget_push_rebuild_and_replacement() {
        let mut cfg = settings();
        let (mut hub, _) = Hub::new(Handle::current(), &cfg);
        let value = WidgetData::parse(r#"{"text":"3"}"#).expect("data");
        assert!(hub.set("missing", value.clone()).is_err());
        let mut invalid = value.clone();
        invalid.percent = Some(120);
        assert!(hub.set("inbox", invalid).is_err());
        hub.set("inbox", value.clone()).expect("push");
        let generation = hub.slots["inbox"].generation;
        cfg.bar.width = 37;
        hub.sync(&cfg);
        assert_eq!(hub.get("inbox"), Some(&value));
        cfg.widgets.get_mut("inbox").expect("config").on_click = vec!["true".into()];
        hub.sync(&cfg);
        assert!(hub.get("inbox").is_none());
        assert!(!hub.receive(Update {
            id: "inbox".into(),
            generation,
            data: value
        }));
        cfg.bar = Default::default();
        hub.sync(&cfg);
        assert!(hub.slots.is_empty());
    }

    #[tokio::test]
    async fn widget_periodic_reads_a_single_object_and_ignores_failed_commands() {
        let mut cfg = settings();
        let w = cfg.widgets.get_mut("inbox").expect("config");
        w.command = vec!["printf".into(), "%s".into(), r#"{"text":"$HOME"}"#.into()];
        w.interval_secs = Some(1);
        let (hub, rx) = Hub::new(Handle::current(), &cfg);
        assert_eq!(hub.slots.len(), 1);
        for _ in 0..2 {
            let event = timeout(Duration::from_secs(3), rx.recv())
                .await
                .expect("deadline")
                .expect("event");
            assert_eq!(event.data.text, "$HOME");
        }
        assert!(
            periodic(&["sh".into(), "-c".into(), "echo '{}'; exit 2".into()])
                .await
                .is_none()
        );
        assert!(
            periodic(&["printf".into(), "%9000s".into(), "{}".into()])
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn widget_actions_only_use_configured_argv() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let mut cfg = settings();
        let action = |name: &str| vec!["touch".into(), dir.path().join(name).display().to_string()];
        let w = cfg.widgets.get_mut("inbox").expect("config");
        w.on_click = action("click");
        w.on_scroll_up = action("up");
        w.on_scroll_down = action("down");
        let (mut hub, _) = Hub::new(Handle::current(), &cfg);
        hub.activate("inbox", Action::Click);
        assert!(hub.slots["inbox"].action.is_none());
        hub.set(
            "inbox",
            WidgetData::parse(r#"{"text":"$(false)"}"#).expect("data"),
        )
        .expect("set");
        for (event, name) in [
            (Action::Click, "click"),
            (Action::ScrollUp, "up"),
            (Action::ScrollDown, "down"),
        ] {
            hub.activate("inbox", event);
            let job = hub
                .slots
                .get_mut("inbox")
                .expect("slot")
                .action
                .take()
                .expect("action");
            timeout(Duration::from_secs(3), job)
                .await
                .expect("deadline")
                .expect("join");
            assert!(dir.path().join(name).exists());
        }
    }

    #[tokio::test]
    async fn widget_stream_skips_bad_data_and_reaps_on_removal() {
        let mut cfg = settings();
        let w = cfg.widgets.get_mut("inbox").expect("config");
        w.stream = true;
        w.command = vec![
            "sh".into(),
            "-c".into(),
            r#"echo invalid; echo '{"text":"'$$'"}'; exec sleep 30"#.into(),
        ];
        let (mut hub, rx) = Hub::new(Handle::current(), &cfg);
        let event = timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("deadline")
            .expect("event");
        let pid = event.data.text.parse::<u32>().expect("child PID");
        let child = std::path::PathBuf::from(format!("/proc/{pid}"));
        assert!(child.exists());
        assert!(hub.receive(event));
        cfg.widgets.clear();
        hub.sync(&cfg);
        timeout(Duration::from_secs(3), async {
            while child.exists() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("child still running");
    }
}
