use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusti_core::config::{LauncherConfig, WallpaperCollection};
use rusti_ui::launcher::providers::{LauncherProvider, Pictures, favorite_wallpaper_items};
use rusti_ui::launcher::rotation::{
    Favorites, RotationSchedule, RotationTransition, collect_candidates, is_valid_wallpaper_file,
    rotate_once, rotation_order,
};

fn write_stub_applier(dir: &Path, log_path: &Path) -> Vec<String> {
    let script = dir.join("apply-wallpaper.sh");
    let body = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"{}\"\n",
        log_path.display()
    );
    fs::write(&script, body).expect("write stub script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).expect("chmod stub script");
    vec![script.to_string_lossy().into_owned()]
}

#[test]
fn adding_a_favorite_cannot_make_the_saved_list_unreadable() {
    let root = tempfile::tempdir().expect("tempdir");
    let state = root.path().join("favorites.json");
    let image = root.path().join("new.png");
    fs::write(&image, b"png-data").expect("new wallpaper");
    // Valid paths just below the reader's 1 MiB limit, well below the item cap.
    let prefix = format!("/{}", "x".repeat(250)).repeat(4);
    let mut paths: Vec<_> = (0..1024).map(|i| format!("{prefix}/{i:012}.png")).collect();
    paths[0] = format!("{prefix}/0.png");
    let original = serde_json::to_vec(&paths).expect("encode");
    fs::write(&state, &original).expect("seed favorites");
    assert_eq!(Favorites::load(&state).len(), paths.len());
    assert!(Favorites::toggle(&state, &image).is_err());
    assert_eq!(fs::read(&state).expect("original list"), original);
}

#[test]
fn favorites_store_persists_privately_rejects_symlinks_and_allows_unfavoriting_deleted_files() {
    let root = tempfile::tempdir().expect("tempdir");
    let walls = root.path().join("walls");
    fs::create_dir(&walls).expect("walls dir");

    let img_a = walls.join("alpine.png");
    let img_b = walls.join("sunset.webp");
    let text_file = walls.join("notes.txt");
    let empty_img = walls.join("empty.png");
    fs::write(&img_a, b"png-data").expect("write a");
    fs::write(&img_b, b"webp-data").expect("write b");
    fs::write(&text_file, b"hello").expect("write txt");
    fs::write(&empty_img, b"").expect("write empty");

    let linked_img = walls.join("linked.png");
    symlink(&img_a, &linked_img).expect("symlink image");

    let fifo_img = walls.join("pipe.png");
    let mkfifo_ok = std::process::Command::new("mkfifo")
        .arg(&fifo_img)
        .status()
        .is_ok_and(|s| s.success());
    assert!(mkfifo_ok, "mkfifo fixture");

    let state = root.path().join("state/rusti/wallpaper-favorites.json");

    // Reject invalid targets before creating state.
    for bad in [
        Path::new("relative/wall.png"),
        &text_file,
        &empty_img,
        &linked_img,
        &fifo_img,
        &walls,
        &walls.join("missing.png"),
    ] {
        assert!(
            Favorites::toggle(&state, bad).is_err(),
            "must reject invalid favorite target: {}",
            bad.display()
        );
    }

    // Mark two valid favorites and check private permissions + atomic replacement inode change.
    assert!(Favorites::toggle(&state, &img_a).expect("favorite a"));
    let first_ino = state.metadata().expect("state meta").ino();
    assert_eq!(
        state.metadata().expect("mode").permissions().mode() & 0o777,
        0o600
    );

    assert!(Favorites::toggle(&state, &img_b).expect("favorite b"));
    let second_ino = state.metadata().expect("state meta 2").ino();
    assert_ne!(first_ino, second_ino, "save must be atomic rename");

    let loaded = Favorites::load(&state);
    assert_eq!(loaded.len(), 2);
    assert!(loaded.contains(&img_a));
    assert!(loaded.contains(&img_b));

    // Delete img_b from disk: unfavoriting it must still succeed cleanly!
    fs::remove_file(&img_b).expect("delete b");
    assert!(!Favorites::toggle(&state, &img_b).expect("unfavorite deleted b"));
    let loaded = Favorites::load(&state);
    assert_eq!(loaded.len(), 1);
    assert!(loaded.contains(&img_a));

    // Symlinked state file must never be read or overwritten.
    let target = root.path().join("victim.json");
    fs::write(&target, b"untouched").expect("victim");
    let linked_state = root.path().join("linked-favs.json");
    symlink(&target, &linked_state).expect("symlink state");
    assert!(Favorites::load(&linked_state).is_empty());
    assert!(Favorites::toggle(&linked_state, &img_a).is_err());
    assert_eq!(fs::read(&target).expect("read victim"), b"untouched");

    // Corrupt JSON degrades safely to empty set.
    let corrupt_state = root.path().join("corrupt.json");
    fs::write(&corrupt_state, b"{not valid json").expect("corrupt");
    assert!(Favorites::load(&corrupt_state).is_empty());
    assert!(Favorites::toggle(&corrupt_state, &img_a).is_err());
    assert_eq!(
        fs::read(&corrupt_state).expect("retained"),
        b"{not valid json"
    );
}

