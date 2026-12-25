//! In-memory notification state. The owner processes due expirations before each command.

pub(crate) mod server;

use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub use server::NotificationClient;

use NotificationSignal::{ActionInvoked, Closed};

const MAX_ENTRIES: usize = 50;
const MAX_TOASTS: usize = 3;
const MAX_ACTIONS: usize = 8;
const EXPIRED: u32 = 1;
const DISMISSED: u32 = 2;
const CLOSED_BY_CLIENT: u32 = 3;
const DISCARDED: u32 = 4;

/// Client input, including alternating action keys and labels.
#[derive(Clone, PartialEq, Eq)]
pub struct NotificationRequest {
    pub app_name: String,
    pub app_icon: String,
    pub summary: String,
    pub body: String,
    pub replaces_id: u32,
    pub actions: Vec<String>,
    pub urgency: u8,
    pub resident: bool,
    pub transient: bool,
    pub expire_timeout: i32,
}

impl Default for NotificationRequest {
    fn default() -> Self {
        Self {
            app_name: String::new(),
            app_icon: String::new(),
            summary: String::new(),
            body: String::new(),
            replaces_id: 0,
            actions: Vec::new(),
            urgency: 1,
            resident: false,
            transient: false,
            expire_timeout: -1,
        }
    }
}

/// Compact before queueing, so neither large strings nor the raw action list
/// survive into the actor's inbox. Direct store callers use the same conversion.
pub(crate) struct PreparedNotification {
    app_name: String,
    app_icon: String,
    summary: String,
    body: String,
    replaces_id: u32,
    actions: Vec<(String, String)>,
    urgency: u8,
    resident: bool,
    transient: bool,
    expire_timeout: i32,
}

impl From<NotificationRequest> for PreparedNotification {
    fn from(raw: NotificationRequest) -> Self {
        Self {
            app_name: bounded_text(&raw.app_name, 128),
            app_icon: theme_icon(&raw.app_icon),
            summary: bounded_text(&raw.summary, 256),
            body: bounded_text(&raw.body, 4096),
            replaces_id: raw.replaces_id,
            actions: action_pairs(&raw.actions),
            urgency: raw.urgency,
            resident: raw.resident,
            transient: raw.transient,
            expire_timeout: raw.expire_timeout,
        }
    }
}

// Copy just the accepted bytes, not a potentially large client allocation.
fn bounded_text(text: &str, max_bytes: usize) -> String {
    text[..text.floor_char_boundary(max_bytes)].to_owned()
}

fn theme_icon(name: &str) -> String {
    if name.len() <= 128
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        name.to_owned()
    } else {
        String::new()
    }
}

fn action_pairs(raw: &[String]) -> Vec<(String, String)> {
    let mut actions = Vec::new();
    for [key, label] in raw.as_chunks::<2>().0 {
        if key.is_empty() || key.len() > 128 || actions.iter().any(|(name, _)| name == key) {
            continue;
        }
        actions.push((key.clone(), bounded_text(label, 128)));
        if actions.len() == MAX_ACTIONS {
            break;
        }
    }
    actions
}

