use std::sync::Arc;
use std::time::{Duration, Instant};

use rusti_services::notifications::{
    NotificationCommand::*, NotificationRequest, NotificationSignal::*, NotificationSnapshot,
    NotificationStore,
};

fn timed(ms: i32) -> NotificationRequest {
    NotificationRequest {
        expire_timeout: ms,
        ..Default::default()
    }
}

#[test]
fn ids_replace_without_duplicate_or_stale_expiry() {
    let t0 = Instant::now();
    let mut store = NotificationStore::default();
    assert!(!NotificationSnapshot::default().available);
    assert_eq!(
        store.snapshot(),
        NotificationSnapshot {
            available: true,
            ..Default::default()
        }
    );
    assert_eq!(store.next_deadline(), None);
    assert_eq!(store.notify(timed(200), t0), (1, vec![]));
    let original = store.snapshot();
    assert_eq!(store.next_deadline(), Some(t0 + Duration::from_millis(200)));

    let replacement = NotificationRequest {
        replaces_id: 1,
        summary: "Updated".into(),
        actions: vec!["open".into(), "Open".into()],
        ..timed(200)
    };
    assert_eq!(
        store.notify(replacement, t0 + Duration::from_millis(100)),
        (1, vec![])
    );
    let updated = store.snapshot();
    assert_eq!(updated.entries.len(), 1);
    let entry = &updated.entries[0];
    assert_eq!(entry.key.id, 1);
    assert_ne!(entry.key.revision, original.entries[0].key.revision);
    assert_eq!(entry.summary, "Updated");
    assert_eq!(updated.toasts, [entry.key]);
    assert_eq!(store.next_deadline(), Some(t0 + Duration::from_millis(300)));
    assert!(store.expire(t0 + Duration::from_millis(200)).is_empty());
    assert!(Arc::ptr_eq(entry, &store.snapshot().entries[0]));
    assert_eq!(
        store.expire(t0 + Duration::from_millis(300)),
        [Closed { id: 1, reason: 1 }]
    );
    assert_eq!(store.next_deadline(), None);
    let archive = store.snapshot();
    assert!(archive.toasts.is_empty());
    assert!(!archive.entries[0].active);
    assert!(archive.entries[0].actions.is_empty());
    assert!(entry.active);
    assert_eq!(entry.actions.len(), 1);
    assert!(store.expire(t0 + Duration::from_secs(1)).is_empty());
    assert!(store.command(Invoke(entry.key, "open".into())).is_err());
    assert!(store.close(1).is_err());
    assert_eq!(store.snapshot(), archive);

    let now = t0 + Duration::from_secs(1);
    for (replaces_id, id) in [(1, 2), (999, 3)] {
        let request = NotificationRequest {
            replaces_id,
            ..Default::default()
        };
        assert_eq!(store.notify(request, now), (id, vec![]));
    }
    assert_eq!(store.snapshot().entries.len(), 3);
    assert_eq!(store.close(2), Ok(vec![Closed { id: 2, reason: 3 }]));
    assert!(store.close(2).is_err());
    assert_eq!(store.snapshot().entries.len(), 2);
}

#[test]
fn deadlines_and_close_reasons() {
    let now = Instant::now();
    let default = NotificationRequest::default();
    assert_eq!((default.urgency, default.expire_timeout), (1, -1));
    for (urgency, timeout, normalized, ms) in [
        (0, -1, 0, Some(3000)),
        (1, -1, 1, Some(5000)),
        (2, -1, 2, None),
        (0, 0, 0, None),
        (2, 45, 2, Some(45)),
        (0, -2, 0, Some(3000)),
        (255, -1, 1, Some(5000)),
    ] {
        let mut store = NotificationStore::default();
        let request = NotificationRequest {
            urgency,
            ..timed(timeout)
        };
        assert_eq!(store.notify(request, now), (1, vec![]));
        assert_eq!(store.snapshot().entries[0].urgency, normalized);
        assert_eq!(
            store.next_deadline(),
            ms.map(|n| now + Duration::from_millis(n))
        );
        assert_eq!(store.close(1), Ok(vec![Closed { id: 1, reason: 3 }]));
        assert!(store.snapshot().entries.is_empty());
        assert_eq!(store.next_deadline(), None);
        assert!(store.expire(now + Duration::from_secs(10)).is_empty());
    }

    let mut store = NotificationStore::default();
    store.notify(timed(5), now);
    store.notify(timed(20), now);
    store.notify(timed(0), now);
    assert_eq!(store.next_deadline(), Some(now + Duration::from_millis(5)));
    assert_eq!(
        store.expire(now + Duration::from_millis(10)),
        [Closed { id: 1, reason: 1 }]
    );
    assert_eq!(store.next_deadline(), Some(now + Duration::from_millis(20)));
    assert_eq!(
        store.expire(now + Duration::from_secs(1)),
        [Closed { id: 2, reason: 1 }]
    );
    assert_eq!(store.next_deadline(), None);
}

