use super::{
    backend::Result,
    model::{Item, Target},
};
use std::{
    fs,
    io::{self, Read, Write},
    os::unix::fs::DirBuilderExt,
    path::{Component, Path, PathBuf},
};

const MAX_PATH: u64 = 4096;

pub(crate) fn state_dir() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| gtk4::glib::home_dir().join(".local/state"));
    state_dir_in(&base)
}

fn state_dir_in(base: &Path) -> PathBuf {
    // The trusted XDG/home base may not exist yet. Never resolve rusti or
    // the state file itself: both must still pass the no-link checks.
    if base.is_absolute() {
        for ancestor in base.ancestors() {
            if let Ok(real) = ancestor.canonicalize()
                && let Ok(rest) = base.strip_prefix(ancestor)
            {
                return real.join(rest).join("rusti");
            }
        }
    }
    base.join("rusti")
}

pub(super) fn file() -> PathBuf {
    state_dir().join("wallpaper-folder")
}

// Check each component, not only the leaf: a previously selected parent
// could have been replaced by a link since listing the pictures.
pub(super) fn safe_directory(dir: &Path) -> bool {
    check_directory(dir, false)
}

pub(crate) fn check_directory(dir: &Path, create: bool) -> bool {
    let Some(raw) = dir.to_str() else {
        return false;
    };
    if !raw.starts_with('/') {
        return false;
    }
    if raw.len() > 1
        && raw[1..]
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return false;
    }
    let mut path = PathBuf::new();
    dir.components().all(|component| {
        if matches!(component, Component::ParentDir | Component::CurDir) {
            return false;
        }
        path.push(component);
        match path.symlink_metadata() {
            Ok(m) => m.is_dir(),
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                match fs::DirBuilder::new().mode(0o700).create(&path) {
                    Ok(()) => true,
                    Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {
                        path.symlink_metadata().is_ok_and(|m| m.is_dir())
                    }
                    Err(_) => false,
                }
            }
            Err(_) => false,
        }
    })
}
pub(super) fn valid_path(dir: &Path) -> bool {
    dir.to_str()
        .is_some_and(|s| s.len() <= MAX_PATH as usize && !s.chars().any(char::is_control))
}

pub(super) fn open(dir: &Path) -> Result<fs::ReadDir> {
    const INVALID: &str = "Choose a readable absolute folder without symlinks";
    if !valid_path(dir) || !safe_directory(dir) {
        return Err(INVALID);
    }
    dir.read_dir().map_err(|_| INVALID)
}

pub(super) fn active(state: &Path, configured: PathBuf) -> PathBuf {
    let mut value = String::new();
    if state.parent().is_some_and(safe_directory)
        && state
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= MAX_PATH)
        && fs::File::open(state)
            .and_then(|f| f.take(MAX_PATH + 1).read_to_string(&mut value))
            .is_ok()
        && open(Path::new(&value)).is_ok()
    {
        return value.into();
    }
    // Resolve only the trusted default, once for this gallery. Preview and
    // apply recheck the resolved path without following new links.
    if configured.is_absolute() {
        return configured.canonicalize().unwrap_or(configured);
    }
    configured
}

pub(super) fn save(state: &Path, choice: Option<&Path>) -> Result<()> {
    const FAILED: &str = "Cannot save folder";
    if let Some(dir) = choice {
        open(dir)?;
    }
    let parent = state.parent().ok_or(FAILED)?;
    if !check_directory(parent, true) {
        return Err(FAILED);
    }
    match state.symlink_metadata() {
        Ok(m) if m.is_file() => (),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if choice.is_none() {
                return Ok(());
            }
        }
        _ => return Err(FAILED),
    }
    let Some(dir) = choice else {
        return fs::remove_file(state).map_err(|_| FAILED);
    };
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|_| FAILED)?;
    temp.write_all(dir.as_os_str().as_encoded_bytes())
        .map_err(|_| FAILED)?;
    temp.persist(state).map_err(|_| FAILED)?;
    Ok(())
}

pub(super) fn list(dir: &Path) -> Result<Vec<Item>> {
    let mut rows: Vec<_> = open(dir)?
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = entry.file_name().into_string().ok()?;
            if name.starts_with('.') || !valid_path(&path) || !entry.file_type().ok()?.is_dir() {
                return None;
            }
            Some(Item::new(
                &name,
                "Folder",
                "folder-symbolic",
                Target::Folder(path),
            ))
        })
        .take(2000)
        .collect();
    rows.sort_by_cached_key(|r| r.name.to_lowercase());
    if let Some(parent) = dir.parent() {
        rows.insert(
            0,
            Item::new(
                "Parent folder",
                "..",
                "go-up-symbolic",
                Target::Folder(parent.into()),
            ),
        );
    }
    Ok(rows)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Action {
    Browse,
    Cancel,
    Use,
    Reset,
    Favorite,
    FavoritesOnly,
}

