//! Read-only list of coding agents, fed by one `herdr-core events --json` child.
//!
//! Terminal titles, messages and command lines are dropped while parsing. They never
//! reach the published list, so they cannot end up in the UI, logs or status either.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusti_core::config::AgentsConfig;
use rusti_core::control::AgentCounts;
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

use crate::notifications::NotificationClient;

/// A full snapshot is one line, including argument lists that are ignored here.
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_TERMINALS: usize = 512;
const MAX_ADDRESS_BYTES: usize = 64;
const MAX_TEXT_CHARS: usize = 96;
const MAX_PARENT_DEPTH: usize = 32;
/// One status change arrives as several events. Collect them before projecting.
const SETTLE: Duration = Duration::from_millis(150);
/// A turn that ends in view is marked seen a moment later. Do not announce it.
const ALERT_DELAY: Duration = Duration::from_secs(1);
/// herdr-core sends a heartbeat every 15 seconds.
const SILENCE: Duration = Duration::from_secs(60);
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);
const FOCUS_TIMEOUT: Duration = Duration::from_secs(5);

/// What a blocked agent waits for, when it said so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    Permission,
    Answer,
    SignIn,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentState {
    Blocked(Need),
    Error,
    /// Done, and the user has not looked at this turn yet.
    Finished,
    Working,
    /// Idle, or done and seen.
    Idle,
}

impl AgentState {
    /// Lower needs the user sooner.
    #[must_use]
    pub const fn rank(self) -> u8 {
        match self {
            Self::Blocked(_) => 0,
            Self::Error => 1,
            Self::Finished => 2,
            Self::Working => 3,
            Self::Idle => 4,
        }
    }

    #[must_use]
    pub const fn words(self) -> &'static str {
        match self {
            Self::Blocked(Need::Permission) => "Waiting for permission",
            Self::Blocked(Need::Answer) => "Waiting for an answer",
            Self::Blocked(Need::SignIn) => "Waiting for sign-in",
            Self::Blocked(Need::Unknown) => "Waiting for you",
            Self::Error => "Stopped with an error",
            Self::Finished => "Finished",
            Self::Working => "Working",
            Self::Idle => "Idle",
        }
    }
}

/// One row. No `Debug`: folder and tab names must not be formatted for logs.
#[derive(Clone, PartialEq, Eq)]
pub struct Agent {
    pub address: String,
    pub space: String,
    pub app: String,
    /// Terminal name, else its place in Herdr, else the folder name. May be empty.
    pub name: String,
    pub state: AgentState,
    /// Unix milliseconds of the last status change, 0 when unknown.
    pub since_ms: u64,
    /// Started by another agent. Only listed while it is blocked.
    pub helper: bool,
    /// Working agents folded into this one.
    pub helpers: usize,
}