#[test]
fn replacement_never_revives_stale_actions() {
    let now = Instant::now();
    let mut store = NotificationStore::default();
    let request = NotificationRequest {
        actions: vec!["old".into(), "Old".into()],
        ..Default::default()
    };
    store.notify(request, now);
    let stale = store.snapshot().entries[0].key;
    store.notify(timed(0), now);
    let updated = NotificationRequest {
        replaces_id: 1,
        actions: vec!["new".into(), "New".into()],
        ..Default::default()
    };
    assert_eq!(store.notify(updated, now), (1, vec![]));
    let snapshot = store.snapshot();
    let key = snapshot.entries[0].key;
    assert_eq!(key.id, 1);
    assert_eq!(snapshot.entries[1].key.id, 2);
    assert!(store.command(Invoke(stale, "new".into())).is_err());
    assert!(store.command(Invoke(key, "old".into())).is_err());
    assert_eq!(store.snapshot(), snapshot);
    assert_eq!(
        store.command(Invoke(key, "new".into())),
        Ok(vec![
            ActionInvoked {
                id: 1,
                key: "new".into()
            },
            Closed { id: 1, reason: 2 },
        ])
    );
}

#[test]
fn a_resident_action_marks_read_without_closing() {
    let mut store = NotificationStore::default();
    let now = Instant::now();
    let request = NotificationRequest {
        resident: true,
        actions: vec!["reply".into(), "Reply".into()],
        ..timed(750)
    };
    store.notify(request, now);
    let before = store.snapshot();
    let key = before.entries[0].key;
    assert_eq!(
        store.command(Invoke(key, "reply".into())),
        Ok(vec![ActionInvoked {
            id: 1,
            key: "reply".into()
        },])
    );
    assert!(before.entries[0].unread);
    assert!(store.snapshot().entries[0].active);
    assert_eq!(store.snapshot().unread, 0);
    assert_eq!(
        store.next_deadline(),
        Some(now + Duration::from_millis(750))
    );
}

fn transient(ms: i32) -> NotificationRequest {
    NotificationRequest {
        transient: true,
        ..timed(ms)
    }
}

fn toast_ids(store: &NotificationStore) -> Vec<u32> {
    store.snapshot().toasts.iter().map(|key| key.id).collect()
}

#[test]
fn displaced_toasts_never_replay_or_leave_hidden_transients() {
    let mut store = NotificationStore::default();
    let now = Instant::now();
    store.notify(timed(0), now);
    store.notify(transient(100), now);
    store.notify(timed(0), now);
    assert_eq!(store.notify(timed(0), now), (4, vec![]));
    assert_eq!(toast_ids(&store), [4, 3, 2]);
    assert_eq!(
        store.notify(timed(0), now),
        (5, vec![Closed { id: 2, reason: 4 }])
    );
    assert_eq!(toast_ids(&store), [5, 4, 3]);
    assert_eq!(store.snapshot().entries.len(), 4);
    assert_eq!(store.snapshot().unread, 4);
    assert_eq!(store.next_deadline(), None);
    assert!(store.close(2).is_err());
    assert!(store.expire(now + Duration::from_secs(1)).is_empty());
    assert_eq!(store.close(4), Ok(vec![Closed { id: 4, reason: 3 }]));
    assert_eq!(toast_ids(&store), [5, 3]);
}