#[tokio::test]
async fn rotation_skips_missing_unreadable_and_symlinked_files_and_handles_empty_collections() {
    let root = tempfile::tempdir().expect("tempdir");
    let walls = root.path().join("walls");
    let empty_dir = root.path().join("empty");
    fs::create_dir(&walls).expect("walls");
    fs::create_dir(&empty_dir).expect("empty");

    let log_path = root.path().join("applied.log");
    let applier = write_stub_applier(root.path(), &log_path);

    let folder_state = root.path().join("wallpaper-folder");
    let fav_state = root.path().join("wallpaper-favorites.json");

    // 1. Empty folder (All) -> returns Ok(None) without invoking helper.
    let empty_cfg = LauncherConfig {
        wallpaper_dir: empty_dir.clone(),
        wallpaper_command: applier.clone(),
        wallpaper_rotation_secs: 60,
        wallpaper_rotation_collection: WallpaperCollection::All,
        ..LauncherConfig::default()
    };
    assert_eq!(
        rotate_once(&empty_cfg, &folder_state, &fav_state, None)
            .await
            .expect("empty all collection"),
        None
    );
    assert!(!log_path.exists());

    // 2. Empty favorites collection -> returns Ok(None) without invoking helper.
    let fav_cfg = LauncherConfig {
        wallpaper_dir: walls.clone(),
        wallpaper_command: applier.clone(),
        wallpaper_rotation_secs: 60,
        wallpaper_rotation_collection: WallpaperCollection::Favorites,
        ..LauncherConfig::default()
    };
    assert_eq!(
        rotate_once(&fav_cfg, &folder_state, &fav_state, None)
            .await
            .expect("empty favorites collection"),
        None
    );
    assert!(!log_path.exists());

    // 3. Populate walls with valid images, a special-character filename, empty file, symlink, and a deleted favorite.
    let img_a = walls.join("01 $(literal) alpha.png");
    let img_b = walls.join("02 beta.jpg");
    let img_c = walls.join("03 gamma.webp");
    let empty_img = walls.join("04 zero.png");
    let symlink_img = walls.join("05 link.png");
    let deleted_fav = walls.join("00 deleted.png");

    fs::write(&img_a, b"alpha").expect("a");
    fs::write(&img_b, b"beta").expect("b");
    fs::write(&img_c, b"gamma").expect("c");
    fs::write(&empty_img, b"").expect("empty");
    fs::write(&deleted_fav, b"temp").expect("deleted");
    symlink(&img_a, &symlink_img).expect("link");

    // Also test chmod 000 unreadability when not running as root.
    let unreadable_img = walls.join("06 unreadable.png");
    fs::write(&unreadable_img, b"secret").expect("unreadable");
    fs::set_permissions(&unreadable_img, fs::Permissions::from_mode(0o000)).expect("chmod 000");
    let unreadable_enforced = fs::File::open(&unreadable_img).is_err();
    if unreadable_enforced {
        assert!(!is_valid_wallpaper_file(&unreadable_img));
    }

    // Favorite deleted_fav, img_a, and img_c, then delete deleted_fav to simulate missing file.
    assert!(Favorites::toggle(&fav_state, &deleted_fav).expect("fav deleted"));
    assert!(Favorites::toggle(&fav_state, &img_a).expect("fav a"));
    assert!(Favorites::toggle(&fav_state, &img_c).expect("fav c"));
    fs::remove_file(&deleted_fav).expect("remove deleted_fav");

    let favs = Favorites::load(&fav_state);
    let fav_candidates = collect_candidates(&walls, &favs, WallpaperCollection::Favorites);
    assert_eq!(fav_candidates, vec![img_a.clone(), img_c.clone()]);

    let fav_items = favorite_wallpaper_items(&favs);
    assert_eq!(fav_items.len(), 2);
    assert!(fav_items.iter().all(|item| item.icon == "starred-symbolic"));

    // Pictures in All mode skips empty, symlinked, and unreadable files.
    let all_candidates = collect_candidates(&walls, &favs, WallpaperCollection::All);
    if unreadable_enforced {
        assert_eq!(
            all_candidates,
            vec![img_a.clone(), img_b.clone(), img_c.clone()]
        );
    } else {
        assert!(all_candidates.contains(&img_a));
        assert!(all_candidates.contains(&img_b));
        assert!(all_candidates.contains(&img_c));
        assert!(!all_candidates.contains(&empty_img));
        assert!(!all_candidates.contains(&symlink_img));
    }
    assert!(!Pictures(&walls).items().is_empty());

    // 4. Rotate through Favorites collection: picks img_a, then img_c, then wraps to img_a!
    let first = rotate_once(&fav_cfg, &folder_state, &fav_state, None)
        .await
        .expect("first rotation");
    assert_eq!(first, Some(img_a.clone()));

    let second = rotate_once(&fav_cfg, &folder_state, &fav_state, first.as_deref())
        .await
        .expect("second rotation");
    assert_eq!(second, Some(img_c.clone()));

    let third = rotate_once(&fav_cfg, &folder_state, &fav_state, second.as_deref())
        .await
        .expect("third rotation");
    assert_eq!(third, Some(img_a.clone()));

    // Verify exact literal paths were passed without shell expansion.
    let logged = fs::read_to_string(&log_path).expect("read log");
    let lines: Vec<&str> = logged.lines().collect();
    assert_eq!(
        lines,
        vec![
            img_a.to_string_lossy().as_ref(),
            img_c.to_string_lossy().as_ref(),
            img_a.to_string_lossy().as_ref(),
        ]
    );

    // 5. Single-item collection applies once when unset, then becomes a clean no-op.
    assert!(!Favorites::toggle(&fav_state, &img_c).expect("unfav c"));
    assert_eq!(
        rotate_once(&fav_cfg, &folder_state, &fav_state, Some(&img_a))
            .await
            .expect("single unchanged favorite"),
        None
    );

    // Restore permissions so tempdir cleanup always succeeds cleanly.
    let _ = fs::set_permissions(&unreadable_img, fs::Permissions::from_mode(0o600));
}

