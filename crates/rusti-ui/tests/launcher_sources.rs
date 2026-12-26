use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusti_core::config::ProjectShortcutConfig;
use rusti_core::control::LauncherMode;
use rusti_ui::launcher::model::{self, Target};
use rusti_ui::launcher::sources::{
    AcceptOutcome, SearchCoordinator, SystemAction, calc_items, emoji_items, evaluate_expression,
    evaluate_unit_conversion, project_items, project_spawn_action, system_action_items,
};
use rusti_umbriel::UmbrielAction;
use tempfile::tempdir;
use tokio::sync::Notify;

#[test]
fn arithmetic_evaluator_handles_precedence_functions_constants_and_rejects_invalid_or_shell_input()
{
    let approx = |expr: &str, expected: f64| {
        let got = evaluate_expression(expr).unwrap_or_else(|| panic!("expected value for {expr}"));
        assert!(
            (got - expected).abs() < 1e-9,
            "{expr}: expected {expected}, got {got}"
        );
    };

    approx("2 + 3 * 4", 14.0);
    approx("(2 + 3) * 4", 20.0);
    approx("-2^2", -4.0);
    approx("(-2)^2", 4.0);
    approx("2^-3", 0.125);
    approx("2^3^2", 512.0);
    approx("17 % 5", 2.0);
    approx("1.5e3 + 250", 1750.0);
    approx("sqrt(81) + abs(-7.5)", 16.5);
    approx("floor(3.9) + ceil(3.1) + round(3.5)", 11.0);
    approx("log10(1000) + ln(e)", 4.0);
    approx("sin(0) + cos(0)", 1.0);
    approx("pi * 2", std::f64::consts::TAU);
    // Moderate real-world nesting (6+ levels) must succeed under MAX_PARSE_DEPTH = 32.
    approx("round(((1 + (2 * (3 + (4 - 5)))) / 6))", 1.0);
    approx(&format!("{}42{}", "(".repeat(12), ")".repeat(12)), 42.0);

    // Leading `/` literal escape works in Calc mode, while control chars are rejected.
    let escaped = calc_items("/12 * 4");
    assert_eq!(escaped.len(), 1);
    assert!(escaped[0].target == Target::CopyText("48".into()));
    assert!(calc_items("2 + 2\n").is_empty());

    // Invalid arithmetic, overflow, division by zero, excessive depth/length, and hostile shell input.
    let deep = format!("{}1{}", "(".repeat(40), ")".repeat(40));
    let long = "1+".repeat(140) + "1";
    for bad in [
        "",
        "   ",
        "1 / 0",
        "5 % 0",
        "sqrt(-1)",
        "10^400",
        "2 +",
        "(1 + 2",
        "unknown(5)",
        "$(rm -rf /)",
        "`whoami`",
        "1; id",
        "sh -c whoami",
        &deep,
        &long,
    ] {
        assert!(
            evaluate_expression(bad).is_none(),
            "expression should be rejected: {bad}"
        );
        assert!(
            calc_items(bad).is_empty(),
            "calc_items must return empty for invalid/hostile input: {bad}"
        );
    }
}

#[test]
fn unit_conversions_cover_all_categories_and_reject_incompatible_units() {
    let cases = [
        ("10 km to mi", "6.2137119224 mi", "10 km = 6.2137119224 mi"),
        ("100cm in m", "1 m", "100 cm = 1 m"),
        ("1.5e3km to m", "1500000 m", "1500 km = 1500000 m"),
        ("12 in -> ft", "1 ft", "12 in = 1 ft"),
        ("16 oz to lb", "1 lb", "16 oz = 1 lb"),
        ("0 c to f", "32 °F", "0 °C = 32 °F"),
        ("32 f in c", "0 °C", "32 °F = 0 °C"),
        ("-40 f to c", "-40 °C", "-40 °F = -40 °C"),
        ("100 c -> k", "373.15 K", "100 °C = 373.15 K"),
        ("273.15 k in c", "0 °C", "273.15 K = 0 °C"),
        ("1024 MiB to GiB", "1 GiB", "1024 MiB = 1 GiB"),
        ("1000 KB in MB", "1 MB", "1000 KB = 1 MB"),
        ("2 h to min", "120 min", "2 h = 120 min"),
        ("500 mL in L", "0.5 L", "500 mL = 0.5 L"),
        ("8 fl oz to cup", "1 cup", "8 fl oz = 1 cup"),
        ("1 cup to fl oz", "8 fl oz", "1 cup = 8 fl oz"),
        ("36 km/h to m/s", "10 m/s", "36 km/h = 10 m/s"),
    ];

    for (query, expected_formatted, expected_summary) in cases {
        let conv = evaluate_unit_conversion(query)
            .unwrap_or_else(|| panic!("expected conversion for {query}"));
        assert_eq!(conv.formatted, expected_formatted, "query: {query}");
        assert_eq!(conv.copy_value, expected_formatted, "query: {query}");
        assert_eq!(conv.summary, expected_summary, "query: {query}");

        let items = calc_items(query);
        assert_eq!(items.len(), 1);
        assert!(
            matches!(&items[0].target, Target::CopyText(v) if v == expected_formatted),
            "calc_items must emit CopyText only, never executable targets"
        );
    }

    for invalid in [
        "10 km to kg",
        "5 C in L",
        "100 m/s to h",
        "NaN km to mi",
        "inf km to mi",
        "10 foo to bar",
        "10 km ; id",
    ] {
        assert!(
            evaluate_unit_conversion(invalid).is_none(),
            "invalid conversion must fail: {invalid}"
        );
    }
}