pub(super) fn shortcut(browsing: bool, key: gtk4::gdk::Key, ctrl: bool) -> Option<Action> {
    use gtk4::gdk::Key;
    match (browsing, key, ctrl) {
        (false, Key::l, true) => Some(Action::Browse),
        (false, Key::r, true) => Some(Action::Reset),
        (false, Key::f, true) => Some(Action::Favorite),
        (false, Key::s, true) => Some(Action::FavoritesOnly),
        (true, Key::Escape, _) => Some(Action::Cancel),
        (true, Key::Return | Key::KP_Enter, true) => Some(Action::Use),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    #[test]
    fn browser_shortcuts_keep_cancel_distinct_from_confirm_and_reset() {
        use gtk4::gdk::Key;
        assert_eq!(shortcut(false, Key::l, true), Some(Action::Browse));
        assert_eq!(shortcut(false, Key::r, true), Some(Action::Reset));
        assert_eq!(shortcut(false, Key::f, true), Some(Action::Favorite));
        assert_eq!(shortcut(false, Key::s, true), Some(Action::FavoritesOnly));
        assert_eq!(shortcut(true, Key::Escape, false), Some(Action::Cancel));
        assert_eq!(shortcut(true, Key::Return, true), Some(Action::Use));
        assert_eq!(shortcut(true, Key::Return, false), None);
        assert_eq!(shortcut(true, Key::r, true), None);
        assert_eq!(shortcut(true, Key::f, true), None);
        assert_eq!(shortcut(true, Key::s, true), None);
        assert_eq!(shortcut(false, Key::Escape, false), None);
    }

    #[test]
    fn browse_then_cancel_lists_only_real_subfolders_without_changing_state() {
        let root = tempfile::tempdir().expect("fixture");
        let dir = root.path().join("albums");
        let file = root.path().join("state");
        save(&file, Some(root.path())).expect("initial choice");
        fs::create_dir_all(dir.join("Paris")).expect("first");
        fs::create_dir(dir.join("alps")).expect("second");
        fs::write(dir.join("lake.png"), b"photo").expect("photo");
        symlink(root.path(), dir.join("link")).expect("link");
        let rows = list(&dir).expect("browse");
        assert_eq!(
            rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["Parent folder", "alps", "Paris"]
        );
        assert!(matches!(&rows[0].target, Target::Folder(p) if p == root.path()));
        assert!(matches!(&rows[1].target, Target::Folder(p) if p == &dir.join("alps")));
        assert!(list(&dir.join("link")).is_err());
        assert_eq!(active(&file, PathBuf::new()), root.path());
    }

    #[test]
    fn save_is_private_atomic_and_reset_restores_the_config() {
        let root = tempfile::tempdir().expect("fixture");
        let file = root.path().join("rusti/wallpaper-folder");
        let config = root.path().join("config");
        let chosen = root.path().join("another folder");
        fs::create_dir(&chosen).expect("album");
        save(&file, Some(root.path())).expect("initial choice");
        let previous = fs::File::open(&file).expect("old file");
        save(&file, Some(&chosen)).expect("replace");
        let saved = file.metadata().expect("saved");
        assert_eq!(saved.permissions().mode() & 0o777, 0o600);
        assert_ne!(saved.ino(), previous.metadata().expect("previous").ino());
        assert_eq!(active(&file, config.clone()), chosen);
        save(&file, None).expect("reset");
        assert!(!file.exists());
        assert_eq!(active(&file, config.clone()), config);
    }

    #[test]
    fn invalid_or_linked_choices_cannot_replace_the_last_folder() {
        let root = tempfile::tempdir().expect("fixture");
        let file = root.path().join("wallpaper-folder");
        let linked = root.path().join("linked");
        symlink(root.path(), &linked).expect("symlink");
        save(&file, Some(root.path())).expect("initial choice");
        for path in [
            Path::new("relative"),
            &file,
            &linked,
            &root.path().join("missing"),
        ] {
            assert!(save(&file, Some(path)).is_err());
            assert_eq!(active(&file, PathBuf::new()), root.path());
        }
        fs::write(&file, linked.as_os_str().as_encoded_bytes()).expect("bad state");
        assert_eq!(active(&file, PathBuf::new()), PathBuf::new());
    }

    #[test]
    fn linked_state_base_supports_missing_directories_but_not_a_linked_rusti() {
        let root = tempfile::tempdir().expect("fixture");
        let home = root.path().join("home");
        symlink(root.path(), &home).expect("home link");
        let base = home.join(".local/state");
        let state = || state_dir_in(&base).join("wallpaper-folder");
        save(&state(), Some(root.path())).expect("create state");
        assert_eq!(active(&state(), PathBuf::new()), root.path());
        assert_eq!(state_dir_in(&home), root.path().join("rusti"));

        let dir = base.join("rusti");
        let moved = base.join("moved");
        fs::rename(&dir, &moved).expect("move");
        symlink(moved, dir).expect("rusti link");
        assert_eq!(active(&state(), PathBuf::new()), PathBuf::new());
        assert!(save(&state(), Some(root.path())).is_err());
        assert!(save(&state(), None).is_err());
    }

    #[test]
    fn symlinked_state_is_not_read_written_or_removed() {
        let root = tempfile::tempdir().expect("fixture");
        let target = root.path().join("target");
        fs::write(&target, root.path().as_os_str().as_encoded_bytes()).expect("target");
        let state = root.path().join("state");
        symlink(&target, &state).expect("state link");
        let dir = root.path().join("redirect");
        symlink(root.path(), &dir).expect("parent link");
        for file in [state, dir.join("target")] {
            assert_eq!(active(&file, PathBuf::new()), PathBuf::new());
            assert!(save(&file, Some(root.path())).is_err());
            assert!(save(&file, None).is_err());
            assert!(file.exists());
        }
    }

    #[test]
    fn saved_folder_overrides_config_on_restart() {
        let root = tempfile::tempdir().expect("fixture");
        let configured = root.path().join("configured");
        let chosen = root.path().join("my photos");
        fs::create_dir(&chosen).expect("album");
        let file = root.path().join("rusti/wallpaper-folder");
        // A fresh picker sees only the state file, not the previous picker.
        fs::create_dir(file.parent().expect("state dir")).expect("directory");
        fs::write(&file, chosen.as_os_str().as_encoded_bytes()).expect("state");
        assert_eq!(active(&file, configured.clone()), chosen);
    }
}