#[test]
fn rotation_schedule_stops_when_disabled_and_honors_manual_selection_precedence() {
    let mut schedule = RotationSchedule::default();
    assert!(!schedule.is_active());
    assert_eq!(schedule.last_applied(), None);

    // Default config keeps rotation disabled.
    let mut cfg = LauncherConfig::default();
    assert_eq!(RotationSchedule::desired_interval(&cfg), None);
    assert_eq!(schedule.reconfigure(&cfg), RotationTransition::Unchanged);
    assert!(!schedule.is_active());

    // Interval set without wallpaper_command stays disabled.
    cfg.wallpaper_rotation_secs = 60;
    assert_eq!(RotationSchedule::desired_interval(&cfg), None);
    assert_eq!(schedule.reconfigure(&cfg), RotationTransition::Unchanged);
    assert!(!schedule.is_active());

    // Setting wallpaper_command enables scheduled rotation.
    cfg.wallpaper_command = vec!["awww".into(), "img".into()];
    assert_eq!(
        schedule.reconfigure(&cfg),
        RotationTransition::Scheduled(Duration::from_secs(60))
    );
    assert!(schedule.is_active());

    let gen_tick = schedule.generation();

    // Manual wallpaper selection takes precedence and invalidates any in-flight tick.
    let manual = PathBuf::from("/walls/manual.png");
    schedule.record_manual_selection(manual.clone());
    assert_eq!(schedule.last_applied(), Some(manual.as_path()));
    assert!(!schedule.record_rotated(gen_tick, PathBuf::from("/walls/stale.png")));
    assert_eq!(schedule.last_applied(), Some(manual.as_path()));

    // A fresh tick with the current generation succeeds.
    let gen_next = schedule.generation();
    let rotated = PathBuf::from("/walls/next.png");
    assert!(schedule.record_rotated(gen_next, rotated.clone()));
    assert_eq!(schedule.last_applied(), Some(rotated.as_path()));

    // Switching collection bumps generation without needing to rebuild timer interval.
    cfg.wallpaper_rotation_collection = WallpaperCollection::Favorites;
    assert_eq!(schedule.reconfigure(&cfg), RotationTransition::Unchanged);
    assert_ne!(schedule.generation(), gen_next);
    assert!(!schedule.record_rotated(gen_next, PathBuf::from("/walls/old-collection.png")));

    // Changing interval reschedules cleanly.
    cfg.wallpaper_rotation_secs = 300;
    assert_eq!(
        schedule.reconfigure(&cfg),
        RotationTransition::Scheduled(Duration::from_secs(300))
    );
    assert!(schedule.is_active());

    // Disabling rotation stops scheduling and invalidates in-flight ticks.
    let gen_before_disable = schedule.generation();
    cfg.wallpaper_rotation_secs = 0;
    assert_eq!(schedule.reconfigure(&cfg), RotationTransition::Stopped);
    assert!(!schedule.is_active());
    assert!(!schedule.record_rotated(gen_before_disable, PathBuf::from("/walls/after-stop.png")));
    assert_eq!(schedule.last_applied(), Some(rotated.as_path()));

    // Re-calling reconfigure while already disabled is a no-op.
    assert_eq!(schedule.reconfigure(&cfg), RotationTransition::Unchanged);

    // Pure rotation_order edge cases.
    assert!(rotation_order(&[], None).is_empty());
    assert_eq!(
        rotation_order(&[PathBuf::from("/a.png")], Some(Path::new("/a.png"))),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        rotation_order(&[PathBuf::from("/a.png")], None),
        vec![PathBuf::from("/a.png")]
    );
    assert_eq!(
        rotation_order(
            &[
                PathBuf::from("/a.png"),
                PathBuf::from("/b.png"),
                PathBuf::from("/c.png")
            ],
            Some(Path::new("/b.png"))
        ),
        vec![PathBuf::from("/c.png"), PathBuf::from("/a.png")]
    );

    // Empty program string must not enable rotation, and dir/command edits bump generation.
    cfg.wallpaper_rotation_secs = 60;
    cfg.wallpaper_command = vec![String::new()];
    assert_eq!(RotationSchedule::desired_interval(&cfg), None);
    assert_eq!(schedule.reconfigure(&cfg), RotationTransition::Unchanged);
    assert!(!schedule.is_active());

    cfg.wallpaper_command = vec!["awww".into(), "img".into()];
    cfg.wallpaper_dir = PathBuf::from("/walls/a");
    assert_eq!(
        schedule.reconfigure(&cfg),
        RotationTransition::Scheduled(Duration::from_secs(60))
    );
    let gen_before_dir = schedule.generation();
    cfg.wallpaper_dir = PathBuf::from("/walls/b");
    assert_eq!(schedule.reconfigure(&cfg), RotationTransition::Unchanged);
    assert_ne!(schedule.generation(), gen_before_dir);

    let gen_before_cmd = schedule.generation();
    cfg.wallpaper_command = vec!["swww".into(), "img".into()];
    assert_eq!(schedule.reconfigure(&cfg), RotationTransition::Unchanged);
    assert_ne!(schedule.generation(), gen_before_cmd);
}