#[test]
fn expiring_a_transient_leaves_no_archive() {
    let mut store = NotificationStore::default();
    let now = Instant::now();
    store.notify(transient(50), now);
    let snapshot = store.snapshot();
    assert_eq!(snapshot.unread, 0);
    assert!(snapshot.entries[0].transient);
    assert_eq!(snapshot.toasts, [snapshot.entries[0].key]);
    assert_eq!(
        store.expire(now + Duration::from_millis(50)),
        [Closed { id: 1, reason: 1 }]
    );
    assert!(store.snapshot().entries.is_empty());
    assert!(store.close(1).is_err());
}

#[test]
fn dnd_suppresses_without_replaying_and_keeps_history() {
    let mut store = NotificationStore::default();
    let now = Instant::now();
    store.notify(timed(0), now);
    store.notify(transient(0), now);
    assert_eq!(
        store.command(ToggleDnd),
        Ok(vec![Closed { id: 2, reason: 4 }])
    );
    let silent = store.snapshot();
    assert!(silent.dnd);
    assert!(silent.toasts.is_empty());
    assert_eq!(silent.entries.len(), 1);
    assert_eq!(
        store.notify(transient(100), now),
        (3, vec![Closed { id: 3, reason: 4 }])
    );
    assert_eq!(store.snapshot(), silent);
    assert_eq!(store.notify(timed(50), now), (4, vec![]));
    assert!(store.snapshot().toasts.is_empty());
    assert_eq!(store.snapshot().unread, 2);
    assert_eq!(store.command(ToggleDnd), Ok(vec![]));
    assert!(!store.snapshot().dnd);
    assert!(store.snapshot().toasts.is_empty());
    assert_eq!(
        store.expire(now + Duration::from_millis(50)),
        [Closed { id: 4, reason: 1 }]
    );
    let archive = store.snapshot();
    assert_eq!(archive.unread, 2);
    assert!(!archive.entries[0].active);
    assert_eq!(store.command(MarkRead), Ok(vec![]));
    let read = store.snapshot();
    assert_eq!(read.unread, 0);
    assert!(read.entries.iter().all(|entry| !entry.unread));
    assert_eq!(store.command(MarkRead), Ok(vec![]));
    assert!(Arc::ptr_eq(&read.entries[0], &store.snapshot().entries[0]));
    let replacement = NotificationRequest {
        replaces_id: 1,
        ..timed(0)
    };
    assert_eq!(
        store.notify(replacement, now + Duration::from_millis(50)),
        (1, vec![])
    );
    assert_eq!(store.snapshot().unread, 1);
    assert_eq!(toast_ids(&store), [1]);
    assert!(store.command(Dismiss(read.entries[1].key)).is_err());
    assert_eq!(store.command(Dismiss(read.entries[0].key)), Ok(vec![]));
    assert_eq!(store.snapshot().entries.len(), 1);
}

#[test]
fn actions_are_validated_and_ordered() {
    let mut store = NotificationStore::default();
    let now = Instant::now();
    let older = NotificationRequest {
        actions: ["reply", "Reply", "default", "Open"]
            .map(String::from)
            .into(),
        ..timed(0)
    };
    let newer = NotificationRequest {
        actions: vec!["reply".into(), "Reply".into()],
        ..timed(0)
    };
    store.notify(older, now);
    store.notify(newer, now);
    let before = store.snapshot();
    let key = before.entries[0].key;
    assert!(store.command(InvokeLatest).is_err());
    let error = store
        .command(Invoke(key, "private payload".into()))
        .expect_err("unadvertised action");
    assert!(!error.contains("private payload"));
    assert_eq!(store.snapshot(), before);
    assert_eq!(
        store.command(Invoke(key, "reply".into())),
        Ok(vec![
            ActionInvoked {
                id: 2,
                key: "reply".into()
            },
            Closed { id: 2, reason: 2 },
        ])
    );
    assert!(store.command(Dismiss(key)).is_err());
    store.notify(timed(10), now);
    assert_eq!(
        store.expire(now + Duration::from_millis(10)),
        [Closed { id: 3, reason: 1 }]
    );
    assert_eq!(
        store.command(InvokeLatest),
        Ok(vec![
            ActionInvoked {
                id: 1,
                key: "default".into()
            },
            Closed { id: 1, reason: 2 },
        ])
    );
    assert!(store.command(InvokeLatest).is_err());
    assert_eq!(store.snapshot().entries.len(), 1);
    assert_eq!(store.snapshot().entries[0].key.id, 3);
}

