use rusti_core::control::StatusReport;
use rusti_core::widget::{WidgetData, WidgetPanelState};
use rusti_ui::widget_dashboard::{
    WidgetClickOutcome, project_widget_dashboard, resolve_widget_click,
};

#[test]
fn widget_click_routing_prefers_configured_on_click_and_expands_panel_otherwise() {
    let with_panel = WidgetData::parse(
        r#"{
            "text": "OA",
            "percent": 25,
            "class": "ready",
            "panel": {
                "title": "AI Usage",
                "sections": [
                    {"title": "OpenAI", "meters": [{"label": "5h", "percent": 25}]}
                ]
            }
        }"#,
    )
    .expect("valid panel widget");

    let without_panel =
        WidgetData::parse(r#"{"text": "OK", "percent": 10}"#).expect("plain widget");
    let hidden =
        WidgetData::parse(r#"{"text": "OA", "visible": false, "panel": {"title": "AI Usage"}}"#)
            .expect("hidden panel widget");

    // Custom on_click always wins when visible.
    assert_eq!(
        resolve_widget_click(true, Some(&with_panel)),
        WidgetClickOutcome::RunCommand
    );
    assert_eq!(
        resolve_widget_click(true, Some(&without_panel)),
        WidgetClickOutcome::RunCommand
    );

    // Without on_click, a visible panel expands the dashboard; plain widgets are no-op.
    assert_eq!(
        resolve_widget_click(false, Some(&with_panel)),
        WidgetClickOutcome::ToggleDashboard
    );
    assert_eq!(
        resolve_widget_click(false, Some(&without_panel)),
        WidgetClickOutcome::Noop
    );

    // Hidden or missing widget data never runs commands or opens an empty dashboard.
    assert_eq!(
        resolve_widget_click(true, Some(&hidden)),
        WidgetClickOutcome::Noop
    );
    assert_eq!(
        resolve_widget_click(false, Some(&hidden)),
        WidgetClickOutcome::Noop
    );
    assert_eq!(resolve_widget_click(false, None), WidgetClickOutcome::Noop);
}

#[test]
fn dashboard_displays_ready_summary_without_usage_placeholder() {
    let data = WidgetData::parse(
        r#"{"text":"1","panel":{"title":"System updates","sections":[
            {"title":"linux","summary":"6.1 → 6.2"},
            {"title":"Empty","summary":" "}
        ]}}"#,
    )
    .expect("valid summary-only widget");
    let view = project_widget_dashboard(&data).expect("update dashboard");
    assert_eq!(view.sections[0].summary.as_deref(), Some("6.1 → 6.2"));
    assert!(view.sections[0].empty_message.is_none());
    assert!(view.sections[1].empty_message.is_some());
}

