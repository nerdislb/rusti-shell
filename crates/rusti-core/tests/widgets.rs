use rusti_core::{Config, ConfigPaths, ConfigStore, ModuleId, widget::WidgetData};

#[test]
fn widget_placement_and_argv_survive_configuration_round_trip() {
    let input = r#"
        [bar]
        start = ["widget:jobs"]
        [[bar.groups]]
        id = "extra"
        modules = ["widget:jobs"]
        [widgets.jobs]
        command = ["/usr/bin/printf", "one argument"]
        interval_secs = 30
        on_click = ["example", "--show"]
    "#;
    let cfg: Config = toml::from_str(input).expect("valid configuration");
    assert_eq!(cfg.bar.start, vec![ModuleId::Widget("jobs".into())]);
    assert_eq!(cfg.bar.groups[0].modules, cfg.bar.start);
    assert_eq!(cfg.widgets["jobs"].command[1], "one argument");
    let encoded = toml::to_string(&cfg).expect("serialize");
    assert_eq!(toml::from_str::<Config>(&encoded).expect("round trip"), cfg);
}

#[test]
fn updater_argv_is_opt_in_for_the_updates_stream_and_never_part_of_widget_data() {
    let input =
        "[widgets.updates]\ncommand=['check']\nstream=true\non_update=['/terminal', 'one arg']";
    let cfg: Config = toml::from_str(input).expect("interactive update action");
    let encoded = toml::to_string(&cfg).expect("serialize");
    assert!(encoded.contains("one arg"));
    assert_eq!(toml::from_str::<Config>(&encoded).expect("round trip"), cfg);
    for invalid in [
        input.replace("updates", "inbox"),
        input.replace("stream=true", "stream=false"),
        input.replace("/terminal", " "),
        input.replace("/terminal", "relative"),
        format!("{input}\non_click=['override']"),
    ] {
        assert!(toml::from_str::<Config>(&invalid).is_err());
    }
    assert!(WidgetData::parse(r#"{"text":"1","on_update":["/terminal"]}"#).is_err());
}

#[test]
fn widget_invalid_settings_leave_last_good_config_active() {
    let dir = tempfile::tempdir().expect("temporary config");
    let paths = ConfigPaths::from_dir(dir.path());
    std::fs::write(&paths.config_file, "[bar]\nend=['widget:ok']\n[widgets.ok]").expect("config");
    let mut store = ConfigStore::load_or_default(&paths);
    assert!(store.last_error().is_none());
    for invalid in [
        "[bar]\nstart = ['widget:']",
        "[widgets.'bad id']",
        "[widgets.bad]\ncommand=['']",
        "[widgets.bad]\nstream=true",
        "[widgets.bad]\ninterval_secs=0",
        "[widgets.bad]\non_click=['tool', '\0']",
        "[widgets.bad]\ncmd=['misspelled']",
    ] {
        std::fs::write(&paths.config_file, invalid).expect("config");
        assert!(store.reload().is_err(), "accepted {invalid:?}");
        assert!(store.config().widgets.contains_key("ok"));
    }
}

#[test]
fn widget_input_is_data_only_and_bounded() {
    let data = WidgetData::parse(
        r#"{"text":"<b>Hi</b>","class":"notice","icon":"mail-unread-symbolic","percent":100}"#,
    )
    .expect("valid");
    assert!(data.visible);
    assert_eq!(data.text, "<b>Hi</b>");
    assert!(
        !WidgetData::parse(r#"{"visible":false}"#)
            .expect("hide")
            .visible
    );
    for bad in [
        r#"{"command":["id"]}"#,
        r#"{"on_click":["x"]}"#,
        r#"{"icon":"/tmp/pic"}"#,
        r#"{"class":"a b"}"#,
        r#"{"text":"\u0000"}"#,
        r#"{"text":"two\nlines"}"#,
        r#"{"percent":101}"#,
        r#"{"percent":-1}"#,
        r#"{"percent":3.5}"#,
        r#"[]"#,
    ] {
        assert!(WidgetData::parse(bad).is_err(), "accepted {bad}");
    }
    assert!(WidgetData::parse(&format!(r#"{{"text":"{}"}}"#, "x".repeat(257))).is_err());
    assert!(WidgetData::parse(&format!("{{}}{}", " ".repeat(8192))).is_err());
}

#[test]
fn widget_panel_distinguishes_zero_stale_unavailable_and_enforces_bounds() {
    use rusti_core::widget::WidgetPanelState;

    let payload = r#"{
        "text": "OA",
        "percent": 0,
        "class": "ready",
        "tooltip": "OpenAI\n5h: 0% used",
        "panel": {
            "title": "AI Usage",
            "subtitle": "Checked 20:30",
            "state": "warning",
            "warning": "Claude Weekly at 88% (near limit)",
            "sections": [
                {
                    "title": "OpenAI",
                    "state": "ready",
                    "meters": [
                        {"label": "5h", "percent": 0, "detail": "Resets Jan 03 09:35", "state": "ready"}
                    ]
                },
                {
                    "title": "Claude (Anthropic)",
                    "state": "stale",
                    "summary": "Stale reading",
                    "meters": [
                        {"label": "Weekly", "percent": 88, "detail": "Reset time unknown", "state": "stale"}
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
    }"#;
    let parsed = WidgetData::parse(payload).expect("valid widget panel JSON");
    let panel = parsed.panel.expect("panel present");
    assert_eq!(panel.title, "AI Usage");
    assert_eq!(panel.state, WidgetPanelState::Warning);
    assert_eq!(panel.sections.len(), 3);
    assert_eq!(panel.sections[0].meters[0].percent, Some(0));
    assert_eq!(panel.sections[1].state, WidgetPanelState::Stale);
    assert_eq!(panel.sections[2].state, WidgetPanelState::Unavailable);
    assert!(panel.sections[2].meters.is_empty());

    // Missing meter percent is distinct from zero.
    let missing_meter = WidgetData::parse(
        r#"{"text":"AI?","class":"unavailable","panel":{"title":"AI Usage","state":"unavailable","sections":[{"title":"OpenAI","state":"unavailable","meters":[{"label":"5h","detail":"Unavailable","state":"unavailable"}]}]}}"#,
    )
    .expect("missing meter percent allowed");
    assert_eq!(
        missing_meter.panel.expect("panel").sections[0].meters[0].percent,
        None
    );

    // Reject unknown fields, empty titles/labels, control/Bidi chars, percent > 100, and excess sections.
    for bad in [
        r#"{"text":"OA","panel":{"title":"AI","unknown":true}}"#,
        r#"{"text":"OA","panel":{"title":""}}"#,
        r#"{"text":"OA","panel":{"title":"AI\nUsage"}}"#,
        r#"{"text":"OA","panel":{"title":"AI\u202eUsage"}}"#,
        r#"{"text":"OA","panel":{"title":"AI","sections":[{"title":""}]}}"#,
        r#"{"text":"OA","panel":{"title":"AI","sections":[{"title":"OpenAI","meters":[{"label":"","percent":10}]}]}}"#,
        r#"{"text":"OA","panel":{"title":"AI","sections":[{"title":"OpenAI","meters":[{"label":"5h","percent":101}]}]}}"#,
        r#"{"text":"OA","panel":{"title":"AI","sections":[{"title":"OpenAI","meters":[{"label":"5h","detail":"bad\u0007bell"}]}]}}"#,
        r#"{"text":"OA","panel":{"title":"AI","warning":"bad\u2066bidi"}}"#,
    ] {
        assert!(
            WidgetData::parse(bad).is_err(),
            "accepted invalid panel: {bad}"
        );
    }

    // More than 16 sections must be rejected.
    let many_sections: String = (0..17)
        .map(|i| format!(r#"{{"title":"P{i}"}}"#))
        .collect::<Vec<_>>()
        .join(",");
    assert!(
        WidgetData::parse(&format!(
            r#"{{"text":"OA","panel":{{"title":"AI","sections":[{many_sections}]}}}}"#
        ))
        .is_err()
    );
}