#[test]
fn transient_and_clear_have_exact_lifetimes() {
    let mut store = NotificationStore::default();
    let now = Instant::now();
    store.notify(transient(0), now);
    assert_eq!(store.close(1), Ok(vec![Closed { id: 1, reason: 3 }]));
    store.notify(timed(0), now);
    let active = store.snapshot().entries[0].key;
    assert_eq!(
        store.command(Dismiss(active)),
        Ok(vec![Closed { id: 2, reason: 2 }])
    );
    store.notify(timed(0), now);
    store.notify(timed(50), now);
    store.notify(transient(0), now);
    assert_eq!(
        store.expire(now + Duration::from_millis(50)),
        [Closed { id: 4, reason: 1 }]
    );
    assert_eq!(store.snapshot().unread, 2);
    assert_eq!(
        store.command(Clear),
        Ok(vec![
            Closed { id: 5, reason: 2 },
            Closed { id: 3, reason: 2 },
        ])
    );
    assert!(store.snapshot().entries.is_empty());
    assert!(store.snapshot().toasts.is_empty());
    assert_eq!(store.snapshot().unread, 0);
    assert_eq!(store.command(Clear), Ok(vec![]));
    assert!(store.command(DismissLatest).is_err());
    assert!(store.command(InvokeLatest).is_err());
}

#[test]
fn dismiss_latest_prefers_an_active_notification_then_the_newest_archive() {
    let mut store = NotificationStore::default();
    let now = Instant::now();
    store.notify(timed(5), now);
    store.notify(timed(0), now);
    store.notify(timed(10), now);
    assert_eq!(store.expire(now + Duration::from_millis(10)).len(), 2);
    assert_eq!(
        store.command(DismissLatest),
        Ok(vec![Closed { id: 2, reason: 2 }])
    );
    assert_eq!(store.command(DismissLatest), Ok(vec![]));
    assert_eq!(store.snapshot().entries.len(), 1);
    assert_eq!(store.snapshot().entries[0].key.id, 1);
}

#[test]
fn flood_bounds_history_and_drops_oldest() {
    let mut store = NotificationStore::default();
    let start = Instant::now();
    store.notify(timed(10), start);
    let now = start + Duration::from_millis(10);
    assert_eq!(store.expire(now), [Closed { id: 1, reason: 1 }]);
    for id in 2..=50 {
        assert_eq!(store.notify(timed(0), now), (id, vec![]));
    }
    let full = store.snapshot();
    assert_eq!(full.entries.len(), 50);
    assert_eq!(store.notify(transient(0), now), (51, vec![]));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.entries.len(), 50);
    assert_eq!(snapshot.unread, 49);
    assert_eq!(snapshot.entries[49].key.id, 2);
    assert!(Arc::ptr_eq(&snapshot.entries[1], &full.entries[0]));
    assert_eq!(
        store.notify(timed(0), now),
        (52, vec![Closed { id: 2, reason: 4 }])
    );
    assert!(store.close(2).is_err());
    assert_eq!(
        store.command(ToggleDnd),
        Ok(vec![Closed { id: 51, reason: 4 }])
    );
    assert_eq!(store.notify(timed(0), now), (53, vec![]));
    let silent = store.snapshot();
    assert_eq!(
        store.notify(transient(0), now),
        (54, vec![Closed { id: 54, reason: 4 }])
    );
    assert_eq!(store.snapshot(), silent);
    for (id, evicted) in (55..=100).zip(3..=48) {
        let (assigned, signals) = store.notify(timed(0), now);
        assert_eq!(assigned, id);
        assert_eq!(
            signals,
            [Closed {
                id: evicted,
                reason: 4
            }]
        );
    }
    let latest = store.snapshot();
    assert_eq!(latest.entries.len(), 50);
    assert_eq!(latest.entries[0].key.id, 100);
    assert_eq!(latest.entries[49].key.id, 49);
    assert_eq!(latest.unread, 50);
    assert_eq!(store.command(Clear).expect("clear active rows").len(), 50);
    assert_eq!(store.command(Clear), Ok(vec![]));
}