#[test]
fn dashboard_projection_clearly_distinguishes_zero_stale_and_unavailable_usage() {
    let data = WidgetData::parse(
        r#"{
            "text": "CL",
            "percent": 0,
            "class": "ready",
            "panel": {
                "title": "AI Usage",
                "subtitle": "Checked 20:30 · Some readings stale",
                "state": "warning",
                "warning": "OpenAI Weekly at 85% (near limit)",
                "sections": [
                    {
                        "title": "Claude (Anthropic)",
                        "state": "ready",
                        "meters": [
                            {"label": "5h", "percent": 0, "detail": "Resets Jan 03 09:35", "state": "ready"}
                        ]
                    },
                    {
                        "title": "OpenAI",
                        "state": "stale",
                        "summary": "Stale reading",
                        "meters": [
                            {"label": "Weekly", "percent": 85, "detail": "Reset time unknown", "state": "stale"}
                        ]
                    },
                    {
                        "title": "Antigravity",
                        "state": "unavailable",
                        "summary": "Unavailable",
                        "meters": []
                    }
                ]
            }
        }"#,
    )
    .expect("parse multi-state dashboard");

    let view = project_widget_dashboard(&data).expect("dashboard view");
    assert_eq!(view.title, "AI Usage");
    assert_eq!(
        view.subtitle.as_deref(),
        Some("Checked 20:30 · Some readings stale")
    );
    assert_eq!(view.state, WidgetPanelState::Warning);
    assert_eq!(view.state_badge, Some("Warning"));
    assert_eq!(
        view.warning.as_deref(),
        Some("OpenAI Weekly at 85% (near limit)")
    );
    assert_eq!(view.sections.len(), 3);

    // Zero usage: explicit "0% used" with numeric fraction 0.0 and no error/stale badge.
    let claude = &view.sections[0];
    assert_eq!(claude.title, "Claude (Anthropic)");
    assert_eq!(claude.badge, None);
    assert!(claude.empty_message.is_none());
    assert_eq!(claude.meters.len(), 1);
    assert_eq!(claude.meters[0].value_text, "0% used");
    assert_eq!(claude.meters[0].fraction, Some(0.0));
    assert_eq!(
        claude.meters[0].detail.as_deref(),
        Some("Resets Jan 03 09:35")
    );

    // Stale usage: explicit "Stale" badge and stale meter state.
    let openai = &view.sections[1];
    assert_eq!(openai.badge, Some("Stale"));
    assert_eq!(openai.meters[0].value_text, "85% used");
    assert_eq!(openai.meters[0].fraction, Some(0.85));
    assert_eq!(openai.meters[0].state, WidgetPanelState::Stale);

    // Missing/unavailable provider: "Unavailable" badge, explicit message, NO 0% meter.
    let ag = &view.sections[2];
    assert_eq!(ag.badge, Some("Unavailable"));
    assert!(ag.meters.is_empty());
    assert_eq!(ag.empty_message.as_deref(), Some("No usage data reported"));

    // All-unavailable report without sections shows an honest empty notice.
    let unavailable = WidgetData::parse(
        r#"{
            "text": "AI?",
            "class": "unavailable",
            "panel": {
                "title": "AI Usage",
                "subtitle": "Checked 20:30",
                "state": "unavailable",
                "sections": []
            }
        }"#,
    )
    .expect("parse unavailable dashboard");
    let unavailable_view = project_widget_dashboard(&unavailable).expect("unavailable view");
    assert_eq!(unavailable_view.state_badge, Some("Unavailable"));
    assert_eq!(
        unavailable_view.empty_notice.as_deref(),
        Some("No usable provider readings available")
    );

    // StatusReport must never include widget panel/usage fields.
    let status_json = serde_json::to_string(&StatusReport::default()).expect("serialize status");
    assert!(!status_json.contains("AI Usage"));
    assert!(!status_json.contains("panel"));
}

