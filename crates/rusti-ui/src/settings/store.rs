use rusti_core::Config;
use rustix::fs::{Mode, OFlags, open, openat};
use std::{
    fs::File,
    io::{Read, Write},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
};
use toml_edit::Value;
const INVALID: &str = "Check config.toml before editing.";
const WRITE: &str = "Could not save config.toml.";
type Result<T> = std::result::Result<T, &'static str>;

const READ: &str = "Use a regular, writable config.toml in your Rusti folder.";
pub(super) const BUSY: &str = "Settings busy. Your draft is still here. Try Apply again.";
const STALE: &str = "File changed. Reload discards this draft.";
const LIMIT: u64 = 1024 * 1024;

fn directory(dir: &Path) -> Result<File> {
    let file = File::from(
        open(
            dir,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|_| READ)?,
    );
    let meta = file.metadata().map_err(|_| READ)?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o022 != 0 {
        return Err(READ);
    }
    Ok(file)
}

fn read(dir: &File) -> Result<String> {
    let file = File::from(
        openat(
            dir,
            "config.toml",
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|_| READ)?,
    );
    let meta = file.metadata().map_err(|_| READ)?;
    if !meta.is_file()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.nlink() != 1
        || meta.mode() & 0o622 != 0o600
    {
        return Err(READ);
    }
    let mut source = String::new();
    file.take(LIMIT + 1)
        .read_to_string(&mut source)
        .map_err(|_| READ)?;
    if source.len() as u64 > LIMIT || source.trim().is_empty() {
        return Err(INVALID);
    }
    Ok(source)
}

pub(super) struct Snapshot {
    path: PathBuf,
    dir: File,
    source: String,
    pub(super) config: Config,
    pub(super) catalog: crate::extensions::Catalog,
}