#[test]
fn bounded_plain_text_and_action_pairs() {
    let mut store = NotificationStore::default();
    let now = Instant::now();
    let mut key = String::with_capacity(65_536);
    key.push_str("default");
    let request = NotificationRequest {
        app_name: "€".repeat(500),
        app_icon: "/tmp/image.png".into(),
        summary: "€".repeat(500),
        body: "€".repeat(10_000),
        actions: vec![
            String::new(),
            "Invalid".into(),
            "k".repeat(129),
            "Too long".into(),
            key,
            "€".repeat(1000),
            "default".into(),
            "Duplicate".into(),
            "k".repeat(128),
            "At limit".into(),
            "dangling".into(),
        ],
        ..Default::default()
    };
    store.notify(request, now);
    let snapshot = store.snapshot();
    let entry = &snapshot.entries[0];
    assert_eq!(entry.app_name, "€".repeat(42));
    assert!(entry.app_icon.is_empty());
    assert_eq!(entry.summary, "€".repeat(85));
    assert_eq!(entry.body, "€".repeat(1365));
    assert!(entry.app_name.capacity() <= 128);
    assert!(entry.summary.capacity() <= 256);
    assert!(entry.body.capacity() <= 4096);
    assert_eq!(
        entry.actions,
        [
            ("default".into(), "€".repeat(42)),
            ("k".repeat(128), "At limit".into()),
        ]
    );
    assert!(entry.actions[0].0.capacity() <= 128);
    assert!(entry.actions[0].1.capacity() <= 128);
    assert!(store.command(Invoke(entry.key, "k".repeat(129))).is_err());
}

#[test]
fn only_the_first_eight_valid_actions_are_invokable() {
    let mut store = NotificationStore::default();
    let mut actions = Vec::with_capacity(10_000);
    actions.extend(["".into(), "Ignored".into()]);
    for key in ["a", "b", "b", "c", "d", "e", "f", "g", "h", "default"] {
        actions.extend([key.into(), "Action".into()]);
    }
    let request = NotificationRequest {
        actions,
        ..Default::default()
    };
    store.notify(request, Instant::now());
    let snapshot = store.snapshot();
    let entry = &snapshot.entries[0];
    assert_eq!(entry.actions.len(), 8);
    assert_eq!(entry.actions[7].0, "h");
    assert!(entry.actions.capacity() <= 8);
    assert!(store.command(InvokeLatest).is_err());
    assert_eq!(store.snapshot(), snapshot);
}

#[test]
fn icons_are_theme_names_only_and_text_stays_plain() {
    let mut store = NotificationStore::default();
    let now = Instant::now();
    for invalid in [
        "file:///icon".into(),
        "../icon".into(),
        ".".into(),
        "..".into(),
        "a b".into(),
        "☀".into(),
        "a".repeat(129),
    ] {
        store.notify(
            NotificationRequest {
                app_icon: invalid,
                ..Default::default()
            },
            now,
        );
        assert!(store.snapshot().entries[0].app_icon.is_empty());
    }
    let mut icon = String::with_capacity(50_000);
    icon.push_str("App_2.symbolic-");
    icon.push_str(&"a".repeat(113));
    let name = icon.clone();
    let mut summary = String::with_capacity(50_000);
    summary.push_str("<b>Plain text & symbols</b>");
    store.notify(
        NotificationRequest {
            app_icon: icon,
            summary,
            ..Default::default()
        },
        now,
    );
    let snapshot = store.snapshot();
    let entry = &snapshot.entries[0];
    assert_eq!(entry.app_icon, name);
    assert!(entry.app_icon.capacity() <= 128);
    assert_eq!(entry.summary, "<b>Plain text & symbols</b>");
    assert!(entry.summary.capacity() <= 256);
}

#[test]
fn timed_dnd_reschedules_cancels_and_restores_fullscreen_without_replay() {
    let mut store = NotificationStore::default();
    let short = EnableDnd(Some(Duration::from_secs(60)));
    store.command(short.clone()).expect("timed DND");
    let first = store
        .next_deadline()
        .expect("deadline without notifications");
    store
        .command(EnableDnd(Some(Duration::from_secs(900))))
        .expect("extend");
    store.expire(first);
    assert!(store.snapshot().dnd);
    store.notify(timed(0), Instant::now());
    let end = store.snapshot().dnd_until.expect("extended");
    store.expire(end);
    assert!(!store.snapshot().dnd);
    assert!(store.snapshot().toasts.is_empty());
    store.set_policy(true, Default::default());
    store.command(short.clone()).expect("override auto");
    assert!(!store.snapshot().automatic_dnd);
    store.expire(store.next_deadline().expect("deadline"));
    assert!(store.snapshot().automatic_dnd);
    store.set_policy(false, Default::default());
    store.command(short.clone()).expect("timed");
    store.command(EnableDnd(None)).expect("indefinite");
    assert!(store.snapshot().dnd && store.next_deadline().is_none());
    store.command(short).expect("timed");
    store.command(ToggleDnd).expect("cancel");
    assert!(!store.snapshot().dnd && store.next_deadline().is_none());
}

