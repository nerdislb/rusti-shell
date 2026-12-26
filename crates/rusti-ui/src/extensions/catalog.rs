//! An extension is display data. Only the existing trusted widget configuration
//! can name programs. A mirror can never start or keep a producer alive.
use crate::widget::placed_ids;
use rusti_core::{Config, widget::valid_id};
use rustix::fs::{Mode, OFlags, open, openat};
use serde::Deserialize;
use std::{fs::File, io::Read, os::unix::fs::MetadataExt, path::Path};

const LIMIT: u64 = 32768;
pub(crate) const MAX_PLACED: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Clock,
    Tasks,
    Note(String),
    Push,
    Mirror(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub id: String,
    pub title: String,
    pub source: Source,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct Catalog {
    custom: Vec<Entry>,
    invalid: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    version: u8,
    title: String,
    source: String,
    text: Option<String>,
}

fn plain(s: &str, max: usize) -> bool {
    rusti_core::widget::valid_panel_text(s, max * 4, true) && s.chars().count() <= max
}

fn parse(id: &str, value: toml::Value) -> Option<Entry> {
    if !valid_id(id) || matches!(id, "clock" | "tasks") || !value.is_table() {
        return None;
    }
    let spec: Spec = value.try_into().ok()?;
    if spec.version != 1 || !plain(&spec.title, 36) {
        return None;
    }
    let source = match (spec.source.as_str(), spec.text) {
        ("note", Some(value)) if plain(&value, 96) => Source::Note(value),
        ("push", None) => Source::Push,
        _ => return None,
    };
    Some(Entry {
        id: id.into(),
        title: spec.title,
        source,
    })
}

fn read(dir: &Path) -> Option<String> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let folder = match open(dir, flags | OFlags::DIRECTORY, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Some(String::new()),
        Err(_) => return None,
    };
    let meta = folder.metadata().ok()?;
    let uid = rustix::process::geteuid().as_raw();
    if meta.uid() != uid || meta.mode() & 0o022 != 0 {
        return None;
    }
    let file = match openat(&folder, "extensions.toml", flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Some(String::new()),
        Err(_) => return None,
    };
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.uid() != uid
        || meta.nlink() != 1
        || meta.mode() & 0o022 != 0
        || meta.len() > LIMIT
    {
        return None;
    }
    let mut raw = String::new();
    file.take(LIMIT + 1).read_to_string(&mut raw).ok()?;
    (raw.len() as u64 <= LIMIT).then_some(raw)
}

impl Catalog {
    pub fn load(dir: &Path) -> Self {
        let Some(table) = read(dir)
            .and_then(|s| toml::from_str::<toml::Table>(&s).ok())
            .filter(|t| t.len() <= 16)
        else {
            return Self {
                invalid: true,
                ..Self::default()
            };
        };
        let mut catalog = Self::default();
        for (id, value) in table {
            match parse(&id, value) {
                Some(entry) => catalog.custom.push(entry),
                None => catalog.invalid = true,
            }
        }
        catalog.custom.sort_by(|a, b| a.id.cmp(&b.id));
        catalog
    }

    pub fn entries(&self, config: &Config) -> (Vec<Entry>, bool) {
        let mut entries = vec![
            Entry {
                id: "clock".into(),
                title: "Clock & date".into(),
                source: Source::Clock,
            },
            Entry {
                id: "tasks".into(),
                title: "Desk tasks".into(),
                source: Source::Tasks,
            },
        ];
        let mut warning = self.invalid;
        for entry in &self.custom {
            if config.widgets.contains_key(&entry.id) {
                warning = true;
            } else {
                entries.push(entry.clone());
            }
        }
        let placed = placed_ids(config);
        for id in config.widgets.keys().filter(|id| placed.contains(*id)) {
            entries.push(Entry {
                id: format!("widget:{id}"),
                title: id.clone(),
                source: Source::Mirror(id.clone()),
            });
        }
        (entries, warning)
    }
}

impl Entry {
    pub fn on_bar(&self, c: &Config) -> bool {
        !matches!(self.source, Source::Mirror(_)) && c.bar_extensions.get(&self.id) == Some(&true)
    }
    pub fn on_desktop(&self, c: &Config) -> bool {
        c.desktop_widgets.get(&self.id) == Some(&true)
    }
}