#[test]
fn emoji_catalog_is_searchable_and_targets_copy_text_only() {
    let items = emoji_items();
    assert!(items.len() >= 60);
    for item in &items {
        assert!(
            matches!(&item.target, Target::CopyText(s) if !s.is_empty()),
            "emoji item must only copy glyph text"
        );
    }

    let rocket_hits = model::matches(&items, "rocket");
    assert!(!rocket_hits.is_empty());
    assert!(items[rocket_hits[0]].target == Target::CopyText("🚀".into()));

    let rust_hits = model::matches(&items, "ferris");
    assert!(!rust_hits.is_empty());
    assert!(items[rust_hits[0]].target == Target::CopyText("🦀".into()));
}

#[test]
fn project_shortcuts_quote_all_arguments_and_reject_symlinks_and_arbitrary_input() {
    let dir = tempdir().expect("tempdir");
    let workspace = dir.path().join("my 'project' $HOME");
    std::fs::create_dir(&workspace).expect("create workspace dir");

    let link = dir.path().join("symlinked");
    symlink(&workspace, &link).expect("create symlink");

    let cfg = vec![
        ProjectShortcutConfig {
            name: "Rusti Shell".into(),
            path: workspace.clone(),
            command: vec![
                "foot".into(),
                "-T".into(),
                "$(rm -rf /); id".into(),
                "file 'with' spaces".into(),
            ],
            workspace: String::new(),
            apps: Vec::new(),
        },
        // Control chars should be filtered out by project_items defense-in-depth.
        ProjectShortcutConfig {
            name: "Bad".into(),
            path: PathBuf::new(),
            command: vec!["foot\nid".into()],
            workspace: String::new(),
            apps: Vec::new(),
        },
    ];

    let items = project_items(&cfg);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "Rusti Shell");
    assert_eq!(items[0].icon, "folder-symbolic");

    let Target::Project { path, command, .. } = &items[0].target else {
        panic!("expected Target::Project");
    };
    let UmbrielAction::Spawn { command: shell_cmd } =
        project_spawn_action(path, command).expect("valid project spawn")
    else {
        panic!("expected UmbrielAction::Spawn");
    };

    // Shell parsing must recover exact literal argv tokens with zero command expansion.
    let argv = gtk4::glib::shell_parse_argv(&shell_cmd).expect("shell parse argv");
    assert_eq!(argv.len(), 8);
    assert_eq!(argv[0], "env");
    assert_eq!(argv[1], "-C");
    assert_eq!(argv[2], workspace.as_os_str());
    assert_eq!(argv[3], "--");
    assert_eq!(argv[4], "foot");
    assert_eq!(argv[5], "-T");
    assert_eq!(argv[6], "$(rm -rf /); id");
    assert_eq!(argv[7], "file 'with' spaces");

    // Empty working directory omits `env -C` while still quoting the program and args.
    let UmbrielAction::Spawn { command: no_dir } =
        project_spawn_action(std::path::Path::new(""), &["foot".into(), "$PATH".into()])
            .expect("empty path spawn")
    else {
        panic!("expected UmbrielAction::Spawn");
    };
    let no_dir_argv = gtk4::glib::shell_parse_argv(&no_dir).expect("parse no-dir argv");
    assert_eq!(no_dir_argv, vec!["foot", "$PATH"]);

    // Symlinked, missing, and invalid commands/paths must be rejected.
    assert!(project_spawn_action(&link, &["foot".into()]).is_err());
    assert!(project_spawn_action(&dir.path().join("missing"), &["foot".into()]).is_err());
    assert!(project_spawn_action(&workspace, &[]).is_err());
    assert!(project_spawn_action(&workspace, &["   ".into()]).is_err());
    assert!(project_spawn_action(&workspace, &["-".into()]).is_err());
    assert!(project_spawn_action(&workspace, &["FOO=bar".into()]).is_err());
    let too_many: Vec<String> = (0..17).map(|i| format!("arg{i}")).collect();
    assert!(project_spawn_action(&workspace, &too_many).is_err());
}

