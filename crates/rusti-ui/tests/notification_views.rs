use rusti_services::notifications::{NotificationCommand, NotificationRequest, NotificationStore};
use rusti_ui::notifications::{badge, history, invoke, plain, toasts};
use std::time::{Duration, Instant};

fn sample(summary: &str) -> NotificationRequest {
    NotificationRequest {
        summary: summary.into(),
        expire_timeout: 100,
        actions: vec![
            "default".into(),
            "Open".into(),
            "key/2".into(),
            "More".into(),
        ],
        ..Default::default()
    }
}

#[test]
fn transient_only_in_toasts() {
    let mut store = NotificationStore::default();
    store.notify(
        NotificationRequest {
            transient: true,
            ..sample("temporary")
        },
        Instant::now(),
    );
    let s = store.snapshot();
    assert_eq!(history(&s).count(), 0);
    let card = toasts(&s).next().expect("temporary toast");
    assert_eq!(
        invoke(card, "key/2"),
        Some(NotificationCommand::Invoke(card.key, "key/2".into()))
    );
    assert!(invoke(card, "missing").is_none());
}

#[test]
fn history_renders_newest_first_without_expired_actions() {
    let mut store = NotificationStore::default();
    let now = Instant::now();
    store.notify(sample("old"), now);
    store.expire(now + Duration::from_secs(1));
    store.notify(sample("new"), now + Duration::from_secs(2));
    let s = store.snapshot();
    let rows: Vec<_> = history(&s).collect();
    assert_eq!(rows[0].summary, "new");
    assert_eq!(rows[1].summary, "old");
    assert!(invoke(rows[0], "default").is_some());
    assert!(invoke(rows[1], "default").is_none());
    assert_eq!(toasts(&s).count(), 1);
}

#[test]
fn badge_is_width_bounded_and_dnd_visible() {
    let mut s = rusti_services::notifications::NotificationSnapshot::default();
    assert!(badge(&s).is_none());
    s.available = true;
    for (count, label) in [(0, "0"), (9, "9"), (10, "9+"), (usize::MAX, "9+")] {
        s.unread = count;
        assert_eq!(badge(&s).as_deref(), Some(label));
    }
    s.dnd = true;
    assert_eq!(badge(&s).as_deref(), Some("–"));
}

#[test]
fn stale_keys_cannot_invoke_replacements() {
    let mut store = NotificationStore::default();
    let now = Instant::now();
    let (id, _) = store.notify(sample("old"), now);
    let old = store.snapshot();
    let command = invoke(toasts(&old).next().expect("toast"), "default").expect("default");
    store.notify(
        NotificationRequest {
            replaces_id: id,
            ..sample("new")
        },
        now,
    );
    assert!(store.command(command).is_err());
    assert_eq!(store.snapshot().entries[0].summary, "new");
}

#[test]
fn hostile_text_stays_plain_and_limited() {
    assert_eq!(plain("<b>hi</b>\n\t&amp;\u{202e}a", 24), "<b>hi</b> &amp;a");
    assert_eq!(plain(&"🎵".repeat(500), 5), "🎵🎵🎵🎵🎵");
}

#[test]
fn toast_refreshes_after_read_without_a_new_revision() {
    let mut store = NotificationStore::default();
    store.notify(sample("visible"), Instant::now());
    let before = store.snapshot();
    store
        .command(NotificationCommand::MarkRead)
        .expect("mark read");
    let after = store.snapshot();
    assert_eq!(before.toasts, after.toasts);
    use rusti_ui::notifications::toast_state;
    assert_ne!(toast_state(&before), toast_state(&after));
    assert_eq!(toast_state(&after), toast_state(&store.snapshot()));
}

#[test]
fn history_groups_newest_app_first_without_retargeting_actions() {
    use rusti_ui::notifications::groups;
    let mut store = NotificationStore::default();
    for (app, summary) in [
        ("A", "old"),
        ("B", "other"),
        ("A", "new"),
        ("C", "transient"),
    ] {
        store.notify(
            NotificationRequest {
                app_name: app.into(),
                transient: app == "C",
                ..sample(summary)
            },
            Instant::now(),
        );
    }
    let s = store.snapshot();
    let grouped = groups(&s);
    assert_eq!(grouped.len(), 2);
    assert_eq!(
        grouped[0]
            .iter()
            .map(|e| e.summary.as_str())
            .collect::<Vec<_>>(),
        ["new", "old"]
    );
    assert_eq!(grouped[1][0].app_name, "B");
    assert_eq!(
        invoke(grouped[0][1], "key/2"),
        Some(NotificationCommand::Invoke(
            s.entries[3].key,
            "key/2".into()
        ))
    );
    assert_eq!(s.unread, 3);
}

#[test]
fn fullscreen_uses_global_focus_not_workspace_memory_or_maximize() {
    use rusti_ui::notifications::focused_fullscreen;
    use rusti_umbriel::{CompositorState, UmbrielEvent, Window, Workspace};
    let mut state = CompositorState::default();
    let focus = |id: &str| {
        UmbrielEvent::Workspaces(vec![Workspace {
            id: id.into(),
            focused: true,
            ..Default::default()
        }])
    };
    state.apply_event(UmbrielEvent::Windows(vec![
        Window {
            workspace: "other".into(),
            focused: true,
            visible: true,
            fullscreen: true,
            ..Default::default()
        },
        Window {
            workspace: "normal".into(),
            focused: true,
            visible: true,
            maximized: true,
            ..Default::default()
        },
        Window {
            workspace: "hidden".into(),
            focused: true,
            fullscreen: true,
            ..Default::default()
        },
    ]));
    for id in ["normal", "hidden", "empty"] {
        state.apply_event(focus(id));
        assert!(!focused_fullscreen(&state));
    }
    state.apply_event(focus("other"));
    assert!(focused_fullscreen(&state));
}