impl Agent {
    /// Program name as a label, for example `Claude`.
    #[must_use]
    pub fn app_label(&self) -> String {
        let mut chars = self.app.chars();
        chars.next().map_or_else(
            || "Agent".to_owned(),
            |first| first.to_uppercase().chain(chars).collect(),
        )
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct AgentList {
    /// A snapshot arrived and the stream is still open.
    pub online: bool,
    pub agents: Vec<Agent>,
}

impl AgentList {
    #[must_use]
    pub fn counts(&self) -> AgentCounts {
        let mut counts = AgentCounts::default();
        for agent in &self.agents {
            *match agent.state {
                AgentState::Blocked(_) => &mut counts.blocked,
                AgentState::Error => &mut counts.error,
                AgentState::Finished => &mut counts.finished,
                AgentState::Working => &mut counts.working,
                AgentState::Idle => &mut counts.idle,
            } += 1;
        }
        counts
    }
}

#[derive(Clone, PartialEq)]
struct Status {
    app: String,
    /// `Finished` stands for `done` until turn and seen are compared.
    state: AgentState,
}

#[derive(Clone, PartialEq)]
struct Terminal {
    name: String,
    place: String,
    folder: String,
    parent: Option<String>,
    status: Option<Status>,
    since_ms: u64,
    turn: u64,
    seen: u64,
}

fn text(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_TEXT_CHARS)
        .collect()
}

fn number(value: Option<&Value>) -> u64 {
    value.and_then(Value::as_u64).unwrap_or_default()
}

/// The address becomes a command argument, so it must not look like an option.
fn address(value: Option<&Value>) -> Option<&str> {
    let raw = value?.as_str()?;
    (raw.len() <= MAX_ADDRESS_BYTES
        && raw.starts_with(|c: char| c.is_ascii_alphanumeric())
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-')))
    .then_some(raw)
}

fn folder(cwd: Option<&Value>) -> Option<String> {
    let name = Path::new(cwd?.as_str()?).file_name()?.to_str()?;
    Some(name.chars().take(MAX_TEXT_CHARS).collect())
}

fn status(value: Option<&Value>) -> Option<Status> {
    let value = value?;
    let state = match value.get("state")?.as_str()? {
        "blocked" => AgentState::Blocked(match value.get("kind").and_then(Value::as_str) {
            Some("permission") => Need::Permission,
            Some("question") => Need::Answer,
            Some("auth") => Need::SignIn,
            _ => Need::Unknown,
        }),
        "error" => AgentState::Error,
        "done" => AgentState::Finished,
        "working" => AgentState::Working,
        _ => AgentState::Idle,
    };
    Some(Status {
        app: text(value.get("app")),
        state,
    })
}

impl Terminal {
    fn parse(value: &Value) -> Self {
        let mut terminal = Self {
            name: text(value.get("name")),
            place: String::new(),
            folder: value
                .get("foreground")
                .and_then(|f| folder(f.get("cwd")))
                .or_else(|| folder(value.get("cwd")))
                .unwrap_or_default(),
            parent: address(value.get("parent")).map(str::to_owned),
            status: status(value.get("status")),
            since_ms: number(value.get("status_ms")),
            turn: number(value.get("turn")),
            seen: 0,
        };
        terminal.set_labels(value.get("labels"));
        terminal
    }

    fn set_labels(&mut self, labels: Option<&Value>) {
        // `herdr.tab` is an opaque id. `where` is the readable "space / tab".
        self.place = text(labels.and_then(|l| l.get("where")));
        self.seen = labels
            .and_then(|l| l.get("herdr.seen"))
            .and_then(|v| v.as_str()?.parse().ok())
            .unwrap_or_default();
    }

    fn state(&self) -> Option<AgentState> {
        let state = self.status.as_ref()?.state;
        Some(match state {
            AgentState::Finished if self.turn <= self.seen => AgentState::Idle,
            other => other,
        })
    }
}

/// Terminals known to herdr-core, reduced to what the list needs.
#[derive(Default)]
pub struct Model {
    terminals: HashMap<String, Terminal>,
}

impl Model {
    /// Applies one JSON line. Returns `false` when it cannot have changed the list.
    pub fn apply(&mut self, line: &[u8]) -> bool {
        let Ok(message) = serde_json::from_slice::<Value>(line) else {
            return false;
        };
        // The first snapshot is a bare object; `missed` carries a fresh one in `params`.
        let body = message.get("params").unwrap_or(&message);
        if let Some(rows) = body.get("terminals").and_then(Value::as_array) {
            self.terminals = rows
                .iter()
                .filter(|row| row.get("state").and_then(Value::as_str) != Some("finished"))
                .filter_map(|row| {
                    Some((
                        address(row.get("address"))?.to_owned(),
                        Terminal::parse(row),
                    ))
                })
                .take(MAX_TERMINALS)
                .collect();
            return true;
        }
        let (Some(kind), Some(id)) = (
            body.get("type").and_then(Value::as_str),
            address(body.get("terminal")),
        ) else {
            return false;
        };
        let data = body.get("data").unwrap_or(&Value::Null);
        match kind {
            "created" | "restarted" if data.get("address").is_some() => {
                if self.terminals.len() >= MAX_TERMINALS && !self.terminals.contains_key(id) {
                    return false;
                }
                let next = Terminal::parse(data);
                self.terminals.insert(id.to_owned(), next.clone()) != Some(next)
            }
            "removed" | "finished" => self.terminals.remove(id).is_some(),
            "status" | "lost" | "turn" | "labels" | "foreground" => {
                let Some(terminal) = self.terminals.get_mut(id) else {
                    return false;
                };
                let before = terminal.clone();
                match kind {
                    "status" => {
                        terminal.status = status(data.get("status"));
                        terminal.since_ms = number(data.get("status_ms"));
                    }
                    "lost" => terminal.status = None,
                    "turn" => terminal.turn = number(data.get("turn")),
                    "labels" => terminal.set_labels(data.get("labels")),
                    _ => {
                        if let Some(name) = folder(data.get("cwd")) {
                            terminal.folder = name;
                        }
                    }
                }
                *terminal != before
            }
            _ => false,
        }
    }

    /// Topmost ancestor that is an agent itself. Plain shells in between do not count.
    fn root<'a>(&'a self, id: &'a str) -> &'a str {
        let (mut root, mut at) = (id, id);
        for _ in 0..MAX_PARENT_DEPTH {
            let Some((parent, terminal)) = self
                .terminals
                .get(at)
                .and_then(|t| self.terminals.get_key_value(t.parent.as_deref()?))
            else {
                return root;
            };
            at = parent;
            if terminal.status.is_some() {
                root = parent;
            }
        }
        id // A cycle has no top. List its members rather than hiding all of them.
    }

    /// Rows for the user, most urgent first and the newest change first among equals.
    #[must_use]
    pub fn project(&self) -> Vec<Agent> {
        let mut helpers: HashMap<&str, usize> = HashMap::new();
        let mut agents = Vec::new();
        for (id, terminal) in &self.terminals {
            let (Some(state), Some(status)) = (terminal.state(), &terminal.status) else {
                continue;
            };
            let root = self.root(id);
            let helper = root != id;
            if helper && !matches!(state, AgentState::Blocked(_)) {
                if state == AgentState::Working {
                    *helpers.entry(root).or_default() += 1;
                }
                continue;
            }
            agents.push(Agent {
                address: id.clone(),
                space: terminal
                    .place
                    .split_once(" / ")
                    .map(|(space, _)| space.to_owned())
                    .unwrap_or_default(),
                app: status.app.clone(),
                name: [&terminal.name, &terminal.place, &terminal.folder]
                    .into_iter()
                    .find(|name| !name.is_empty())
                    .cloned()
                    .unwrap_or_default(),
                state,
                since_ms: terminal.since_ms,
                helper,
                helpers: 0,
            });
        }
        for agent in &mut agents {
            agent.helpers = helpers.get(agent.address.as_str()).copied().unwrap_or(0);
            if agent.helpers > 0 && agent.state == AgentState::Idle {
                agent.state = AgentState::Working;
            }
        }
        agents.sort_by(|a, b| {
            (a.state.rank(), b.since_ms, &a.address).cmp(&(b.state.rank(), a.since_ms, &b.address))
        });
        agents
    }
}

/// Finds agents that newly need the user. The first list is only a baseline.
///
/// Outlives a single stream, so a change during a reconnect still counts as one.
#[derive(Default)]
struct Alerts {
    primed: bool,
    /// Last rank and turn of every agent, folded helpers included. Entries stay while a
    /// restarted core lists its terminals again, so their return is not news.
    known: HashMap<String, (u8, u64)>,
    pending: Vec<(Instant, String)>,
}

impl Alerts {
    /// `agents` is the projection of `model`. Only its rows can alert.
    fn observe(&mut self, model: &Model, agents: &[Agent], now: Instant) {
        let baseline = !std::mem::replace(&mut self.primed, true);
        let listed = |id: &String| model.terminals.get(id).is_some_and(|t| t.status.is_some());
        let Self { known, pending, .. } = self;
        pending.retain(|(_, id)| {
            let keep = listed(id);
            if !keep {
                known.remove(id); // Not announced yet, so its return is still news.
            }
            keep
        });
        for (id, terminal) in &model.terminals {
            let Some(state) = terminal.state() else {
                continue;
            };
            let (rank, turn) = (state.rank(), terminal.turn);
            // A higher turn means that it worked in between, even if that was missed.
            if known
                .insert(id.clone(), (rank, turn))
                .is_some_and(|(old, last)| old == rank && turn <= last)
            {
                continue;
            }
            pending.retain(|(_, other)| other != id);
            if !baseline
                && matches!(state, AgentState::Blocked(_) | AgentState::Finished)
                && agents.iter().any(|a| a.address == *id)
            {
                pending.push((now + ALERT_DELAY, id.clone()));
            }
        }
        if known.len() > 2 * MAX_TERMINALS {
            known.retain(|id, _| listed(id));
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.pending.iter().map(|(at, _)| *at).min()
    }

    fn due(&mut self, now: Instant) -> Vec<String> {
        self.pending
            .extract_if(.., |(at, _)| *at <= now)
            .map(|(_, id)| id)
            .collect()
    }
}

/// Update tagged with the generation given to [`run`], so a replaced source cannot report late.
pub type AgentUpdate = (u64, Arc<AgentList>);

/// Keeps the configured command running until the task is aborted or `tx` closes.
pub async fn run(
    config: AgentsConfig,
    client: NotificationClient,
    generation: u64,
    tx: async_channel::Sender<AgentUpdate>,
) {
    let client = config.notify.then_some(client);
    let mut alerts = Alerts::default();
    let mut retry = RETRY_MIN;
    loop {
        let started = Instant::now();
        // The events command starts herdr-core when it is down. With `socket` set,
        // a core that the user stopped stays stopped.
        let ready = config.socket.as_os_str().is_empty() || config.socket.exists();
        if ready {
            let mut online = false;
            let _ = stream(
                &config.command,
                client.as_ref(),
                &mut alerts,
                generation,
                &tx,
                &mut online,
            )
            .await;
            if online
                && tx
                    .send((generation, Arc::new(AgentList::default())))
                    .await
                    .is_err()
            {
                return;
            }
        }
        if tx.is_closed() {
            return;
        }
        if started.elapsed() >= SILENCE / 2 {
            retry = RETRY_MIN;
        }
        if retry == RETRY_MIN {
            tracing::warn!("agent source unavailable; retrying");
        }
        tokio::time::sleep(retry).await;
        retry = (retry * 2).min(RETRY_MAX);
    }
}

/// Reads up to and including one newline. `None` ends the stream: EOF, an error or an
/// oversized line. Safe to cancel, because partial data stays in `line`.
async fn read_line(reader: &mut (impl AsyncBufRead + Unpin), line: &mut Vec<u8>) -> Option<()> {
    let room = (MAX_LINE_BYTES + 1).saturating_sub(line.len());
    reader
        .take(room as u64)
        .read_until(b'\n', line)
        .await
        .ok()?;
    line.ends_with(b"\n").then_some(())
}

async fn stream(
    argv: &[String],
    client: Option<&NotificationClient>,
    alerts: &mut Alerts,
    generation: u64,
    tx: &async_channel::Sender<AgentUpdate>,
    online: &mut bool,
) -> Option<()> {
    let (program, args) = argv.split_first()?;
    let mut child = Command::new(program)
        .args(args)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut reader = BufReader::new(child.stdout.take()?);
    let mut line = Vec::new();
    let mut model = Model::default();
    let mut last = Arc::new(AgentList::default());
    let mut publish_at = None;
    let mut silent_at = Instant::now() + SILENCE;
    loop {
        // Alerts left over from the previous stream wait for the first list of this one.
        let alert_at = last.online.then(|| alerts.deadline()).flatten();
        let wake = [publish_at, alert_at, Some(silent_at)]
            .into_iter()
            .flatten()
            .min();
        tokio::select! {
            read = read_line(&mut reader, &mut line) => {
                read?;
                let now = Instant::now();
                silent_at = now + SILENCE;
                if model.apply(&line) {
                    publish_at.get_or_insert(now + SETTLE);
                }
                line.clear();
                line.shrink_to(64 * 1024);
            }
            () = crate::sleep_until_deadline(wake) => {}
        }
        let now = Instant::now();
        if now >= silent_at {
            return None;
        }
        if publish_at.is_some_and(|at| at <= now) {
            publish_at = None;
            let next = AgentList {
                online: true,
                agents: model.project(),
            };
            // A folded helper can change without changing the list.
            if client.is_some() {
                alerts.observe(&model, &next.agents, now);
            }
            if *last != next {
                last = Arc::new(next);
                tx.send((generation, Arc::clone(&last))).await.ok()?;
                *online = true;
            }
        }
        if let Some(client) = client.filter(|_| last.online) {
            let due = alerts.due(now);
            for agent in last.agents.iter().filter(|a| due.contains(&a.address)) {
                if let Err(err) = client.agent(agent) {
                    tracing::warn!(%err, "could not queue agent notification");
                }
            }
        }
    }
}

/// Runs the configured focus command with `address` as its last argument.
/// The caller raises the window afterwards, which is also useful without a command.
pub async fn show(config: AgentsConfig, address: String) -> Result<(), &'static str> {
    let Some((program, args)) = config.focus.split_first() else {
        return if config.window.is_empty() {
            Err("Set agents.focus in config.toml")
        } else {
            Ok(())
        };
    };
    let status = Command::new(program)
        .args(args)
        .arg(address)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match tokio::time::timeout(FOCUS_TIMEOUT, status).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(_)) => Err("Herdr is not running or the agent is gone"),
        Ok(Err(_)) => Err("Cannot run agents.focus · check config.toml"),
        Err(_) => Err("Herdr did not answer"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn terminal(address: &str, state: &str, since: u64) -> Value {
        json!({"address": address, "state": "live", "cwd": "/srv/demo", "turn": 1,
               "labels": {}, "status": {"app": "claude", "state": state}, "status_ms": since})
    }

    fn event(kind: &str, address: &str, data: Value) -> Vec<u8> {
        json!({"jsonrpc": "2.0", "method": "event",
               "params": {"type": kind, "terminal": address, "seq": 1, "data": data}})
        .to_string()
        .into_bytes()
    }

    fn model(rows: &[Value]) -> Model {
        let mut model = Model::default();
        assert!(model.apply(json!({"seq": 0, "terminals": rows}).to_string().as_bytes()));
        model
    }

    fn order(model: &Model) -> Vec<String> {
        model.project().into_iter().map(|a| a.address).collect()
    }

    #[test]
    fn orders_by_urgency_then_newest_and_only_unseen_turns_are_finished() {
        let mut seen = terminal("t5", "done", 900);
        seen["labels"]["herdr.seen"] = json!("1");
        let mut plain = terminal("t9", "idle", 1);
        plain["status"] = Value::Null;
        let mut model = model(&[
            terminal("t1", "working", 10),
            terminal("t2", "working", 20),
            terminal("t3", "done", 5),
            terminal("t4", "error", 1),
            seen,
            terminal("t6", "blocked", 1),
            plain,
        ]);
        assert_eq!(order(&model), ["t6", "t4", "t3", "t2", "t1", "t5"]);
        assert!(model.apply(&event(
            "labels",
            "t3",
            json!({"labels": {"herdr.seen": "1"}})
        )));
        assert_eq!(order(&model), ["t6", "t4", "t2", "t1", "t5", "t3"]);
        assert!(model.apply(&event("turn", "t3", json!({"state": "done", "turn": 2}))));
        assert_eq!(order(&model)[2], "t3");
    }

    #[test]
    fn folds_helpers_but_surfaces_blocked_ones() {
        let child = |id: &str, parent: &str, state: &str| {
            let mut row = terminal(id, state, 1);
            row["parent"] = json!(parent);
            row
        };
        let mut shell = child("t3", "t1", "idle");
        shell["status"] = Value::Null;
        let model = model(&[
            terminal("t1", "idle", 1),
            child("t2", "t1", "working"),
            shell,
            child("t4", "t3", "working"),
            child("t5", "t2", "blocked"),
            child("t6", "t1", "done"),
            child("t7", "gone", "working"),
            child("t8", "t9", "idle"),
            child("t9", "t8", "idle"),
        ]);
        let rows = model.project();
        let row = |id: &str| rows.iter().find(|a| a.address == id).expect("row");
        assert_eq!(order(&model), ["t5", "t1", "t7", "t8", "t9"]);
        assert!(row("t5").helper && !row("t7").helper);
        assert_eq!(
            (row("t1").helpers, row("t1").state),
            (2, AgentState::Working)
        );
    }

    #[test]
    fn title_churn_and_malformed_input_never_change_the_list() {
        let mut model = model(&[
            terminal("t1", "working", 1),
            json!(7),
            json!({"address": "-x"}),
        ]);
        for line in [
            event("title", "t1", json!({"title": "spinner"})),
            event("hologram", "t1", json!({"status": null})),
            event("status", "unknown", json!({"status": {"state": "blocked"}})),
            event("created", "--help", terminal("--help", "blocked", 1)),
            br#"{"jsonrpc":"2.0","method":"heartbeat","params":{"seq":3}}"#.to_vec(),
            b"{".to_vec(),
            b"[]".to_vec(),
            b"\xff\n".to_vec(),
        ] {
            assert!(!model.apply(&line));
        }
        assert_eq!(order(&model), ["t1"]);
        // Repeated reports are common, too.
        let same = json!({"status": {"app": "claude", "state": "working"}, "status_ms": 1});
        assert!(!model.apply(&event("status", "t1", same)));
    }

    #[test]
    fn missed_replaces_everything_and_ended_terminals_leave() {
        let mut model = model(&[terminal("t1", "working", 1), terminal("t2", "working", 2)]);
        let mut finished = terminal("t4", "done", 1);
        finished["state"] = json!("finished");
        let missed = json!({"jsonrpc": "2.0", "method": "missed", "params": {"seq": 9,
            "terminals": [terminal("t2", "blocked", 3), terminal("t3", "working", 1), finished]}});
        assert!(model.apply(missed.to_string().as_bytes()));
        assert_eq!(order(&model), ["t2", "t3"]);
        assert!(model.apply(&event("finished", "t2", json!({"exit_code": 0}))));
        assert!(model.apply(&event("lost", "t3", json!({"reason": "signaled"}))));
        assert!(order(&model).is_empty());
        assert!(model.apply(&event("restarted", "t3", terminal("t3", "idle", 5))));
        assert_eq!(order(&model), ["t3"]);
    }

    #[test]
    fn names_prefer_the_readable_label_and_never_a_path_or_tab_id() {
        let mut row = terminal("t1", "idle", 1);
        row["cwd"] = json!("/home/someone/secret/demo");
        row["labels"] = json!({"herdr.tab": "0a1b2c"});
        let mut model = model(&[row]);
        assert_eq!(model.project()[0].name, "demo");
        let labels = json!({"labels": {"where": "api / 2\u{1b}", "herdr.tab": "0a1b2c"}});
        assert!(model.apply(&event("labels", "t1", labels)));
        assert_eq!(model.project()[0].name, "api / 2");
    }

    #[test]
    fn alerts_skip_the_first_list_flicker_and_turns_seen_at_once() {
        let now = Instant::now();
        let later = now + ALERT_DELAY;
        let mut alerts = Alerts::default();
        let mut see = |rows: &[(&str, &str)], at| {
            let rows: Vec<_> = rows.iter().map(|(id, s)| terminal(id, s, 1)).collect();
            observe(&mut alerts, &model(&rows), now);
            alerts.due(at)
        };
        assert!(see(&[("t1", "blocked"), ("t2", "working")], later).is_empty());
        assert!(see(&[("t1", "blocked"), ("t2", "done")], now).is_empty());
        assert_eq!(see(&[("t1", "blocked"), ("t2", "done")], later), ["t2"]);
        assert!(see(&[("t1", "blocked"), ("t2", "done")], later).is_empty());
        // Back to work, and finished but seen, before the delay is over.
        see(&[("t1", "working"), ("t2", "working")], now);
        see(&[("t1", "blocked"), ("t2", "done")], now);
        assert!(see(&[("t1", "working"), ("t2", "idle")], later).is_empty());
        // New terminals count as a transition once the baseline exists.
        assert_eq!(see(&[("t3", "blocked")], later), ["t3"]);
    }

    fn observe(alerts: &mut Alerts, model: &Model, now: Instant) {
        alerts.observe(model, &model.project(), now);
    }

    #[test]
    fn alerts_survive_an_empty_list_without_repeating_or_losing_any() {
        let now = Instant::now();
        let later = now + ALERT_DELAY;
        let mut alerts = Alerts::default();
        let working = terminal("t2", "working", 1);
        observe(
            &mut alerts,
            &model(&[terminal("t1", "blocked", 1), working]),
            now,
        );
        // t2 blocks, but the source drops out before that is announced.
        let both = [terminal("t1", "blocked", 1), terminal("t2", "blocked", 2)];
        observe(&mut alerts, &model(&both), now);
        observe(&mut alerts, &model(&[]), now);
        assert!(alerts.due(later).is_empty());
        observe(&mut alerts, &model(&both), now);
        assert_eq!(alerts.due(later), ["t2"]);
        observe(&mut alerts, &model(&[]), now);
        observe(&mut alerts, &model(&both), now);
        assert!(alerts.due(later).is_empty());
        // Answered and blocked again while nobody was listening.
        let mut again = terminal("t1", "blocked", 9);
        again["turn"] = json!(2);
        observe(&mut alerts, &model(&[again]), now);
        assert_eq!(alerts.due(later), ["t1"]);
    }

    #[test]
    fn helpers_that_outlive_their_parent_alert_only_on_a_new_change() {
        let now = Instant::now();
        let later = now + ALERT_DELAY;
        let mut rows = vec![terminal("t1", "working", 1)];
        for id in ["t2", "t3", "t4"] {
            let mut helper = terminal(id, "working", 1);
            helper["parent"] = json!("t1");
            rows.push(helper);
        }
        let mut model = model(&rows);
        let mut alerts = Alerts::default();
        observe(&mut alerts, &model, now);
        let done =
            |since| json!({"status": {"app": "claude", "state": "done"}, "status_ms": since});
        assert!(model.apply(&event("status", "t2", done(2))));
        assert!(model.apply(&event("status", "t3", done(2))));
        observe(&mut alerts, &model, now);
        assert!(model.apply(&event("finished", "t1", json!({"exit_code": 0}))));
        observe(&mut alerts, &model, now);
        assert_eq!(model.project().len(), 3);
        assert!(alerts.due(later).is_empty());
        assert!(model.apply(&event("status", "t4", done(3))));
        observe(&mut alerts, &model, now);
        assert_eq!(alerts.due(later), ["t4"]);
    }

    #[tokio::test]
    async fn an_agent_that_blocks_during_a_reconnect_is_announced_once() {
        use crate::notifications::server::{NotificationWork, Policy};
        let dir = tempfile::tempdir().expect("tempdir");
        let file = |name: &str| dir.path().join(name).display().to_string();
        let line = |rows: &[Value]| json!({"seq": 0, "terminals": rows}).to_string() + "\n";
        let before = [terminal("t1", "blocked", 1), terminal("t2", "working", 1)];
        let after = [terminal("t1", "blocked", 1), terminal("t2", "blocked", 2)];
        std::fs::write(file("before"), line(&before)).expect("write");
        std::fs::write(file("after"), line(&after)).expect("write");
        // The first run ends after its list was published, the second one stays.
        let script = r#"if [ -e "$1" ]; then cat "$1"; rm "$1"; sleep 0.5; else cat "$2"; exec sleep 30; fi"#;
        let config = AgentsConfig {
            command: ["sh", "-c", script, "sh", &file("before"), &file("after")]
                .map(String::from)
                .into(),
            notify: true,
            ..Default::default()
        };
        let (work_tx, work) = async_channel::bounded(8);
        let client =
            NotificationClient::new(work_tx, tokio::sync::watch::channel(Policy::default()).0);
        let (tx, _rx) = async_channel::bounded(8);
        let task = tokio::spawn(run(config, client, 1, tx));
        let first = tokio::time::timeout(Duration::from_secs(10), work.recv())
            .await
            .expect("deadline")
            .expect("notification");
        assert!(matches!(first, NotificationWork::Agent { address, .. } if address == "t2"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(work.is_empty());
        task.abort();
    }

    #[tokio::test]
    async fn oversized_lines_end_the_stream_and_partial_lines_survive_cancellation() {
        let (mut write, read) = tokio::io::duplex(64);
        let mut reader = BufReader::new(read);
        let mut line = Vec::new();
        tokio::io::AsyncWriteExt::write_all(&mut write, b"{\"a\":")
            .await
            .expect("write");
        let cut =
            tokio::time::timeout(Duration::from_millis(20), read_line(&mut reader, &mut line));
        assert!(cut.await.is_err());
        tokio::io::AsyncWriteExt::write_all(&mut write, b"1}\n")
            .await
            .expect("write");
        assert!(read_line(&mut reader, &mut line).await.is_some());
        assert_eq!(line, b"{\"a\":1}\n");
        let huge = vec![b'x'; MAX_LINE_BYTES + 2];
        line.clear();
        assert!(read_line(&mut &huge[..], &mut line).await.is_none());
        assert!(line.len() <= MAX_LINE_BYTES + 1);
    }
}