#[test]
fn ai_usage_script_output_parses_into_widget_dashboard_without_leaking_identity() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::Command;

    let dir = tempfile::TempDir::new().expect("tempdir");
    let mock_cli = dir.path().join("ai-usagebar");
    let fixture_report = r#"{"entries":[
        {"id":"anthropic@SECRET_EMAIL","display_name":"SECRET_NAME","status":"ready","metrics":[
            {"percent":0,"window_secs":18000,"reset_at":"2030-01-03T11:35:00Z"},
            {"percent":86,"window_secs":604800,"reset_at":"2030-01-08T00:00:00Z","severity":"high"}
        ]},
        {"id":"openai@SECRET_ORG","status":"ready","stale":true,"metrics":[
            {"percent":35,"window_secs":18000,"reset_at":"bad-ts","label":"SECRET_LABEL"}
        ]},
        {"id":"antigravity@SECRET_ACC","status":"error","error":"Bearer SECRET_TOKEN","metrics":[{"percent":99}]}
    ]}"#;
    fs::write(
        &mock_cli,
        format!(
            "#!/usr/bin/python3 -I\nimport sys\nassert sys.argv[1:] == ['usage', '--json']\nprint('SECRET_STDERR', file=sys.stderr)\nprint({fixture_report:?})\n"
        ),
    )
    .expect("write mock ai-usagebar");
    let mut perms = fs::metadata(&mock_cli).expect("meta").permissions();
    perms.set_mode(0o700);
    fs::set_permissions(&mock_cli, perms).expect("chmod");

    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("scripts")
        .join("rusti-ai-usage");
    // Run one poll() through the real script under an isolated PATH/HOME/TZ without bytecode writes.
    let output = Command::new("/usr/bin/python3")
        .args([
            "-B",
            "-I",
            "-c",
            r#"
import importlib.machinery, importlib.util, json, sys
loader = importlib.machinery.SourceFileLoader("rusti_ai_usage", sys.argv[1])
spec = importlib.util.spec_from_loader(loader.name, loader)
mod = importlib.util.module_from_spec(spec)
loader.exec_module(mod)
print(json.dumps(mod.poll()))
"#,
        ])
        .arg(&script)
        .env("PATH", dir.path())
        .env("HOME", dir.path())
        .env("TZ", "UTC")
        .output()
        .expect("run rusti-ai-usage poll");
    assert!(
        output.status.success(),
        "script failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("utf-8 json");
    assert!(!stdout.contains("SECRET_"), "private data leaked: {stdout}");

    let parsed = WidgetData::parse(stdout.trim()).expect("WidgetData::parse accepts script output");
    let view = project_widget_dashboard(&parsed).expect("dashboard projection");
    assert_eq!(view.title, "AI Usage");
    assert_eq!(view.state, WidgetPanelState::Warning);
    assert!(view.warning.as_deref().is_some_and(|w| w.contains("86%")));
    assert_eq!(view.sections.len(), 3);

    // Claude (fresh, 0% 5h + 86% Weekly warning), OpenAI (stale), Antigravity (unavailable)
    assert_eq!(view.sections[0].title, "Claude (Anthropic)");
    assert_eq!(view.sections[0].meters[0].value_text, "0% used");
    assert_eq!(view.sections[0].meters[0].fraction, Some(0.0));
    assert_eq!(view.sections[0].meters[1].state, WidgetPanelState::Warning);

    assert_eq!(view.sections[1].title, "OpenAI");
    assert_eq!(view.sections[1].badge, Some("Stale"));
    assert_eq!(
        view.sections[1].meters[0].detail.as_deref(),
        Some("Reset time unknown")
    );

    assert_eq!(view.sections[2].title, "Antigravity");
    assert_eq!(view.sections[2].badge, Some("Unavailable"));
    assert!(view.sections[2].meters.is_empty());
    assert_eq!(
        view.sections[2].empty_message.as_deref(),
        Some("No usage data reported")
    );

    // Dense 10-entry x 12-metric payload must still stay <= 64 total meters and parse cleanly.
    let dense_entries: Vec<String> = (0..10)
        .map(|idx| {
            let metrics: Vec<String> = (0..12)
                .map(|m| {
                    format!(
                        r#"{{"percent":{},"window_secs":18000}}"#,
                        ((idx * 7 + m * 5) % 95)
                    )
                })
                .collect();
            format!(
                r#"{{"id":"openai@acc{idx}","status":"ready","metrics":[{}]}}"#,
                metrics.join(",")
            )
        })
        .collect();
    let dense_report = format!(r#"{{"entries":[{}]}}"#, dense_entries.join(","));
    fs::write(
        &mock_cli,
        format!(
            "#!/usr/bin/python3 -I\nimport sys\nassert sys.argv[1:] == ['usage', '--json']\nprint({dense_report:?})\n"
        ),
    )
    .expect("write dense mock ai-usagebar");
    let dense_out = Command::new("/usr/bin/python3")
        .args([
            "-B",
            "-I",
            "-c",
            r#"
import importlib.machinery, importlib.util, json, sys
loader = importlib.machinery.SourceFileLoader("rusti_ai_usage", sys.argv[1])
spec = importlib.util.spec_from_loader(loader.name, loader)
mod = importlib.util.module_from_spec(spec)
loader.exec_module(mod)
print(json.dumps(mod.poll()))
"#,
        ])
        .arg(&script)
        .env("PATH", dir.path())
        .env("HOME", dir.path())
        .env("TZ", "UTC")
        .output()
        .expect("run dense rusti-ai-usage poll");
    assert!(dense_out.status.success());
    let dense_stdout = String::from_utf8(dense_out.stdout).expect("dense utf-8 json");
    assert!(dense_stdout.trim().len() <= 8192);
    let dense_parsed =
        WidgetData::parse(dense_stdout.trim()).expect("WidgetData::parse accepts dense payload");
    let dense_view = project_widget_dashboard(&dense_parsed).expect("dense projection");
    let total_meters: usize = dense_view.sections.iter().map(|s| s.meters.len()).sum();
    assert!(
        total_meters <= 64,
        "total meters exceeded 64: {total_meters}"
    );
    for sec in &dense_view.sections {
        let expected = format!("Showing {} of 12", sec.meters.len());
        assert!(
            sec.summary
                .as_deref()
                .is_some_and(|s| s.contains(&expected)),
            "expected summary to contain `{expected}`, got {:?}",
            sec.summary
        );
    }
}