#[test]
fn fullscreen_respects_manual_toggles_and_never_replays() {
    let mut store = NotificationStore::default();
    let now = Instant::now();
    store.notify(timed(0), now);
    store.set_policy(true, Default::default());
    assert!(store.snapshot().automatic_dnd && store.snapshot().dnd);
    assert!(store.snapshot().toasts.is_empty());
    store.notify(timed(0), now);
    store.command(ToggleDnd).expect("toggle DND");
    store.set_policy(true, Default::default());
    assert!(!store.snapshot().dnd);
    store.set_policy(false, Default::default());
    assert!(store.snapshot().toasts.is_empty());
    assert_eq!(store.snapshot().unread, 2);
    store.command(ToggleDnd).expect("toggle DND");
    store.set_policy(true, Default::default());
    assert!(!store.snapshot().automatic_dnd);
    store.set_policy(false, Default::default());
    assert!(store.snapshot().dnd);
    store.set_policy(true, Default::default());
    store.command(ToggleDnd).expect("toggle DND");
    store.set_policy(false, Default::default());
    assert!(!store.snapshot().dnd);
}

#[test]
fn mute_only_matching_cards_keep_revisions_and_discard_transients() {
    let mut store = NotificationStore::default();
    let now = Instant::now();
    let app = |s: &str| NotificationRequest {
        app_name: s.into(),
        ..timed(0)
    };
    let (a, _) = store.notify(app("Mail"), now);
    let (b, _) = store.notify(app("mail"), now);
    let old = store.snapshot().entries[1].key;
    assert!(store.set_policy(false, ["Mail".into()].into()).is_empty());
    assert_eq!(store.snapshot().toasts[0].id, b);
    let (id, signals) = store.notify(
        NotificationRequest {
            transient: true,
            ..app("Mail")
        },
        now,
    );
    assert_eq!(signals, [Closed { id, reason: 4 }]);
    assert_eq!(
        store
            .notify(
                NotificationRequest {
                    replaces_id: a,
                    ..app("Mail")
                },
                now
            )
            .0,
        a
    );
    assert!(store.command(Dismiss(old)).is_err());
    store.set_policy(false, Default::default());
    let snap = store.snapshot();
    assert_eq!(snap.toasts.len(), 1);
    assert_eq!(snap.unread, 2);
    assert_eq!(snap.entries[0].key.id, a);
}

#[test]
fn dismiss_group_leaves_replacements_and_new_arrivals_alone() {
    let mut store = NotificationStore::default();
    let t = Instant::now();
    store.notify(timed(0), t);
    store.notify(timed(0), t);
    let shown = store.snapshot().entries.iter().map(|e| e.key).collect();
    store.notify(
        NotificationRequest {
            replaces_id: 1,
            ..timed(0)
        },
        t,
    );
    store.notify(timed(0), t);
    assert_eq!(
        store.command(DismissGroup(shown)).expect("group"),
        vec![Closed { id: 2, reason: 2 }]
    );
    assert_eq!(store.snapshot().unread, 2);
    assert_eq!(store.snapshot().entries[0].key.id, 3);
}

#[test]
fn critical_unread_survives_ordinary_flood_until_marked() {
    let mut store = NotificationStore::default();
    let t = Instant::now();
    store.notify(
        NotificationRequest {
            urgency: 2,
            ..timed(0)
        },
        t,
    );
    for _ in 0..60 {
        store.notify(timed(0), t);
    }
    assert_eq!(store.snapshot().entries.last().expect("oldest").key.id, 1);
    store.command(MarkRead).expect("read");
    store.notify(timed(0), t);
    assert_eq!(store.snapshot().unread, 1);
    assert!(!store.snapshot().entries.iter().any(|e| e.key.id == 1));
}