#[test]
fn system_actions_are_explicitly_enumerated_and_exclude_unguarded_reboot_poweroff() {
    let items = system_action_items();
    assert_eq!(items.len(), SystemAction::all().len());

    // Destructive actions must stay behind Control Center's two-click confirmation guard.
    for item in &items {
        let lower = format!("{} {}", item.name, item.detail).to_ascii_lowercase();
        assert!(
            !lower.contains("reboot"),
            "unexpected reboot action: {lower}"
        );
        assert!(
            !lower.contains("poweroff") && !lower.contains("power off"),
            "unexpected poweroff action: {lower}"
        );
        assert!(matches!(item.target, Target::System(_)));
    }

    let lock_hits = model::matches(&items, "lock");
    assert!(!lock_hits.is_empty());
    assert!(items[lock_hits[0]].target == Target::System(SystemAction::Lock));

    let reload_hits = model::matches(&items, "reload");
    assert!(!reload_hits.is_empty());
    assert!(items[reload_hits[0]].target == Target::System(SystemAction::Reload));
}

#[test]
fn action_aliases_are_searchable_but_not_visible_in_the_action_list() {
    let items = system_action_items();
    for (alias, action) in [
        ("fokusmodus", SystemAction::ToggleFocus),
        ("nicht stören", SystemAction::ToggleDnd),
        ("wachhalten", SystemAction::ToggleCaffeine),
        ("kontrollzentrum", SystemAction::ToggleControlCenter),
        ("übersicht", SystemAction::ToggleOverview),
    ] {
        let hits = model::matches(&items, alias);
        let item = &items[*hits.first().expect("alias is searchable")];
        assert!(item.target == Target::System(action));
        assert!(!item.detail.contains(alias), "visible alias: {alias}");
    }
}

#[test]
fn cursor_stepping_wraps_for_arrows_and_clamps_for_page_navigation() {
    // Wrapping single-item navigation (Up/Down/Ctrl+N/Ctrl+P).
    assert_eq!(model::step_cursor(0, 0, 1, true), 0);
    assert_eq!(model::step_cursor(0, 8, -1, true), 7);
    assert_eq!(model::step_cursor(7, 8, 1, true), 0);

    // Clamped PageDown/PageUp navigation never jumps backwards or becomes a no-op.
    assert_eq!(model::step_cursor(0, 8, 6, false), 6);
    assert_eq!(model::step_cursor(6, 8, 6, false), 7);
    assert_eq!(model::step_cursor(7, 8, -6, false), 1);
    assert_eq!(model::step_cursor(1, 8, -6, false), 0);
    assert_eq!(model::step_cursor(0, 6, 6, false), 5);
    assert_eq!(model::step_cursor(5, 6, -6, false), 0);
    assert_eq!(model::step_cursor(0, 4, 6, false), 3);
}

#[tokio::test]
async fn search_coordinator_cancels_superseded_searches_and_discards_late_results() {
    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let mut coord = SearchCoordinator::new(LauncherMode::Calc);
    assert!(coord.is_open());

    let aborted_first = Arc::new(AtomicBool::new(false));
    let flag_clone = Arc::clone(&aborted_first);
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let gate = Arc::new(Notify::new());
    let gate_clone = Arc::clone(&gate);
    let first_task = tokio::spawn(async move {
        let _guard = DropFlag(flag_clone);
        let _ = started_tx.send(());
        gate_clone.notified().await;
    });
    let ticket_1 = coord.begin(Some(first_task.abort_handle()));
    started_rx.await.expect("first worker started");

    // Superseding with a second search must abort the first worker and invalidate ticket_1.
    let second_task = tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(10)).await;
    });
    let ticket_2 = coord.begin(Some(second_task.abort_handle()));
    let join_err = first_task.await.expect_err("first task must be cancelled");
    assert!(join_err.is_cancelled());
    assert!(
        aborted_first.load(Ordering::SeqCst),
        "first worker drop guard must have run on abort"
    );
    assert_eq!(coord.accept(ticket_1), AcceptOutcome::Discarded);
    assert_eq!(coord.accept(ticket_2), AcceptOutcome::Accepted);
    second_task.abort();

    // Switching sources must abort an in-flight search and discard its late result.
    let switched_task = tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(10)).await;
    });
    let calc_ticket = coord.begin(Some(switched_task.abort_handle()));
    coord.switch_source(LauncherMode::Emoji);
    assert_eq!(coord.mode(), LauncherMode::Emoji);
    assert!(
        switched_task.await.is_err(),
        "in-flight task must be aborted on source switch"
    );
    assert_eq!(coord.accept(calc_ticket), AcceptOutcome::Discarded);

    // Dismissing the launcher must abort an in-flight search and discard all late results.
    let dismissed_task = tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(10)).await;
    });
    let emoji_ticket = coord.begin(Some(dismissed_task.abort_handle()));
    coord.dismiss();
    assert!(!coord.is_open());
    assert!(
        dismissed_task.await.is_err(),
        "in-flight task must be aborted on dismissal"
    );
    assert_eq!(coord.accept(emoji_ticket), AcceptOutcome::Discarded);

    // Starting a new search after dismissal immediately aborts the passed task and discards it.
    let late_task = tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(10)).await;
    });
    let late_ticket = coord.begin(Some(late_task.abort_handle()));
    assert!(
        late_task.await.is_err(),
        "task passed after dismissal must be immediately aborted"
    );
    assert_eq!(coord.accept(late_ticket), AcceptOutcome::Discarded);
}