/// The revision prevents a stale UI command from targeting a replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotificationKey {
    pub id: u32,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationEntry {
    pub key: NotificationKey,
    pub app_name: String,
    pub app_icon: String,
    pub summary: String,
    pub body: String,
    pub urgency: u8,
    pub resident: bool,
    pub transient: bool,
    pub active: bool,
    pub unread: bool,
    pub actions: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotificationSnapshot {
    pub available: bool,
    pub dnd: bool,
    pub automatic_dnd: bool,
    pub dnd_until: Option<Instant>,
    /// Newest first. Transients are here only to render their visible toasts.
    pub entries: Vec<Arc<NotificationEntry>>,
    pub toasts: Vec<NotificationKey>,
    pub unread: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationCommand {
    ToggleDnd,
    EnableDnd(Option<Duration>),
    MarkRead,
    DismissGroup(Vec<NotificationKey>),
    Clear,
    Dismiss(NotificationKey),
    Invoke(NotificationKey, String),
    DismissLatest,
    InvokeLatest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationSignal {
    Closed {
        id: u32,
        reason: u32,
    },
    ActionInvoked {
        id: u32,
        key: String,
    },
    /// Handled inside the shell, never sent on the bus.
    ShowAgent(String),
}

struct Row {
    entry: Arc<NotificationEntry>,
    deadline: Option<Instant>,
    visible: bool,
    /// Terminal address behind the shell's own agent notifications.
    agent: Option<String>,
}

impl Row {
    fn mark_read(&mut self) {
        if self.entry.unread {
            Arc::make_mut(&mut self.entry).unread = false;
        }
    }

    fn closed_if_active(&self, reason: u32) -> Option<NotificationSignal> {
        self.entry.active.then_some(Closed {
            id: self.entry.key.id,
            reason,
        })
    }
}

#[derive(Default)]
pub struct NotificationStore {
    rows: VecDeque<Row>,
    presenting: bool,
    manual_dnd: bool,
    focus_started: Option<Instant>,
    bypass_focus: bool,
    dnd_until: Option<Instant>,
    fullscreen: bool,
    bypass: bool,
    muted_apps: BTreeSet<String>,
    last_id: u32,
    revision: u64,
}

impl NotificationStore {
    // Both active and archived IDs stay reserved until their rows leave the store.
    fn allocate_id(&mut self) -> u32 {
        loop {
            self.last_id = self.last_id.wrapping_add(1).max(1);
            if !self.rows.iter().any(|row| row.entry.key.id == self.last_id) {
                return self.last_id;
            }
        }
    }

    fn take_active(&mut self, id: u32) -> Option<Row> {
        if id == 0 {
            return None;
        }
        let index = self
            .rows
            .iter()
            .position(|row| row.entry.active && row.entry.key.id == id)?;
        self.rows.remove(index)
    }

    pub fn notify(
        &mut self,
        request: NotificationRequest,
        now: Instant,
    ) -> (u32, Vec<NotificationSignal>) {
        self.notify_prepared(request.into(), now)
    }

    fn notify_prepared(
        &mut self,
        request: PreparedNotification,
        now: Instant,
    ) -> (u32, Vec<NotificationSignal>) {
        let id = if self.take_active(request.replaces_id).is_some() {
            request.replaces_id
        } else {
            self.allocate_id()
        };
        self.revision = self.revision.wrapping_add(1);
        let urgency = match request.urgency {
            0 | 2 => request.urgency,
            _ => 1,
        };
        let deadline = match request.expire_timeout {
            0 => None,
            ms if ms > 0 => now.checked_add(Duration::from_millis(ms as u64)),
            _ if urgency == 2 => None,
            _ if urgency == 0 => now.checked_add(Duration::from_secs(3)),
            _ => now.checked_add(Duration::from_secs(5)),
        };
        let entry = NotificationEntry {
            key: NotificationKey {
                id,
                revision: self.revision,
            },
            app_name: request.app_name,
            app_icon: request.app_icon,
            summary: request.summary,
            body: request.body,
            urgency,
            resident: request.resident,
            transient: request.transient,
            active: true,
            unread: !request.transient,
            actions: request.actions,
        };
        self.rows.push_front(Row {
            entry: Arc::new(entry),
            deadline,
            visible: true,
            agent: None,
        });
        let mut signals = self.limit_toasts();
        if self.rows.len() > MAX_ENTRIES {
            // Reserve room for recent alerts, but never let a noisy sender
            // fill the entire archive with critical entries.
            let index = self
                .rows
                .iter()
                .enumerate()
                .skip(10)
                .rev()
                .find(|(_, row)| row.entry.urgency != 2 || !row.entry.unread)
                .map_or(MAX_ENTRIES, |(i, _)| i);
            if let Some(oldest) = self.rows.remove(index) {
                signals.extend(oldest.closed_if_active(DISCARDED));
            }
        }
        (id, signals)
    }

    /// Normal notification whose actions show `address` instead of signalling a bus client.
    fn notify_agent(
        &mut self,
        summary: String,
        address: String,
        now: Instant,
    ) -> Vec<NotificationSignal> {
        let (_, signals) = self.notify(
            NotificationRequest {
                app_name: "Rusti Agents".into(),
                summary,
                // "default" serves card clicks and invoke-latest, the other is a visible button.
                actions: ["default", "Show", "show", "Show"].map(String::from).into(),
                ..Default::default()
            },
            now,
        );
        if let Some(row) = self.rows.front_mut() {
            row.agent = Some(address);
        }
        signals
    }

    /// Apply presentation rules without changing history, deadlines or user DND.
    pub fn set_policy(
        &mut self,
        fullscreen: bool,
        muted_apps: BTreeSet<String>,
    ) -> Vec<NotificationSignal> {
        if !fullscreen {
            self.bypass = false;
        }
        self.fullscreen = fullscreen;
        self.muted_apps = muted_apps;
        self.limit_toasts()
    }

    // Explicit focus sessions can temporarily override a previous opt-out from automatic quiet.
    fn sync_focus(&mut self, started: Option<Instant>) {
        if self.focus_started != started {
            self.focus_started = started;
            self.bypass_focus = false;
        }
    }

    fn dnd(&self) -> bool {
        self.presenting
            || self.manual_dnd
            || (self.fullscreen && !self.bypass)
            || (self.focus_started.is_some() && !self.bypass_focus)
    }

    // Only hide toasts: freeing a slot must never bring back an older one.
    fn limit_toasts(&mut self) -> Vec<NotificationSignal> {
        let mut remaining = if self.dnd() { 0 } else { MAX_TOASTS };
        let mut signals = Vec::new();
        self.rows.retain_mut(|row| {
            if row.visible && remaining > 0 && !self.muted_apps.contains(&row.entry.app_name) {
                remaining -= 1;
                return true;
            }
            row.visible = false;
            if row.entry.transient {
                signals.push(Closed {
                    id: row.entry.key.id,
                    reason: DISCARDED,
                });
                return false;
            }
            true
        });
        signals
    }

    pub fn close(&mut self, id: u32) -> Result<Vec<NotificationSignal>, String> {
        self.take_active(id).ok_or("notification is not active")?;
        Ok(vec![Closed {
            id,
            reason: CLOSED_BY_CLIENT,
        }])
    }

    pub fn command(&mut self, cmd: NotificationCommand) -> Result<Vec<NotificationSignal>, String> {
        use NotificationCommand::*;

        match cmd {
            EnableDnd(duration) => {
                self.dnd_until = duration
                    .map(|d| Instant::now().checked_add(d).ok_or("invalid DND duration"))
                    .transpose()?;
                self.manual_dnd = true;
                self.bypass_focus = false;
                self.bypass = false;
                Ok(self.limit_toasts())
            }
            ToggleDnd => {
                self.dnd_until = None;
                // Toggle what the user sees, not the underlying manual flag.
                self.manual_dnd = !self.dnd();
                self.bypass = self.fullscreen;
                self.bypass_focus = self.focus_started.is_some();
                Ok(self.limit_toasts())
            }
            DismissGroup(keys) => {
                // A replacement may arrive between rendering and clicking.
                let mut out = Vec::new();
                for key in keys {
                    if let Ok(signals) = self.dismiss(key) {
                        out.extend(signals);
                    }
                }
                Ok(out)
            }
            MarkRead => {
                for row in &mut self.rows {
                    row.mark_read();
                }
                Ok(Vec::new())
            }
            Clear => Ok(self
                .rows
                .drain(..)
                .filter_map(|row| row.closed_if_active(DISMISSED))
                .collect()),
            Dismiss(target) => self.dismiss(target),
            Invoke(target, key) => self.invoke(target, key),
            DismissLatest => {
                let row = self
                    .latest_active()
                    .or_else(|| self.rows.front())
                    .ok_or("no notifications to dismiss")?;
                self.dismiss(row.entry.key)
            }
            InvokeLatest => {
                let row = self.latest_active().ok_or("no active notifications")?;
                self.invoke(row.entry.key, "default".into())
            }
        }
    }

    fn latest_active(&self) -> Option<&Row> {
        self.rows.iter().find(|row| row.entry.active)
    }

    fn dismiss(&mut self, target: NotificationKey) -> Result<Vec<NotificationSignal>, String> {
        let row = self
            .rows
            .iter()
            .position(|row| row.entry.key == target)
            .and_then(|index| self.rows.remove(index))
            .ok_or("notification is unavailable")?;
        Ok(row.closed_if_active(DISMISSED).into_iter().collect())
    }

    fn invoke(
        &mut self,
        target: NotificationKey,
        key: String,
    ) -> Result<Vec<NotificationSignal>, String> {
        let (index, row) = self
            .rows
            .iter_mut()
            .enumerate()
            .find(|(_, row)| row.entry.active && row.entry.key == target)
            .ok_or("notification is not active")?;
        if !row.entry.actions.iter().any(|(name, _)| name == &key) {
            return Err("notification action is unavailable".into());
        }
        let id = target.id;
        let mut signals = vec![match &row.agent {
            Some(address) => NotificationSignal::ShowAgent(address.clone()),
            None => ActionInvoked { id, key },
        }];
        if row.entry.resident {
            row.mark_read();
        } else {
            self.rows.remove(index);
            signals.push(Closed {
                id,
                reason: DISMISSED,
            });
        }
        Ok(signals)
    }

    pub fn expire(&mut self, now: Instant) -> Vec<NotificationSignal> {
        if self.dnd_until.is_some_and(|end| end <= now) {
            self.manual_dnd = false;
            self.dnd_until = None;
        }
        let mut signals = Vec::new();
        self.rows.retain_mut(|row| {
            if row.deadline.is_some_and(|deadline| deadline <= now) {
                signals.push(Closed {
                    id: row.entry.key.id,
                    reason: EXPIRED,
                });
                if row.entry.transient {
                    return false;
                }
                row.deadline = None;
                row.visible = false;
                let entry = Arc::make_mut(&mut row.entry);
                entry.active = false;
                entry.actions.clear();
            }
            true
        });
        signals
    }

    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.rows
            .iter()
            .filter_map(|row| row.deadline)
            .chain(self.dnd_until)
            .min()
    }

    #[must_use]
    pub fn snapshot(&self) -> NotificationSnapshot {
        let mut snapshot = NotificationSnapshot {
            available: true,
            dnd: self.dnd(),
            automatic_dnd: self.dnd() && !self.manual_dnd,
            dnd_until: self.dnd_until,
            entries: Vec::with_capacity(self.rows.len()),
            ..Default::default()
        };
        for row in &self.rows {
            snapshot.entries.push(Arc::clone(&row.entry));
            if row.visible {
                snapshot.toasts.push(row.entry.key);
            }
            snapshot.unread += usize::from(row.entry.unread);
        }
        snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_temporarily_supersedes_manual_automatic_quiet_override() {
        let mut store = NotificationStore::default();
        store.set_policy(true, BTreeSet::new());
        store
            .command(NotificationCommand::ToggleDnd)
            .expect("allow");
        let start = Instant::now();
        store.sync_focus(Some(start));
        assert!(store.dnd());
        store.sync_focus(None);
        assert!(!store.dnd());
        store.sync_focus(Some(start));
        store
            .command(NotificationCommand::ToggleDnd)
            .expect("allow");
        store.sync_focus(Some(start));
        assert!(!store.dnd());
        store.sync_focus(Some(start + Duration::from_secs(1)));
        assert!(store.dnd());
    }

    #[test]
    fn presentation_never_replays_cards_or_overrides_manual_dnd() {
        let mut store = NotificationStore::default();
        let now = Instant::now();
        store.notify(NotificationRequest::default(), now);
        store.presenting = true;
        store.set_policy(false, BTreeSet::new());
        store.notify(NotificationRequest::default(), now);
        assert!(store.snapshot().dnd && store.snapshot().toasts.is_empty());
        store.presenting = false;
        store.set_policy(false, BTreeSet::new());
        assert!(!store.snapshot().dnd && store.snapshot().toasts.is_empty());
        assert_eq!(store.snapshot().unread, 2);
        store
            .command(NotificationCommand::ToggleDnd)
            .expect("quiet");
        store.presenting = true;
        store.set_policy(false, BTreeSet::new());
        store.presenting = false;
        assert!(store.snapshot().dnd);
    }

    #[test]
    fn id_wrap_skips_zero_archives_and_active_rows() {
        let mut store = NotificationStore::default();
        let now = Instant::now();
        store.notify(
            NotificationRequest {
                expire_timeout: 1,
                ..Default::default()
            },
            now,
        );
        store.notify(NotificationRequest::default(), now);
        let later = now + Duration::from_millis(1);
        assert_eq!(
            store.expire(later),
            [Closed {
                id: 1,
                reason: EXPIRED
            }]
        );
        store.last_id = u32::MAX - 1;
        assert_eq!(
            store.notify(NotificationRequest::default(), later),
            (u32::MAX, vec![])
        );
        assert_eq!(
            store.notify(NotificationRequest::default(), later),
            (3, vec![])
        );
    }
}
