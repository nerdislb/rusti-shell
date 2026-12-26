use super::*;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
};
use tempfile::tempdir;

const PUSH: &str = "[build]\nversion=1\ntitle='Build'\nsource='push'\n";

fn load(source: &str) -> Catalog {
    let dir = tempdir().expect("fixture");
    fs::write(dir.path().join("extensions.toml"), source).expect("catalog");
    Catalog::load(dir.path())
}

fn config(s: &str) -> Config {
    toml::from_str(s).expect("settings")
}

#[test]
fn no_implicit_placements_or_fallback_on_malformed_catalog() {
    for catalog in [Catalog::default(), load(PUSH), load("[broken")] {
        let mut registry = Registry::default();
        registry.configure(&catalog, &Config::default());
        assert!(registry.slots.is_empty());
    }
    let (builtins, warning) = load("[broken").entries(&Config::default());
    assert!(warning);
    assert_eq!(builtins.len(), 2);
}

#[test]
fn reject_unsupported_sources_commands_and_collisions_individually() {
    let c = config("[widgets.taken]");
    for bad in [
        "[bad]\nversion=1\ntitle='a'\nsource='push'\ncommand=['false']",
        "[bad]\nversion=2\ntitle='a'\nsource='push'",
        "[bad]\nversion=1\ntitle='a'\nsource='script'",
        "[tasks]\nversion=1\ntitle='a'\nsource='push'",
        "[taken]\nversion=1\ntitle='a'\nsource='push'",
        "[bad]\nversion=1\ntitle='a'\nsource='note'\ntext='\u{202e}fake'",
        "['a.b']\nversion=1\ntitle='a'\nsource='push'",
    ] {
        let (items, warning) = load(&format!("{PUSH}{bad}")).entries(&c);
        assert!(warning, "{bad}");
        assert_eq!(items.len(), 3);
        assert_eq!(items[2].id, "build");
    }
}

#[test]
fn catalog_is_bounded_and_links_are_never_loaded() {
    let dir = tempdir().expect("fixture");
    let file = dir.path().join("extensions.toml");
    let target = dir.path().join("other");
    fs::write(&target, PUSH).expect("seed");
    symlink(target, &file).expect("link");
    let rejected = || {
        let (items, warning) = Catalog::load(dir.path()).entries(&Config::default());
        assert!(warning);
        assert_eq!(items.len(), 2);
    };
    rejected();
    fs::remove_file(&file).expect("unlink fixture");
    for s in [
        format!("{PUSH}#{}", "a".repeat(32768)),
        (0..17)
            .map(|i| PUSH.replace("build", &format!("item{i}")))
            .collect(),
    ] {
        fs::write(&file, s).expect("oversized fixture");
        rejected();
    }
    fs::write(&file, PUSH).expect("catalog");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o666)).expect("mode");
    rejected();
}

#[test]
fn bounded_and_independent_placements() {
    let mut registry = Registry::default();
    let catalog = load(&format!(
        "{PUSH}[hello]\nversion=1\ntitle='Note'\nsource='note'\ntext='Hello'"
    ));
    registry.configure(&catalog,&config("[bar_extensions]\nclock=true\nhello=true\n[desktop_widgets]\nclock=true\ntasks=true\nbuild=true\nhello=true"));
    assert_eq!(registry.slots.len(), 4);
    assert_eq!(registry.slots.iter().filter(|s| s.bar).count(), 2);
    assert_eq!(
        registry.slots.iter().filter(|s| s.desktop).count(),
        MAX_PLACED
    );
    assert!(registry.needs_tasks(false, true));
    assert!(!registry.slots[3].desktop);
}

#[tokio::test]
async fn push_is_data_only_and_does_not_survive_removal_or_redefinition() {
    let c = config("[bar_extensions]\nbuild=true\n[desktop_widgets]\nbuild=true");
    let (hub, _) = Hub::new(Handle::current(), &c);
    let mut ext = Extensions::new(load(PUSH));
    let payload =
        WidgetData::parse(r#"{"text":"Rusti","tooltip":"private","percent":55}"#).expect("data");
    assert_eq!(ext.push("build", &payload), None);
    ext.registry.configure(&ext.catalog, &c);
    assert_eq!(ext.push("build", &payload), Some(Ok(())));
    ext.registry.configure(&ext.catalog, &c);
    let (bar, desktop) = ext.registry.cards(&hub, None);
    assert_eq!(bar, desktop);
    assert_eq!(bar[0].badge, "55%");
    assert_eq!(bar[0].value, "Rusti");
    assert!(!format!("{bar:?}").contains("private"));
    let mut invalid = payload.clone();
    invalid.percent = Some(150);
    assert!(matches!(ext.push("build", &invalid), Some(Err(_))));
    assert_eq!(bar, ext.registry.cards(&hub, None).0);
    ext.registry
        .configure(&load(&PUSH.replace("Build", "Changed")), &c);
    assert!(ext.registry.cards(&hub, None).0.is_empty());
    assert_eq!(ext.push("build", &payload), Some(Ok(())));
    ext.registry.configure(&ext.catalog, &Config::default());
    ext.registry.configure(&ext.catalog, &c);
    assert!(ext.registry.cards(&hub, None).1.is_empty());
}

#[tokio::test]
async fn desktop_mirrors_only_an_existing_visible_producer() {
    let mut c = config(
        "[bar]\nstart=['widget:activity']\n[widgets.activity]\n[widgets.idle]\n[desktop_widgets]\n'widget:activity'=true\n'widget:idle'=true",
    );
    let mut registry = Registry::default();
    let (mut hub, _) = Hub::new(Handle::current(), &c);
    registry.configure(&Catalog::default(), &c);
    assert_eq!(registry.slots.len(), 1);
    let payload = WidgetData::parse(r#"{"text":"42","tooltip":"secret"}"#).expect("data");
    assert!(hub.set("idle", payload.clone()).is_err());
    hub.set("activity", payload).expect("push");
    assert_eq!(registry.cards(&hub, None).1[0].value, "42");
    c.widget_visibility.insert("activity".into(), false);
    registry.configure(&Catalog::default(), &c);
    assert!(registry.slots.is_empty());
}

#[test]
fn task_reader_requires_at_least_one_visible_destination() {
    let mut registry = Registry::default();
    for bar in [false, true] {
        for desktop in [false, true] {
            let settings = config(&format!(
                "[bar_extensions]\ntasks={bar}\n[desktop_widgets]\ntasks={desktop}"
            ));
            registry.configure(&Catalog::default(), &settings);
            assert!(!registry.needs_tasks(false, false));
            assert_eq!(registry.needs_tasks(true, false), bar);
            assert_eq!(registry.needs_tasks(false, true), desktop);
            assert_eq!(registry.needs_tasks(true, true), bar || desktop);
        }
    }
}