#[test]
fn raw_path_normalization_rejects_dot_double_slash_and_trailing_slash() {
    use rusti_ui::launcher::rotation::is_normalized_absolute;

    let root = tempfile::tempdir().expect("tempdir");
    let img = root.path().join("valid.png");
    fs::write(&img, b"ok").expect("write valid");
    assert!(is_normalized_absolute(&img));
    assert!(is_valid_wallpaper_file(&img));

    let dot_path = PathBuf::from(format!("{}/./valid.png", root.path().display()));
    let double_slash = PathBuf::from(format!("{}//valid.png", root.path().display()));
    let trailing_slash = PathBuf::from(format!("{}/", img.display()));
    let parent_dot = PathBuf::from(format!("{}/../valid.png", root.path().display()));

    for bad in [
        Path::new("/"),
        Path::new("relative.png"),
        dot_path.as_path(),
        double_slash.as_path(),
        trailing_slash.as_path(),
        parent_dot.as_path(),
    ] {
        assert!(
            !is_normalized_absolute(bad),
            "must reject non-normalized path: {}",
            bad.display()
        );
        assert!(!is_valid_wallpaper_file(bad));
    }
}

#[test]
fn readers_keep_existing_favorites_during_concurrent_toggles() {
    let root = tempfile::tempdir().expect("tempdir");
    let state = root.path().join("favorites.json");
    let pinned = root.path().join("pinned.png");
    let other = root.path().join("other.png");
    fs::write(&pinned, b"image").expect("pinned");
    fs::write(&other, b"image").expect("other");
    Favorites::toggle(&state, &pinned).expect("initial favorite");
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..128 {
                Favorites::toggle(&state, &other).expect("toggle");
            }
        });
        for _ in 0..512 {
            assert!(Favorites::load(&state).contains(&pinned));
        }
    });
}

