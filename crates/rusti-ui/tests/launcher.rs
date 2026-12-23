use rusti_core::control::LauncherMode::*;
use rusti_ui::launcher::model::*;
#[test]
fn exact_prefix_and_literal_escape() {
    for (p, m) in [
        ("wp", Wallpaper),
        ("W", Windows),
        ("a", Apps),
        ("c", Clipboard),
        ("=", Calc),
        ("calc", Calc),
        (":", Emoji),
        ("em", Emoji),
        ("p", Projects),
        (">", Actions),
        ("act", Actions),
        ("n", Notes),
        ("notes", Notes),
        ("f", Files),
        ("files", Files),
        ("ag", Agents),
        ("agents", Agents),
    ] {
        let q = format!("{p} query");
        assert_eq!(prefix(&q), Some((m, "query")));
    }
    for q in [
        "/w app",
        "/= 2 + 2",
        "/: smile",
        "/> lock",
        "wp",
        "e + 1",
        "/n secret",
        "cargo test",
        "wikipedia ",
        "ö ",
    ] {
        assert_eq!(prefix(q), None);
    }
}
#[test]
fn fuzzy_prefers_names_then_usage_and_folds_accents() {
    let mut rows: Vec<_> = ["File manager", "Firefox", "Überblick", "Fire"]
        .into_iter()
        .map(|name| Item::new(name, "Web browser", "", Target::Window(name.into())))
        .collect();
    rows[0].usage = 90;
    assert_eq!(matches(&rows, "ffx"), [1]);
    assert_eq!(matches(&rows, "uber"), [2]);
    assert_eq!(matches(&rows, "fire")[0], 3);
    assert_eq!(matches(&rows, "browser")[0], 0);
    assert!(matches(&rows, "xyz").is_empty());
    assert_eq!(matches(&rows, "")[0], 0);
}
use rusti_ui::{DesktopIndex, launcher::providers::*};
use rusti_umbriel::{UmbrielAction, Window};
use std::fs;
use tempfile::tempdir;
#[test]
fn xdg_and_window_actions_use_ids_not_titles_or_raw_exec() {
    let dir = tempdir().expect("fixtures");
    for (file, extra) in [
        ("Reader 'local'", ""),
        ("Hidden", "NoDisplay=true"),
        ("Off", "Hidden=true"),
    ] {
        fs::write(dir.path().join(format!("{file}.desktop")),format!("[Desktop Entry]\nType=Application\nName=Reader\nExec=sample %U\nIcon=reader\n{extra}\n")).expect("desktop");
    }
    let index = DesktopIndex::scan_dirs(&[dir.path().to_owned()]);
    let apps = index.items();
    assert_eq!(apps.len(), 1);
    let Some(UmbrielAction::Spawn { command }) = action(&apps[0].target) else {
        panic!("spawn")
    };
    let argv = gtk4::glib::shell_parse_argv(command).expect("command");
    assert_eq!(argv.len(), 3);
    assert_eq!(argv[1], "launch");
    assert_eq!(argv[2], dir.path().join("Reader 'local'.desktop"));
    let windows = [Window {
        id: "win:37".into(),
        app_id: "Reader 'local'".into(),
        title: "$opaque".into(),
        workspace: "4".into(),
        ..Window::default()
    }];
    let rows = WindowSource(&windows, &index).items();
    assert!(rows[0].detail.contains("4"));
    assert_eq!(rows[0].icon, "reader");
    assert!(
        matches!(action(&rows[0].target),Some(UmbrielAction::WindowFocus{window}) if window=="win:37")
    );
}
#[test]
fn clipboard_pins_first_only_among_matching_rows() {
    let mut rows = History("4\tnewest\n3\tnew\n2\told news\n").items();
    rows[2].target = Target::PinnedClip("2\told news".into());
    assert_eq!(matches(&rows, ""), [2, 0, 1]);
    assert_eq!(matches(&rows, "new")[0], 2);
    assert_eq!(matches(&rows, "newest"), [0]);
}

#[test]
fn clipboard_rows_require_numeric_ids_and_keep_original_record() {
    let data = "123\tHello $WORLD\tline\ninvalid\tno\n42\t[[ binary data 12 KiB png ]]\n7\n";
    let rows = History(data).items();
    assert_eq!(rows.len(), 2);
    assert!(!rows[0].name.contains('\t'));
    assert_eq!(rows[1].detail, "Binary");
    assert!(matches!(&rows[0].target,Target::Clip(line) if line=="123\tHello $WORLD\tline"));
    assert!(action(&rows[0].target).is_none());
    assert_eq!(History(&"1\tsample\n".repeat(900)).items().len(), 500);
}
#[test]
fn wallpaper_only_includes_local_regular_images() {
    let dir = tempdir().expect("fixtures");
    let root = dir.path();
    for name in ["b.webp", "a.PNG", "bad.txt", ".private.jpg"] {
        fs::write(root.join(name), b"x").expect("write");
    }
    std::os::unix::fs::symlink(root.join("bad.txt"), root.join("link.jpg")).expect("link");
    assert_eq!(
        Pictures(root)
            .items()
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>(),
        ["a.PNG", "b.webp"]
    );
    assert!(Pictures(std::path::Path::new(".")).items().is_empty());
}
