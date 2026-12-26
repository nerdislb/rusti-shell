//! Local history of selected settings. Never archive arbitrary TOML, commands,
//! paths, device identifiers or credentials. CLI and daemon share this store.
use crate::{Config, ConfigPaths, storage::LockedTarget};
use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{DirBuilder, File};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const LIMIT: usize = 32;
const MAX: u64 = 1024 * 1024;
const INVALID: &str = "Check config.toml before using Recovery.";
const STORAGE: &str = "Recovery storage is busy or unsafe. Check permissions and retry.";
const CORRUPT: &str = "Unreadable settings history. Keep a copy and check the file.";
const STALE: &str = "Settings or backup changed. Refresh Recovery.";
const UNSUPPORTED: &str = "This setting cannot be edited safely in the current layout.";
type Result<T> = std::result::Result<T, &'static str>;
type Values = BTreeMap<String, Value>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Preferences {
    pub automatic: bool,
}
impl Default for Preferences {
    fn default() -> Self {
        Self { automatic: true }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Auto,
    Manual,
    Before,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: String,
    time: u64,
    kind: Kind,
    values: Values,
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

impl Entry {
    fn digest(&self) -> Result<String> {
        let bytes =
            serde_json::to_vec(&(1, self.time, self.kind, &self.values)).map_err(|_| CORRUPT)?;
        Ok(sha(&bytes))
    }
}

fn settings(c: &Config) -> Values {
    // Capture effective defaults too. A setting that was previously omitted
    // can still be restored without touching any other field in its section.
    macro_rules! fields {
        ($($group:ident.$key:ident),+ $(,)?) => {
            BTreeMap::from([$( (concat!(stringify!($group),".",stringify!($key)).into(),json!(c.$group.$key)) ),+])
        };
    }
    fields![
        appearance.profile,
        bar.width,
        bar.opacity,
        dock.icon_size,
        animations.enabled,
        animations.duration_ms,
        animations.intensity,
        control_center.tiles,
        notifications.fullscreen_dnd,
        battery.warnings,
        battery.threshold,
        battery.power_saver,
        services.osd_timeout_ms,
        services.audio_step_percent,
        services.brightness_step_percent,
        services.max_volume_percent,
    ]
}

fn patch(source: &str, key: &str, value: &Value, mut expected: Values) -> Result<String> {
    let Some(slot) = expected.get_mut(key) else {
        return Err(UNSUPPORTED);
    };
    if slot == value {
        return Err(STALE);
    }
    *slot = value.clone();
    let (section, field) = key.split_once('.').ok_or(UNSUPPORTED)?;
    let mut doc = source
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| INVALID)?;
    let lf = source.replace("\r\n", "\n");
    let original = doc.to_string();
    if original != lf && original.strip_suffix('\n') != Some(&lf) {
        return Err(UNSUPPORTED);
    }
    let mut extra = toml_edit::DocumentMut::new();
    let dst = if doc.contains_key(section) {
        &mut doc
    } else {
        &mut extra
    };
    let table = dst
        .entry(section)
        .or_insert(toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_like_mut()
        .ok_or(UNSUPPORTED)?;
    let mut replacement = value
        .serialize(toml_edit::ser::ValueSerializer::new())
        .map_err(|_| UNSUPPORTED)?;
    if let Some(old) = table.get_mut(field) {
        let old = old.as_value_mut().ok_or(UNSUPPORTED)?;
        *replacement.decor_mut() = old.decor().clone();
        *old = replacement;
    } else {
        table.insert(field, toml_edit::Item::Value(replacement));
    }
    let mut text = doc.to_string();
    if !extra.is_empty() {
        text.push('\n');
        text.push_str(&extra.to_string())
    }
    if !source.ends_with('\n') && text.ends_with('\n') {
        text.pop();
    }
    if source.contains("\r\n") {
        text = text.replace('\n', "\r\n")
    }
    let checked = toml::from_str::<Config>(&text).map_err(|_| UNSUPPORTED)?;
    if text.len() > MAX as usize || settings(&checked) != expected {
        return Err(UNSUPPORTED);
    }
    Ok(text)
}

fn read(path: &Path, private: bool) -> io::Result<Vec<u8>> {
    let fd = openat2(
        CWD,
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?;
    let file = File::from(fd);
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.nlink() != 1
        || meta.mode() & (if private { 0o677 } else { 0o622 }) != 0o600
        || meta.len() > MAX
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = Vec::new();
    file.take(MAX + 1).read_to_end(&mut data)?;
    if data.len() > MAX as usize {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(data)
}

fn lock(path: &Path, private: bool) -> Result<LockedTarget> {
    let parent = path.parent().ok_or(STORAGE)?;
    let meta = parent.symlink_metadata().map_err(|_| STORAGE)?;
    if !parent.is_absolute()
        || parent.canonicalize().map_err(|_| STORAGE)? != parent
        || !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & (if private { 0o077 } else { 0o022 }) != 0
    {
        return Err(STORAGE);
    }
    // The CLI can open history just as the shell finishes a checkpoint.
    // These calls run on workers. Wait briefly for a cooperating writer only.
    for _ in 0..10 {
        match LockedTarget::acquire(path) {
            Ok(guard) => return Ok(guard),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(12))
            }
            Err(_) => return Err(STORAGE),
        }
    }
    Err(STORAGE)
}

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct History {
    entries: Vec<Entry>,
}

impl History {
    fn decode(bytes: &[u8]) -> Result<Self> {
        let history: Self = serde_json::from_slice(bytes).map_err(|_| CORRUPT)?;
        if history.entries.len() > LIMIT {
            return Err(CORRUPT);
        }
        for e in &history.entries {
            if e.digest()? != e.id {
                return Err(CORRUPT);
            }
        }
        Ok(history)
    }
    fn push(&mut self, values: &Values, kind: Kind) -> Result<()> {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| STORAGE)?
            .as_millis();
        let mut e = Entry {
            time: u64::try_from(time).map_err(|_| STORAGE)?,
            id: String::new(),
            kind,
            values: values.clone(),
        };
        e.id = e.digest()?;
        self.entries.retain(|old| old.id != e.id);
        self.entries.insert(0, e);
        self.entries.truncate(LIMIT);
        Ok(())
    }
}

/// Operations on this user's local configuration only. No shell connection.
pub enum Action<'a> {
    List,
    Save,
    Restore {
        snapshot: &'a str,
        expect: &'a str,
        key: &'a str,
    },
    Automatic(&'a Config),
}

pub fn run(action: Action<'_>) -> Result<Value> {
    let home = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/state")))
        .ok_or(STORAGE)?;
    perform(
        &ConfigPaths::resolve().config_file,
        &home.join("rusti"),
        action,
    )
}

fn perform(config: &Path, state: &Path, action: Action<'_>) -> Result<Value> {
    if matches!(action,Action::Automatic(c) if !c.recovery.automatic || !config.exists()) {
        return Ok(Value::Null);
    }
    let config_lock = lock(config, false)?;
    let source =
        String::from_utf8(read(config, false).map_err(|_| INVALID)?).map_err(|_| INVALID)?;
    if source.trim().is_empty() {
        return Err(INVALID);
    }
    let cfg: Config = toml::from_str(&source).map_err(|_| INVALID)?;
    let current = settings(&cfg);
    if let Action::Automatic(accepted) = action
        && (!cfg.recovery.automatic || settings(accepted) != current)
    {
        return Ok(Value::Null);
    }
    let revision = sha(source.as_bytes());
    if !state.is_absolute() {
        return Err(STORAGE);
    }
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state)
        .map_err(|_| STORAGE)?;
    let meta = state.symlink_metadata().map_err(|_| STORAGE)?;
    if state.canonicalize().map_err(|_| STORAGE)? != state
        || meta.uid() != rustix::process::geteuid().as_raw()
        || !meta.is_dir()
        || meta.mode() & 0o022 != 0
    {
        return Err(STORAGE);
    }
    let dir = state.join("recovery");
    match DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(STORAGE),
    }
    let tag = sha(config.as_os_str().as_encoded_bytes());
    let path = dir.join(format!("settings-{}.json", &tag[..24]));
    let history_lock = lock(&path, true)?;
    let bytes = match read(&path, true) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return Err(STORAGE),
    };
    let mut history = if let Some(raw) = &bytes {
        History::decode(raw)?
    } else {
        History::default()
    };
    let mut update = None;
    let kind = match action {
        Action::List => {
            return Ok(
                json!({"entries":history.entries,"revision":revision,"current":current,"automatic":cfg.recovery.automatic,"limit":LIMIT}),
            );
        }
        Action::Save => Kind::Manual,
        Action::Automatic(_) => {
            if history.entries.first().is_some_and(|e| e.values == current) {
                return Ok(Value::Null);
            }
            Kind::Auto
        }
        Action::Restore {
            snapshot,
            key,
            expect,
        } => {
            if expect != revision {
                return Err(STALE);
            }
            let value = history
                .entries
                .iter()
                .find(|e| e.id == snapshot)
                .and_then(|e| e.values.get(key))
                .ok_or(STALE)?;
            update = Some(patch(&source, key, value, current.clone())?);
            Kind::Before
        }
    };
    history.push(&current, kind)?;
    let out = serde_json::to_vec(&history).map_err(|_| STORAGE)?;
    if out.len() > MAX as usize {
        return Err(STORAGE);
    }
    // A restore must not replace the live file if the undo point failed.
    history_lock
        .replace_checked(&out, || match (read(&path, true), &bytes) {
            (Ok(now), Some(old)) if now == *old => Ok(()),
            (Err(e), None) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            _ => Err(io::ErrorKind::InvalidData.into()),
        })
        .map_err(|_| STORAGE)?;
    if let Some(text) = update {
        config_lock
            .replace_checked(text.as_bytes(), || {
                if read(config, false)? != source.as_bytes() {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Ok(())
            })
            .map_err(|_| "Could not replace the settings. Refresh Recovery.")?;
    }
    Ok(json!({"entries":&history.entries[..1]}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };
    struct Store {
        _root: tempfile::TempDir,
        config: PathBuf,
        state: PathBuf,
    }
    impl Store {
        fn new(text: &str) -> Self {
            let root = tempfile::tempdir().expect("private fixture");
            let config = root.path().join("config.toml");
            fs::write(&config, text).expect("fixture");
            let state = root.path().join("rusti");
            Self {
                _root: root,
                config,
                state,
            }
        }
        fn run(&self, a: Action<'_>) -> Result<Value> {
            perform(&self.config, &self.state, a)
        }
        fn history(&self) -> PathBuf {
            self.state
                .join("recovery")
                .read_dir()
                .expect("dir")
                .next()
                .expect("entry")
                .expect("history")
                .path()
        }
        fn restore(&self, v: &Value, key: &str) -> Result<Value> {
            self.run(Action::Restore {
                snapshot: v["entries"][0]["id"].as_str().expect("snapshot"),
                expect: v["revision"].as_str().expect("revision"),
                key,
            })
        }
    }

    #[test]
    fn only_accepted_settings_are_saved_once_and_opt_out_is_respected() {
        let s =
            Store::new("[services]\nlock_command='unrelated-text'\n[dock]\nlive_previews=false");
        let mut cfg = Config::default();
        for _ in 0..2 {
            s.run(Action::Automatic(&cfg)).expect("auto");
        }
        let h = s.history();
        assert_eq!(h.metadata().expect("private").mode() & 0o777, 0o600);
        assert_eq!(
            h.parent().expect("dir").metadata().expect("mode").mode() & 0o777,
            0o700
        );
        let text = fs::read_to_string(&h).expect("data");
        assert!(!text.contains("unrelated") && !text.contains("live_previews"));
        fs::write(&s.config, "[bar]\nwidth=66\n").expect("unaccepted edit");
        s.run(Action::Automatic(&cfg)).expect("stale auto");
        fs::write(&s.config, "[bar]\nwidth=66\n[recovery]\nautomatic=false").expect("opt out");
        cfg.bar.width = 66;
        s.run(Action::Automatic(&cfg)).expect("disabled");
        assert_eq!(
            s.run(Action::List).expect("history")["entries"]
                .as_array()
                .expect("array")
                .len(),
            1
        );
        assert_eq!(fs::read_to_string(h).expect("unchanged"), text);
    }

    #[test]
    fn patches_one_field_and_preserves_a_reversible_checkpoint() {
        let s = Store::new(
            "[bar]\nwidth=45\n[control_center]\ntiles=[{timer='focus', label='Quiet',minutes=25}, 'desk']\n",
        );
        s.run(Action::Save).expect("save");
        let now = "[bar]\r\nwidth = 38 # stay\r\nopacity = 0.3\r\n[dock]\r\nlive_previews = false";
        fs::write(&s.config, now).expect("edit");
        let v = s.run(Action::List).expect("list");
        assert!(s.restore(&v, "services.lock_command").is_err());
        s.restore(&v, "bar.width").expect("restore");
        assert_eq!(
            fs::read_to_string(&s.config).expect("current"),
            now.replace("38", "45")
        );
        assert!(s.restore(&v, "bar.width").is_err());
        let next = s.run(Action::List).expect("list");
        assert_eq!(next["entries"][0]["kind"], "before");
        s.restore(&next, "bar.width").expect("undo");
        assert_eq!(fs::read_to_string(&s.config).expect("undo"), now);
        s.restore(&v, "control_center.tiles")
            .expect("restore timer");
        let actual = s.run(Action::List).expect("check");
        assert_eq!(
            actual["current"]["control_center.tiles"],
            v["entries"][0]["values"]["control_center.tiles"]
        );
        assert_eq!(actual["current"]["bar.width"], 38);
    }

    #[test]
    fn collisions_damage_and_links_never_clobber_the_live_file() {
        let s = Store::new("# defaults");
        s.run(Action::Save).expect("save");
        let old = "[bar]\nwidth=48";
        fs::write(&s.config, old).expect("edit");
        let v = s.run(Action::List).expect("list");
        let h = s.history();
        let data = fs::read_to_string(&h).expect("saved data");
        let rejected = || {
            assert!(s.restore(&v, "bar.width").is_err());
            assert_eq!(fs::read_to_string(&s.config).expect("live"), old);
        };
        let concurrent = LockedTarget::acquire(&h).expect("lock");
        rejected();
        drop(concurrent);
        fs::set_permissions(&h, fs::Permissions::from_mode(0o644)).expect("chmod");
        rejected();
        fs::set_permissions(&h, fs::Permissions::from_mode(0o600)).expect("chmod");
        fs::write(&h, data.replace("\"bar.width\":36", "\"bar.width\":30")).expect("damage");
        rejected();
        fs::write(&h, "{").expect("corrupt");
        rejected();
        fs::remove_file(&h).expect("fixture only");
        symlink(&s.config, &h).expect("link");
        rejected();
        fs::write(&s.config, "[bar]\nwidth='oops'").expect("bad config");
        assert!(s.run(Action::Save).is_err());
    }

    #[test]
    fn bounded_newest_first_even_for_fractional_opacity() {
        let s = Store::new("# defaults");
        for n in 0..40 {
            fs::write(
                &s.config,
                format!("[bar]\nwidth={}\nopacity={}", n + 25, f64::from(n) / 43.1),
            )
            .expect("edit");
            s.run(Action::Save).expect("save");
        }
        let v = s.run(Action::List).expect("list");
        let rows = v["entries"].as_array().expect("history");
        assert_eq!(rows.len(), LIMIT);
        assert_eq!(rows[0]["values"]["bar.width"], 64);
        assert_eq!(rows[LIMIT - 1]["values"]["bar.width"], 33);
    }
}