#[test]
fn concurrent_favorites_toggles_preserve_every_update_and_directory_creation() {
    let root = tempfile::tempdir().expect("tempdir");
    let walls = root.path().join("walls");
    fs::create_dir(&walls).expect("walls");
    let state = root.path().join("new-state/rusti/wallpaper-favorites.json");

    let mut files = Vec::new();
    for idx in 0..8 {
        let p = walls.join(format!("wall-{idx}.png"));
        fs::write(&p, b"img").expect("write wall");
        files.push(p);
    }

    std::thread::scope(|scope| {
        for p in &files {
            let state_path = state.clone();
            let img_path = p.clone();
            scope.spawn(move || {
                assert!(Favorites::toggle(&state_path, &img_path).expect("concurrent toggle"));
            });
        }
    });

    let loaded = Favorites::load(&state);
    assert_eq!(loaded.len(), files.len());
    for p in &files {
        assert!(loaded.contains(p));
    }
}

#[tokio::test]
async fn rotate_once_skips_corrupt_image_and_fails_fast_when_helper_missing() {
    let root = tempfile::tempdir().expect("tempdir");
    let walls = root.path().join("walls");
    fs::create_dir(&walls).expect("walls");

    let corrupt = walls.join("01-corrupt.png");
    let healthy = walls.join("02-healthy.png");
    fs::write(&corrupt, b"corrupt").expect("write corrupt");
    fs::write(&healthy, b"good").expect("write healthy");

    // Stub helper that rejects any filename containing "corrupt" and logs accepted paths.
    let log_path = root.path().join("ok.log");
    let script = root.path().join("selective-applier.sh");
    let body = format!(
        "#!/bin/sh\ncase \"$1\" in *corrupt*) exit 1 ;; esac\nprintf '%s\\n' \"$1\" >> \"{}\"\n",
        log_path.display()
    );
    fs::write(&script, body).expect("write script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).expect("chmod");

    let cfg = LauncherConfig {
        wallpaper_dir: walls.clone(),
        wallpaper_command: vec![script.to_string_lossy().into_owned()],
        wallpaper_rotation_secs: 60,
        wallpaper_rotation_collection: WallpaperCollection::All,
        ..LauncherConfig::default()
    };
    let folder_state = root.path().join("wallpaper-folder");
    let fav_state = root.path().join("wallpaper-favorites.json");

    // Rotation must skip 01-corrupt.png and apply 02-healthy.png instead of wedging!
    let applied = rotate_once(&cfg, &folder_state, &fav_state, None)
        .await
        .expect("should skip corrupt and apply healthy");
    assert_eq!(applied, Some(healthy.clone()));
    assert_eq!(
        fs::read_to_string(&log_path).expect("read log").trim(),
        healthy.to_string_lossy()
    );

    // Missing helper binary must fail immediately with SpawnFailed -> Helper failed or is not installed.
    let missing_cfg = LauncherConfig {
        wallpaper_command: vec![
            root.path()
                .join("no-such-binary")
                .to_string_lossy()
                .into_owned(),
        ],
        ..cfg
    };
    assert!(
        rotate_once(&missing_cfg, &folder_state, &fav_state, None)
            .await
            .is_err()
    );
}

#[test]
fn favorites_respect_busy_directory_and_release_after_error() {
    let dir = tempfile::tempdir().expect("dir");
    let state = dir.path().join("favorites.json");
    let image = dir.path().join("new.png");
    fs::write(&image, b"png-data").expect("image");
    let guard = fs::File::open(dir.path()).expect("open");
    guard.try_lock().expect("lock");
    assert!(Favorites::toggle(&state, &image).is_err());
    assert!(!state.exists());
    guard.unlock().expect("unlock");
    assert!(Favorites::toggle(&state, &image).expect("toggle"));
    assert!(Favorites::toggle(&state, &dir.path().join("missing.jpg")).is_err());
    guard.try_lock().expect("released");
}