pub(super) struct Change(pub &'static str, pub String, pub Value);
impl Snapshot {
    pub(super) fn open(path: PathBuf) -> Result<Self> {
        let dir = directory(&path)?;
        let source = read(&dir)?;
        let config = toml::from_str(&source).map_err(|_| INVALID)?;
        Ok(Self {
            catalog: crate::extensions::Catalog::load(&path),
            path,
            dir,
            source,
            config,
        })
    }
    pub(super) fn save(&self, changes: Vec<Change>) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let extensions_edited = changes
            .iter()
            .any(|change| matches!(change.0, "bar_extensions" | "desktop_widgets"));
        let mut doc = self
            .source
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| INVALID)?;
        // toml_edit emits LF and can normalize some layouts. Do not silently
        // reformat unrelated sections in a hand-edited file.
        let source = self.source.replace("\r\n", "\n");
        let original = doc.to_string();
        if original != source && original.strip_suffix('\n') != Some(&source) {
            return Err("Unsupported layout. Edit config.toml directly.");
        }
        // New tables belong after trailing comments (often commented-out options).
        let mut extra = toml_edit::DocumentMut::new();
        for Change(section, key, mut value) in changes {
            let colors = section == "launcher.project_colors";
            let section = if colors { "launcher" } else { section };
            let target = if doc.contains_key(section) {
                &mut doc
            } else {
                &mut extra
            };
            let table = target
                .entry(section)
                .or_insert(toml_edit::Item::Table(toml_edit::Table::new()))
                .as_table_like_mut()
                .ok_or(INVALID)?;
            let table = if colors {
                if !table.contains_key("project_colors") {
                    table.insert(
                        "project_colors",
                        toml_edit::Item::Value(toml_edit::InlineTable::new().into()),
                    );
                }
                table
                    .get_mut("project_colors")
                    .and_then(toml_edit::Item::as_table_like_mut)
                    .ok_or(INVALID)?
            } else {
                table
            };
            if let Some(old) = table.get_mut(&key) {
                let old = old.as_value_mut().ok_or(INVALID)?;
                *value.decor_mut() = old.decor().clone();
                *old = value;
            } else {
                table.insert(&key, toml_edit::Item::Value(value));
            }
        }
        let mut updated = doc.to_string();
        if !extra.is_empty() {
            if !updated.ends_with('\n') {
                updated.push('\n');
            }
            updated.push('\n');
            updated.push_str(&extra.to_string());
        }
        if !source.ends_with('\n') && updated.ends_with('\n') {
            updated.pop();
        }
        if self.source.contains("\r\n") {
            updated = updated.replace('\n', "\r\n");
        }
        toml::from_str::<Config>(&updated).map_err(|_| INVALID)?;
        if updated.len() as u64 > LIMIT {
            return Err(WRITE);
        }
        // Serialize Rusti writers across popups. Pin the directory even if the
        // user's editor or dotfiles manager replaces the original path.
        rusti_core::storage::retry_busy(|| self.dir.try_lock().map_err(std::io::Error::from))
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::WouldBlock {
                    BUSY
                } else {
                    WRITE
                }
            })?;
        let result = self.replace(&updated, extensions_edited);
        // A fork can keep this open file description alive beyond our drop.
        let _ = self.dir.unlock();
        result
    }

    fn replace(&self, updated: &str, extensions_edited: bool) -> Result<()> {
        let root = PathBuf::from(format!("/proc/self/fd/{}", self.dir.as_raw_fd()));
        let mut tmp = tempfile::NamedTempFile::new_in(&root).map_err(|_| WRITE)?;
        tmp.write_all(updated.as_bytes()).map_err(|_| WRITE)?;
        tmp.as_file().sync_all().map_err(|_| WRITE)?;
        let current = directory(&self.path)?.metadata().map_err(|_| READ)?;
        let original = self.dir.metadata().map_err(|_| READ)?;
        if (current.dev(), current.ino()) != (original.dev(), original.ino())
            || read(&self.dir)? != self.source
            || (extensions_edited && self.catalog != crate::extensions::Catalog::load(&self.path))
        {
            return Err(STALE);
        }
        tmp.persist(root.join("config.toml")).map_err(|_| WRITE)?;
        let _ = self.dir.sync_all();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn reject_changed_extension_catalog_only_when_editing_placements() {
        let dir = tempfile::tempdir().expect("fixture");
        let file = dir.path().join("config.toml");
        let catalog = dir.path().join("extensions.toml");
        fs::write(&file, "# original").expect("seed");
        let before = Snapshot::open(dir.path().into()).expect("open");
        let other = Snapshot::open(dir.path().into()).expect("other");
        fs::write(
            &catalog,
            "[sample]\nversion=1\ntitle='Build'\nsource='push'",
        )
        .expect("catalog");
        assert_eq!(
            before.save(vec![Change(
                "desktop_widgets",
                "sample".into(),
                true.into()
            )]),
            Err(STALE)
        );
        assert_eq!(fs::read_to_string(&file).expect("unchanged"), "# original");
        other.save(vec![width(38)]).expect("unrelated edit");
        let current = Snapshot::open(dir.path().into()).expect("open");
        current
            .save(vec![
                Change("desktop_widgets", "widget:cpu".into(), true.into()),
                Change("bar_extensions", "sample".into(), true.into()),
            ])
            .expect("save");
        let after = Snapshot::open(dir.path().into()).expect("open").config;
        assert!(after.desktop_widgets["widget:cpu"]);
        assert!(after.bar_extensions["sample"]);
        assert_eq!(after.bar.width, 38);
    }

    #[test]
    fn busy_is_retryable_and_the_same_snapshot_still_detects_real_edits() {
        let dir = tempfile::tempdir().expect("fixture");
        let file = dir.path().join("config.toml");
        fs::write(&file, "# initial").expect("seed");
        let snap = Snapshot::open(dir.path().into()).expect("snapshot");
        let lock = File::open(dir.path()).expect("dir");
        lock.try_lock().expect("lock");
        assert_eq!(snap.save(vec![width(38)]), Err(BUSY));
        assert_eq!(fs::read_to_string(&file).expect("unchanged"), "# initial");
        lock.unlock().expect("release");
        snap.save(vec![width(38)]).expect("retry");
        assert_eq!(snap.save(vec![width(40)]), Err(STALE));
    }

    #[test]
    fn save_releases_lock_even_with_a_shared_descriptor() {
        let dir = tempfile::tempdir().expect("fixture");
        fs::write(dir.path().join("config.toml"), "# initial").expect("seed");
        let snap = Snapshot::open(dir.path().into()).expect("open");
        let _held = snap.dir.try_clone().expect("duplicate");
        snap.save(vec![width(38)]).expect("save");
        File::open(dir.path())
            .expect("dir")
            .try_lock()
            .expect("released");
    }
    #[test]
    fn refuse_stale_edits_even_when_only_comments_changed() {
        let dir = tempfile::tempdir().expect("fixture");
        let file = dir.path().join("config.toml");
        fs::write(&file, "# original").expect("seed");
        let snap = Snapshot::open(dir.path().into()).expect("load");
        fs::write(&file, "# changed").expect("edit");
        assert!(snap.save(vec![width(38)]).is_err());
        assert_eq!(fs::read_to_string(file).expect("read"), "# changed");
    }
    #[test]
    fn reject_replaced_symlink_before_save() {
        let dir = tempfile::tempdir().expect("fixture");
        let file = dir.path().join("config.toml");
        fs::write(&file, "# original").expect("seed");
        let snap = Snapshot::open(dir.path().into()).expect("load");
        fs::rename(&file, dir.path().join("other")).expect("rename");
        std::os::unix::fs::symlink("other", &file).expect("link");
        assert!(snap.save(vec![width(42)]).is_err());
        assert!(file.is_symlink());
        assert!(Snapshot::open(dir.path().into()).is_err());
    }
    fn width(n: i64) -> Change {
        Change("bar", "width".into(), n.into())
    }
    #[test]
    fn edit_shipped_config_preserves_windows_line_endings_and_comments() {
        let source = include_str!("../../../../config/config.toml").replace('\n', "\r\n");
        let dir = tempfile::tempdir().expect("fixture");
        let file = dir.path().join("config.toml");
        fs::write(&file, &source).expect("seed");
        Snapshot::open(dir.path().into())
            .expect("load")
            .save(vec![
                width(38),
                Change("animations", "duration_ms".into(), 140.into()),
                Change("widget_visibility", "test.widget".into(), false.into()),
            ])
            .expect("save");
        let updated = fs::read_to_string(file).expect("read");
        let expected = source
            .replace("width = 36", "width = 38")
            .replace("duration_ms = 150", "duration_ms = 140");
        assert!(updated.starts_with(&expected));
        assert!(
            !toml::from_str::<Config>(&updated)
                .expect("parse")
                .widget_visibility["test.widget"]
        );
    }
    #[test]
    fn battery_options_round_trip_independently_of_laptop_automation() {
        let dir = tempfile::tempdir().expect("fixture");
        let file = dir.path().join("config.toml");
        fs::write(&file, "[laptop]\nautomatic=true\n").expect("seed");
        let snap = Snapshot::open(dir.path().into()).expect("load");
        assert!(snap.config.battery.warnings);
        assert!(!snap.config.battery.power_saver);
        assert_eq!(snap.config.battery.threshold, 20);
        snap.save(vec![
            Change("battery", "warnings".into(), false.into()),
            Change("battery", "threshold".into(), 15.into()),
            Change("battery", "power_saver".into(), true.into()),
        ])
        .expect("save");
        let saved = Snapshot::open(dir.path().into()).expect("reload").config;
        assert!(saved.laptop.automatic);
        assert!(!saved.battery.warnings);
        assert!(saved.battery.power_saver);
        assert_eq!(saved.battery.threshold, 15);
    }

    #[test]
    fn auto_hide_preserves_the_sidebar_and_existing_settings() {
        let dir = tempfile::tempdir().expect("fixture");
        let file = dir.path().join("config.toml");
        fs::write(&file, "[bar]\nlayout = 'ember-slim'\nwidth = 38 # left\n").expect("seed");
        let snap = Snapshot::open(dir.path().into()).expect("load");
        assert!(!snap.config.bar.auto_hide);
        for enabled in [true, false] {
            let snap = Snapshot::open(dir.path().into()).expect("reload");
            snap.save(vec![Change("bar", "auto_hide".into(), enabled.into())])
                .expect("save");
            let bar = Snapshot::open(dir.path().into()).expect("saved").config.bar;
            assert_eq!(bar.auto_hide, enabled);
            assert!(bar.ember());
            assert!(
                fs::read_to_string(&file)
                    .expect("read")
                    .contains("width = 38 # left")
            );
        }
    }

    #[test]
    fn save_app_rules_keeps_literal_keys_and_defaults_off() {
        let dir = tempfile::tempdir().expect("fixture");
        let file = dir.path().join("config.toml");
        fs::write(&file, "# quiet rules\n").expect("seed");
        let snap = Snapshot::open(dir.path().into()).expect("load");
        assert!(!snap.config.notifications.fullscreen_dnd);
        assert!(snap.config.muted_apps.is_empty());
        snap.save(vec![
            Change("notifications", "fullscreen_dnd".into(), true.into()),
            Change("muted_apps", "org.test.Mail".into(), true.into()),
            Change("muted_apps", "Other".into(), false.into()),
        ])
        .expect("save");
        let saved = Snapshot::open(dir.path().into()).expect("reload").config;
        assert!(saved.notifications.fullscreen_dnd);
        assert_eq!(saved.muted_app_names(), ["org.test.Mail".to_owned()].into());
    }
    #[test]
    fn save_preserves_comments_and_unrelated_values() {
        let dir = tempfile::tempdir().expect("fixture");
        let file = dir.path().join("config.toml");
        let source = "# top\n[bar]\nwidth  =  36 # px\nopacity = 0.721\n[other]\nkeep = 'test'\n";
        fs::write(&file, source).expect("seed");
        let snap = Snapshot::open(dir.path().into()).expect("load");
        assert_eq!(snap.config.bar.width, 36);
        snap.save(vec![
            width(38),
            Change("dock", "icon_size".into(), 20.into()),
        ])
        .expect("save");
        let updated = fs::read_to_string(file).expect("read");
        assert!(updated.starts_with(&source.replace("36", "38")));
        assert_eq!(
            toml::from_str::<Config>(&updated)
                .expect("parse")
                .dock
                .icon_size,
            20
        );
    }
}
