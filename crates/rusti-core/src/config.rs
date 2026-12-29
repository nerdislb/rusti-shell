//! Configuration types, XDG path resolution, and resilient reloadable store.

use std::collections::HashSet;
use std::env;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::de::{self, DeserializeOwned, Deserializer, Visitor};
use serde::{Deserialize, Serialize, Serializer};
use thiserror::Error;

/// Error returned while reading, validating, or parsing `config.toml` or `theme.toml`.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// Failed to read an existing configuration file from disk.
    #[error("failed to read {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// A configuration file was empty or whitespace-only during reload.
    #[error("configuration file {path} is empty")]
    Empty { path: PathBuf },
    /// A previously loaded configuration file was missing during reload.
    #[error("configuration file {path} is missing during reload")]
    Missing { path: PathBuf },
    /// Failed to deserialize or validate TOML contents from a configuration file.
    #[error("failed to parse {path}: {}", source.message())]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
}

/// Top-level `rusti` runtime configuration loaded from `config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub recovery: crate::recovery::Preferences,
    pub control_center: crate::panel::Panel,
    pub appearance: AppearanceConfig,
    pub laptop: LaptopConfig,
    pub battery: BatteryConfig,
    pub notifications: NotificationConfig,
    pub muted_apps: std::collections::BTreeMap<String, bool>,
    pub bar: BarConfig,
    pub clock: ClockConfig,
    pub calendar: CalendarConfig,
    pub dock: DockConfig,
    #[serde(default)]
    pub services: ServicesConfig,
    pub launcher: LauncherConfig,
    pub animations: AnimationConfig,
    #[serde(deserialize_with = "crate::widget::deserialize_widgets")]
    pub widgets: std::collections::BTreeMap<String, crate::widget::WidgetConfig>,
    /// Explicit placements. Installing extension data alone never enables it.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub bar_extensions: std::collections::BTreeMap<String, bool>,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub desktop_widgets: std::collections::BTreeMap<String, bool>,
    pub widget_visibility: std::collections::BTreeMap<String, bool>,
    pub agents: AgentsConfig,
    pub capture: CaptureConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BatteryConfig {
    pub warnings: bool,
    #[serde(deserialize_with = "battery_threshold")]
    pub threshold: u8,
    pub power_saver: bool,
}

impl Default for BatteryConfig {
    fn default() -> Self {
        Self {
            warnings: true,
            threshold: 20,
            power_saver: false,
        }
    }
}

fn battery_threshold<'de, D: Deserializer<'de>>(d: D) -> Result<u8, D::Error> {
    match u8::deserialize(d)? {
        value @ 1..=50 => Ok(value),
        _ => Err(de::Error::custom(
            "battery.threshold must be between 1 and 50 percent",
        )),
    }
}

impl Config {
    #[must_use]
    pub fn muted_app_names(&self) -> std::collections::BTreeSet<String> {
        self.muted_apps
            .iter()
            .filter(|(_, muted)| **muted)
            .map(|(name, _)| name.clone())
            .collect()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotificationConfig {
    pub fullscreen_dnd: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LaptopConfig {
    pub automatic: bool,
    #[serde(deserialize_with = "laptop_brightness")]
    pub desk_brightness: Option<u8>,
    #[serde(deserialize_with = "laptop_brightness")]
    pub travel_brightness: Option<u8>,
}

fn laptop_brightness<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u8>, D::Error> {
    match u8::deserialize(d)? {
        v @ 1..=100 => Ok(Some(v)),
        _ => Err(de::Error::custom("laptop brightness must be 1–100")),
    }
}

#[test]
fn battery_threshold_rejects_invalid_values_and_typos() {
    for field in [
        "threshold=0",
        "threshold=51",
        "threshold=-1",
        "power_save=true",
    ] {
        assert!(
            toml::from_str::<Config>(&format!("[battery]\n{field}")).is_err(),
            "{field}"
        );
    }
}

#[test]
fn laptop_is_opt_in_with_optional_safe_brightness() {
    let default = toml::from_str::<Config>("").expect("default");
    assert!(!default.laptop.automatic);
    let cfg =
        toml::from_str::<Config>("[laptop]\nautomatic=true\ntravel_brightness=35").expect("travel");
    assert_eq!(cfg.laptop.travel_brightness, Some(35));
    assert_eq!(cfg.laptop.desk_brightness, None);
    for value in [0, 101] {
        assert!(toml::from_str::<Config>(&format!("[laptop]\ndesk_brightness={value}")).is_err());
    }
}

/// Native shell motion, independent of compositor animations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnimationConfig {
    pub enabled: bool,
    #[serde(deserialize_with = "animation_duration")]
    pub duration_ms: u32,
    #[serde(deserialize_with = "animation_intensity")]
    pub intensity: u8,
}

impl Default for AnimationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            duration_ms: 150,
            intensity: 100,
        }
    }
}

fn animation_duration<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    match u32::deserialize(d)? {
        ms @ 100..=200 => Ok(ms),
        _ => Err(serde::de::Error::custom("duration_ms must be 100–200")),
    }
}

fn animation_intensity<'de, D: Deserializer<'de>>(d: D) -> Result<u8, D::Error> {
    match u8::deserialize(d)? {
        percent @ 0..=100 => Ok(percent),
        _ => Err(serde::de::Error::custom("intensity must be 0–100")),
    }
}

/// Wallpaper collection used for filtering and optional periodic rotation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WallpaperCollection {
    /// All supported local images in the active wallpaper directory.
    #[default]
    All,
    /// Only images explicitly marked as favorites by the user.
    Favorites,
}

impl std::fmt::Display for WallpaperCollection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::All => f.write_str("all"),
            Self::Favorites => f.write_str("favorites"),
        }
    }
}

impl std::str::FromStr for WallpaperCollection {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "all" => Ok(Self::All),
            "favorites" => Ok(Self::Favorites),
            _ => Err("expected all or favorites"),
        }
    }
}

fn wallpaper_rotation_secs<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    match u64::deserialize(d)? {
        0 => Ok(0),
        secs @ 10..=86_400 => Ok(secs),
        _ => Err(serde::de::Error::custom(
            "wallpaper_rotation_secs must be 0 (disabled) or 10–86400",
        )),
    }
}

const MAX_PROJECT_SHORTCUTS: usize = 64;
const MAX_PROJECT_NAME_BYTES: usize = 128;
const MAX_PROJECT_ARGS: usize = 16;
const MAX_PROJECT_ARG_BYTES: usize = 4096;
const MAX_PROJECT_APPS: usize = 8;
const MAX_PROJECT_WORKSPACE_BYTES: usize = 64;

/// Configured project shortcut launched with a literal argument array (no shell expansion).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectShortcutConfig {
    /// Human-readable project name displayed and searched in the launcher.
    pub name: String,
    /// Optional absolute working directory (verified symlink-free at launch).
    #[serde(default)]
    pub path: PathBuf,
    /// Literal program and arguments executed for this shortcut (never interpolated from queries).
    pub command: Vec<String>,
    /// Optional name of the workspace the project opens on.
    #[serde(default)]
    pub workspace: String,
    /// Further literal argument arrays started after `command`, in the same `path`.
    #[serde(default, deserialize_with = "project_apps")]
    pub apps: Vec<Vec<String>>,
}

fn project_apps<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Vec<String>>, D::Error> {
    // The default type error would quote the configured value.
    Vec::<Vec<String>>::deserialize(d).map_err(|_| {
        serde::de::Error::custom("launcher.projects[].apps must be an array of argument arrays")
    })
}

fn validate_project_argv<E: serde::de::Error>(argv: &[String], field: &str) -> Result<(), E> {
    if argv.is_empty() || argv.len() > MAX_PROJECT_ARGS {
        return Err(E::custom(format!(
            "launcher.projects[].{field} must contain 1–{MAX_PROJECT_ARGS} arguments"
        )));
    }
    let program = argv[0].as_str();
    if program.trim().is_empty() || program == "-" || program.contains('=') {
        return Err(E::custom(format!(
            "launcher.projects[].{field}[0] must be a valid executable name or path"
        )));
    }
    if argv
        .iter()
        .any(|arg| arg.len() > MAX_PROJECT_ARG_BYTES || arg.chars().any(char::is_control))
    {
        return Err(E::custom(format!(
            "launcher.projects[].{field} arguments must not contain control characters or exceed {MAX_PROJECT_ARG_BYTES} bytes"
        )));
    }
    Ok(())
}

fn validate_project_shortcuts<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Vec<ProjectShortcutConfig>, D::Error> {
    let projects = Vec::<ProjectShortcutConfig>::deserialize(d)?;
    if projects.len() > MAX_PROJECT_SHORTCUTS {
        return Err(serde::de::Error::custom(format!(
            "at most {MAX_PROJECT_SHORTCUTS} launcher.projects entries are allowed"
        )));
    }
    for project in &projects {
        let trimmed = project.name.trim();
        if trimmed.is_empty()
            || project.name.len() > MAX_PROJECT_NAME_BYTES
            || project.name.chars().any(char::is_control)
        {
            return Err(serde::de::Error::custom(
                "launcher.projects[].name must be non-empty single-line text up to 128 bytes",
            ));
        }
        if !project.path.as_os_str().is_empty() {
            let Some(raw) = project.path.to_str() else {
                return Err(serde::de::Error::custom(
                    "launcher.projects[].path must be valid UTF-8",
                ));
            };
            if !raw.starts_with('/')
                || raw.len() > MAX_PROJECT_ARG_BYTES
                || raw.chars().any(char::is_control)
                || (raw.len() > 1
                    && raw[1..]
                        .split('/')
                        .any(|seg| seg.is_empty() || seg == "." || seg == ".."))
            {
                return Err(serde::de::Error::custom(
                    "launcher.projects[].path must be a normalized absolute path",
                ));
            }
        }
        validate_project_argv(&project.command, "command")?;
        if project.apps.len() > MAX_PROJECT_APPS {
            return Err(serde::de::Error::custom(format!(
                "launcher.projects[].apps may contain at most {MAX_PROJECT_APPS} commands"
            )));
        }
        for app in &project.apps {
            validate_project_argv(app, "apps[]")?;
        }
        if project.workspace.trim() != project.workspace
            || project.workspace.len() > MAX_PROJECT_WORKSPACE_BYTES
            || project.workspace.chars().any(char::is_control)
        {
            return Err(serde::de::Error::custom(format!(
                "launcher.projects[].workspace must be a single-line name up to {MAX_PROJECT_WORKSPACE_BYTES} bytes without surrounding spaces"
            )));
        }
    }
    Ok(projects)
}

const MAX_SEARCH_DIRS: usize = 16;
const MAX_SEARCH_DIR_BYTES: usize = 4096;

fn is_normalized_non_root_abs_path(path: &Path) -> bool {
    let Some(raw) = path.to_str() else {
        return false;
    };
    if raw.len() < 2
        || raw.len() > MAX_SEARCH_DIR_BYTES
        || !raw.starts_with('/')
        || raw.chars().any(char::is_control)
    {
        return false;
    }
    raw[1..]
        .split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

fn validate_note_dirs<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<PathBuf>, D::Error> {
    validate_search_dirs(d, "note_dirs")
}

fn validate_file_dirs<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<PathBuf>, D::Error> {
    validate_search_dirs(d, "file_dirs")
}

// Errors name the key, never a configured folder: they reach the log and `status`.
fn validate_search_dirs<'de, D: Deserializer<'de>>(
    d: D,
    key: &str,
) -> Result<Vec<PathBuf>, D::Error> {
    let dirs = Vec::<PathBuf>::deserialize(d).map_err(|_| {
        serde::de::Error::custom(format!("launcher.{key} must be an array of folder paths"))
    })?;
    if dirs.len() > MAX_SEARCH_DIRS {
        return Err(serde::de::Error::custom(format!(
            "launcher.{key} may contain at most {MAX_SEARCH_DIRS} folders"
        )));
    }
    let mut seen = HashSet::with_capacity(dirs.len());
    for dir in &dirs {
        if !is_normalized_non_root_abs_path(dir) {
            return Err(serde::de::Error::custom(format!(
                "launcher.{key} entries must be normalized non-root absolute UTF-8 paths without control characters, `.`, `..`, trailing `/`, or `//`",
            )));
        }
        if !seen.insert(dir.clone()) {
            return Err(serde::de::Error::custom(format!(
                "launcher.{key} must not contain duplicate folder paths",
            )));
        }
    }
    Ok(dirs)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LauncherConfig {
    pub project_colors: std::collections::BTreeMap<String, crate::panel::ProjectColor>,
    pub wallpaper_dir: PathBuf,
    pub wallpaper_command: Vec<String>,
    /// Derive contrast-checked accent colors automatically when applying a wallpaper.
    pub wallpaper_accents: bool,
    /// Also update `umbriel-colors.toml` automatically when wallpaper accents change or reset.
    pub export_umbriel_colors: bool,
    /// Optional automatic wallpaper rotation interval in seconds (`0` disables rotation).
    #[serde(deserialize_with = "wallpaper_rotation_secs")]
    pub wallpaper_rotation_secs: u64,
    /// Collection rotated when `wallpaper_rotation_secs > 0` (`all` or `favorites`).
    pub wallpaper_rotation_collection: WallpaperCollection,
    /// Optional configured project shortcuts (`[[launcher.projects]]`).
    #[serde(deserialize_with = "validate_project_shortcuts")]
    pub projects: Vec<ProjectShortcutConfig>,
    /// Opt-in list of local note folders searched on demand in the launcher's `Notes` mode.
    /// Empty by default (disabled until configured by the user).
    #[serde(deserialize_with = "validate_note_dirs")]
    pub note_dirs: Vec<PathBuf>,
    /// Folders whose files the launcher's `Files` mode shows. Empty means the home directory.
    #[serde(deserialize_with = "validate_file_dirs")]
    pub file_dirs: Vec<PathBuf>,
    /// Include paths with hidden components in `Files` results.
    pub file_hidden: bool,
}

/// Optional read-only list of coding agents. An empty `command` turns it off.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentsConfig {
    /// Long-lived program printing herdr-core events as JSON lines.
    #[serde(deserialize_with = "agent_argv")]
    pub command: Vec<String>,
    /// Do not run `command` while this path is missing. Empty means always run it.
    pub socket: PathBuf,
    /// Program that shows one agent. The terminal address is appended as the last argument.
    #[serde(deserialize_with = "agent_argv")]
    pub focus: Vec<String>,
    /// App ID of the window to focus afterwards.
    pub window: String,
    pub notify: bool,
}

fn agent_argv<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    // The default type error would quote the configured value.
    let argv = Vec::<String>::deserialize(d)
        .map_err(|_| de::Error::custom("agents commands must be arrays of strings"))?;
    if argv
        .first()
        .is_some_and(|program| program.trim().is_empty())
        || argv.len() > MAX_PROJECT_ARGS
        || argv
            .iter()
            .any(|arg| arg.len() > MAX_PROJECT_ARG_BYTES || arg.chars().any(char::is_control))
    {
        return Err(de::Error::custom(
            "agents commands need a program and at most 16 arguments without control characters",
        ));
    }
    Ok(argv)
}

/// Screenshots, screen recordings and the result card shown after a capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CaptureConfig {
    /// Absolute folder for saved screenshots; empty selects `Screenshots` in the XDG pictures folder.
    #[serde(deserialize_with = "capture_dir")]
    pub screenshot_dir: PathBuf,
    /// Absolute folder for recordings; empty selects `Recordings` in the XDG videos folder.
    #[serde(deserialize_with = "capture_dir")]
    pub recording_dir: PathBuf,
    /// Lifetime of the result card in milliseconds; `0` only copies and never shows a card.
    #[serde(deserialize_with = "capture_timeout")]
    pub card_timeout_ms: u64,
    /// Image editor argv; the image path is appended.
    #[serde(deserialize_with = "capture_command")]
    pub editor: Vec<String>,
    /// Text recognition argv; the image path and `stdout` are appended.
    #[serde(deserialize_with = "capture_command")]
    pub ocr: Vec<String>,
    /// Record the default audio output along with the screen.
    pub audio: bool,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            screenshot_dir: PathBuf::new(),
            recording_dir: PathBuf::new(),
            card_timeout_ms: 6000,
            editor: Vec::new(),
            ocr: Vec::new(),
            audio: false,
        }
    }
}

// Errors reach `rustictl status`, so they never quote the rejected value.
fn capture_dir<'de, D: Deserializer<'de>>(d: D) -> Result<PathBuf, D::Error> {
    let dir = PathBuf::deserialize(d)
        .map_err(|_| de::Error::custom("capture folders must be strings"))?;
    if dir.as_os_str().is_empty() || is_normalized_non_root_abs_path(&dir) {
        Ok(dir)
    } else {
        Err(de::Error::custom(
            "capture folders must be empty or normalized absolute paths without a trailing /",
        ))
    }
}

fn capture_timeout<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    match u64::deserialize(d)? {
        0 => Ok(0),
        ms @ 1000..=120_000 => Ok(ms),
        _ => Err(de::Error::custom(
            "capture.card_timeout_ms must be 0 (no card) or 1000–120000",
        )),
    }
}

fn capture_command<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let argv = Vec::<String>::deserialize(d)
        .map_err(|_| de::Error::custom("capture commands must be arrays of strings"))?;
    let valid = argv.len() <= MAX_PROJECT_ARGS
        && argv
            .first()
            .is_none_or(|program| !program.trim().is_empty())
        && argv
            .iter()
            .all(|arg| arg.len() <= MAX_PROJECT_ARG_BYTES && !arg.chars().any(char::is_control));
    if valid {
        Ok(argv)
    } else {
        Err(de::Error::custom(
            "capture commands need a program and at most 16 single-line arguments",
        ))
    }
}

/// Identifier of a bar module placed in `start`, `center`, `end`, or inside a group.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ModuleId {
    Clock,
    Workspaces,
    Dock,
    Notifications,
    Tray,
    System,
    Status,
    LidAwake,
    Caffeine,
    Agents,
    Widget(String),
    Group(String),
}

impl fmt::Display for ModuleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Clock => f.write_str("clock"),
            Self::Workspaces => f.write_str("workspaces"),
            Self::Dock => f.write_str("dock"),
            Self::Notifications => f.write_str("notifications"),
            Self::Tray => f.write_str("tray"),
            Self::System => f.write_str("system"),
            Self::Status => f.write_str("status"),
            Self::LidAwake => f.write_str("lid-awake"),
            Self::Caffeine => f.write_str("caffeine"),
            Self::Agents => f.write_str("agents"),
            Self::Widget(id) => write!(f, "widget:{id}"),
            Self::Group(id) => write!(f, "group:{id}"),
        }
    }
}

/// Error returned when parsing an invalid [`ModuleId`] string.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ParseModuleIdError {
    #[error("group module id cannot be empty")]
    EmptyGroupId,
    #[error(
        "unknown module id `{0}` (expected clock, workspaces, dock, notifications, tray, system, status, lid-awake, caffeine, agents, widget:<id>, or group:<id>)"
    )]
    Unknown(String),
}

impl FromStr for ModuleId {
    type Err = ParseModuleIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "clock" => Ok(Self::Clock),
            "workspaces" => Ok(Self::Workspaces),
            "dock" => Ok(Self::Dock),
            "notifications" => Ok(Self::Notifications),
            "tray" => Ok(Self::Tray),
            "system" => Ok(Self::System),
            "status" => Ok(Self::Status),
            "lid-awake" => Ok(Self::LidAwake),
            "caffeine" => Ok(Self::Caffeine),
            "agents" => Ok(Self::Agents),
            other => {
                if let Some(id) = other.strip_prefix("widget:")
                    && crate::widget::valid_id(id)
                {
                    return Ok(Self::Widget(id.to_owned()));
                }
                if let Some(id) = other.strip_prefix("group:") {
                    if id.trim().is_empty() {
                        return Err(ParseModuleIdError::EmptyGroupId);
                    }
                    return Ok(Self::Group(id.to_owned()));
                }
                Err(ParseModuleIdError::Unknown(other.to_owned()))
            }
        }
    }
}

impl Serialize for ModuleId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ModuleId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ModuleIdVisitor;

        impl Visitor<'_> for ModuleIdVisitor {
            type Value = ModuleId;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "a module id string such as \"clock\", \"workspaces\", \"dock\", or \"group:<id>\"",
                )
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                value.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_str(ModuleIdVisitor)
    }
}

/// Configuration for a collapsible group of bar modules referenced as `group:<id>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupConfig {
    pub id: String,
    #[serde(default)]
    pub modules: Vec<ModuleId>,
    #[serde(default)]
    pub collapsed: bool,
}

/// Keep the original left bar as the default for existing configurations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BarLayout {
    #[default]
    Left,
    EmberSlim,
}

/// An explicit public forecast point. No automatic location lookup.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForecastLocation {
    pub city: String,
    pub latitude: f64,
    pub longitude: f64,
}

/// Bar geometry and module layout configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BarConfig {
    pub layout: BarLayout,
    /// Let windows use the entire output under the Ember Slim dock.
    pub auto_hide: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weather: Option<ForecastLocation>,
    #[serde(deserialize_with = "deserialize_bar_width")]
    pub width: u32,
    #[serde(deserialize_with = "deserialize_bar_opacity")]
    pub opacity: f64,
    pub start: Vec<ModuleId>,
    pub center: Vec<ModuleId>,
    pub end: Vec<ModuleId>,
    pub groups: Vec<GroupConfig>,
}

impl BarConfig {
    #[must_use]
    pub const fn ember(&self) -> bool {
        matches!(self.layout, BarLayout::EmberSlim)
    }

    /// Minimum allowed bar width in logical pixels.
    pub const MIN_WIDTH: u32 = 24;
    /// Maximum allowed bar width in logical pixels.
    pub const MAX_WIDTH: u32 = 96;
    /// Default bar width in logical pixels.
    pub const DEFAULT_WIDTH: u32 = 36;
    /// Default bar surface opacity.
    pub const DEFAULT_OPACITY: f64 = 0.75;

    /// Returns the bar width clamped to [`Self::MIN_WIDTH`]..=[`Self::MAX_WIDTH`].
    #[must_use]
    pub const fn clamped_width(&self) -> u32 {
        if self.width < Self::MIN_WIDTH {
            Self::MIN_WIDTH
        } else if self.width > Self::MAX_WIDTH {
            Self::MAX_WIDTH
        } else {
            self.width
        }
    }
}

impl Default for BarConfig {
    fn default() -> Self {
        Self {
            layout: BarLayout::default(),
            auto_hide: false,
            weather: None,
            width: Self::DEFAULT_WIDTH,
            opacity: Self::DEFAULT_OPACITY,
            start: vec![ModuleId::Clock, ModuleId::Workspaces],
            center: vec![ModuleId::Dock],
            end: vec![ModuleId::Status],
            groups: Vec::new(),
        }
    }
}

fn deserialize_bar_width<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = u32::deserialize(deserializer)?;
    Ok(raw.clamp(BarConfig::MIN_WIDTH, BarConfig::MAX_WIDTH))
}

fn deserialize_bar_opacity<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = f64::deserialize(deserializer)?;
    if !raw.is_finite() {
        return Ok(BarConfig::DEFAULT_OPACITY);
    }
    Ok(raw.clamp(0.0, 1.0))
}

/// Optional read-only refresh and next-event clock tooltip.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CalendarConfig {
    pub icloud_helper: Option<PathBuf>,
    pub auto_sync: bool,
    pub show_next: bool,
}

/// Vertical clock display and tooltip formatting configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClockConfig {
    pub format_hour: String,
    pub format_minute: String,
    pub tooltip_format: String,
}

impl Default for ClockConfig {
    fn default() -> Self {
        Self {
            format_hour: "%H".to_owned(),
            format_minute: "%M".to_owned(),
            tooltip_format: "%A, %d %B %Y".to_owned(),
        }
    }
}

/// Dock behavior and icon sizing configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockConfig {
    pub live_previews: bool,
    pub pinned: Vec<String>,
    pub icon_size: i32,
}

impl Default for DockConfig {
    fn default() -> Self {
        Self {
            pinned: Vec::new(),
            live_previews: true,
            icon_size: 18,
        }
    }
}

/// System services, OSD timing, step sizes, and session lock configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServicesConfig {
    pub metrics_interval_secs: u64,
    pub osd_timeout_ms: u64,
    pub audio_step_percent: u8,
    pub brightness_step_percent: u8,
    pub max_volume_percent: u16,
    pub lock_command: String,
}

impl Default for ServicesConfig {
    fn default() -> Self {
        Self {
            metrics_interval_secs: 4,
            osd_timeout_ms: 1800,
            audio_step_percent: 5,
            brightness_step_percent: 5,
            max_volume_percent: 100,
            lock_command: "swaylock -f".to_owned(),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AppearanceConfig {
    pub profile: ColorProfile,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorProfile {
    #[default]
    Custom,
    Mist,
    Ink,
    Sage,
    Ember,
}

impl ColorProfile {
    /// A fixed palette is an in-memory overlay, never a rewrite of theme.toml.
    pub fn apply(self, theme: &mut ThemeConfig) {
        let [bg, surface, hover, fg, muted, accent, border] = match self {
            Self::Custom => return,
            Self::Mist => [
                "#131b26", "#1c2838", "#29394c", "#eef5ff", "#abbfd7", "#99c5f5", "#384e65",
            ],
            Self::Ink => [
                "#100f19", "#1b1929", "#2c2841", "#f3efff", "#b3abc9", "#b3a5ff", "#403854",
            ],
            Self::Sage => [
                "#101b19", "#192924", "#263b34", "#e8f7ef", "#a5c1b6", "#92d7b4", "#35554a",
            ],
            Self::Ember => [
                "#1b1515", "#2c201e", "#422e28", "#fff2e9", "#d2b3a5", "#ffb486", "#5e4138",
            ],
        };
        theme.bg = bg.into();
        theme.surface = surface.into();
        theme.surface_hover = hover.into();
        theme.fg = fg.into();
        theme.muted = muted.into();
        theme.accent = accent.into();
        theme.border = border.into();
        theme.warning = "#ffd479".into();
        theme.error = "#ff90a4".into();
    }
}

/// Semantic dark minimal theme tokens loaded from `theme.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeConfig {
    #[serde(deserialize_with = "deserialize_theme_color")]
    pub bg: String,
    #[serde(deserialize_with = "deserialize_theme_color")]
    pub surface: String,
    #[serde(deserialize_with = "deserialize_theme_color")]
    pub surface_hover: String,
    #[serde(deserialize_with = "deserialize_theme_color")]
    pub fg: String,
    #[serde(deserialize_with = "deserialize_theme_color")]
    pub muted: String,
    #[serde(deserialize_with = "deserialize_theme_color")]
    pub accent: String,
    #[serde(deserialize_with = "deserialize_theme_color")]
    pub warning: String,
    #[serde(deserialize_with = "deserialize_theme_color")]
    pub error: String,
    #[serde(deserialize_with = "deserialize_theme_color")]
    pub border: String,
    pub radius: u32,
    pub font_clock: String,
    pub font_ui: String,
}

fn deserialize_theme_color<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    validate_theme_color(&raw).map_err(de::Error::custom)?;
    Ok(raw.trim().to_owned())
}

fn validate_theme_color(value: &str) -> Result<(), &'static str> {
    if value.trim().is_empty() {
        return Err("theme color cannot be empty or whitespace-only");
    }
    if value.contains("/*") || value.contains("*/") {
        return Err("theme color cannot contain CSS comment tokens");
    }
    if !value.chars().all(is_allowed_theme_color_char) {
        return Err("theme color contains disallowed characters (allowed: [A-Za-z0-9#(),.% -])");
    }
    Ok(())
}

pub(crate) fn is_allowed_theme_color_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '#' | '(' | ')' | ',' | '.' | '%' | ' ' | '-')
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            bg: "#111318".to_owned(),
            surface: "#1a1d24".to_owned(),
            surface_hover: "#252a34".to_owned(),
            fg: "#e6e8ee".to_owned(),
            muted: "#8b92a1".to_owned(),
            accent: "#7aa2f7".to_owned(),
            warning: "#e0af68".to_owned(),
            error: "#f7768e".to_owned(),
            border: "#2b303b".to_owned(),
            radius: 10,
            font_clock: "EB Garamond".to_owned(),
            font_ui: "Adwaita Sans".to_owned(),
        }
    }
}

/// Resolved filesystem paths for `rusti` configuration and styling files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigPaths {
    pub dir: PathBuf,
    pub config_file: PathBuf,
    pub theme_file: PathBuf,
    pub style_file: PathBuf,
}

impl ConfigPaths {
    /// Builds standard file paths inside `dir`.
    #[must_use]
    pub fn from_dir(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        let config_file = dir.join("config.toml");
        let theme_file = dir.join("theme.toml");
        let style_file = dir.join("style.css");
        Self {
            dir,
            config_file,
            theme_file,
            style_file,
        }
    }

    /// Resolves the active configuration directory from environment variables:
    /// `RUSTI_CONFIG_DIR`, then `$XDG_CONFIG_HOME/rusti`, then `$HOME/.config/rusti`.
    #[must_use]
    pub fn resolve() -> Self {
        let rusti_config_dir = env::var("RUSTI_CONFIG_DIR").ok();
        let xdg_config_home = env::var("XDG_CONFIG_HOME").ok();
        let home = env::var("HOME").ok();
        Self::resolve_from_env(
            rusti_config_dir.as_deref(),
            xdg_config_home.as_deref(),
            home.as_deref(),
        )
    }

    /// Pure resolution helper honoring `RUSTI_CONFIG_DIR` -> `$XDG_CONFIG_HOME/rusti`
    /// -> `$HOME/.config/rusti`.
    #[must_use]
    pub fn resolve_from_env(
        rusti_config_dir: Option<&str>,
        xdg_config_home: Option<&str>,
        home: Option<&str>,
    ) -> Self {
        if let Some(dir) = non_empty_str(rusti_config_dir) {
            return Self::from_dir(dir);
        }
        if let Some(xdg) = non_empty_str(xdg_config_home) {
            return Self::from_dir(PathBuf::from(xdg).join("rusti"));
        }
        if let Some(home_dir) = non_empty_str(home) {
            return Self::from_dir(PathBuf::from(home_dir).join(".config").join("rusti"));
        }
        Self::from_dir(PathBuf::from(".config").join("rusti"))
    }
}

fn non_empty_str(value: Option<&str>) -> Option<&str> {
    value.filter(|s| !s.is_empty())
}

/// Reloadable holder of the latest valid [`Config`] and [`ThemeConfig`].
///
/// Missing or empty files fall back to defaults without error on initial startup
/// and while they have never held non-empty content. Malformed, unreadable,
/// vanished, or newly empty files (empty after non-empty content) during reload
/// leave the previously loaded valid state intact and record the error for
/// diagnostics.
#[derive(Debug, Clone)]
pub struct ConfigStore {
    paths: ConfigPaths,
    config: Config,
    theme: ThemeConfig,
    had_non_empty_config: bool,
    had_non_empty_theme: bool,
    using_fallback: bool,
    last_error: Option<String>,
}

impl ConfigStore {
    /// Loads `config.toml` and `theme.toml` from `paths`, falling back to
    /// defaults if files are missing or malformed (recording any load error in
    /// [`Self::last_error`]).
    #[must_use]
    pub fn load_or_default(paths: &ConfigPaths) -> Self {
        let mut store = Self {
            paths: paths.clone(),
            config: Config::default(),
            theme: ThemeConfig::default(),
            had_non_empty_config: false,
            had_non_empty_theme: false,
            using_fallback: true,
            last_error: None,
        };
        let _ = store.load_inner(false);
        store
    }

    /// Reloads both `config.toml` and `theme.toml` atomically.
    ///
    /// Returns `Ok(true)` if either the configuration or theme changed,
    /// `Ok(false)` if both remain identical, or `Err(ConfigError)` while
    /// preserving the previously active valid state and updating
    /// [`Self::last_error`].
    pub fn reload(&mut self) -> Result<bool, ConfigError> {
        self.load_inner(true)
    }

    fn load_inner(&mut self, is_reload: bool) -> Result<bool, ConfigError> {
        let (next_config, next_had_non_empty_config) = match load_toml_file::<Config>(
            &self.paths.config_file,
            self.had_non_empty_config,
            is_reload,
        ) {
            Ok(result) => result,
            Err(err) => {
                self.last_error = Some(err.to_string());
                return Err(err);
            }
        };

        let (mut next_theme, next_had_non_empty_theme) = match load_toml_file::<ThemeConfig>(
            &self.paths.theme_file,
            self.had_non_empty_theme,
            is_reload,
        ) {
            Ok(result) => result,
            Err(err) => {
                self.last_error = Some(err.to_string());
                return Err(err);
            }
        };

        next_config.appearance.profile.apply(&mut next_theme);
        // Even a recovery to identical defaults changes the privacy policy.
        let changed = self.using_fallback || next_config != self.config || next_theme != self.theme;
        self.using_fallback = false;
        self.config = next_config;
        self.theme = next_theme;
        self.had_non_empty_config = next_had_non_empty_config;
        self.had_non_empty_theme = next_had_non_empty_theme;
        self.last_error = None;
        Ok(changed)
    }

    /// True only until the first successful load. Absent optional files count
    /// as valid defaults. A rejected edit keeps the previously accepted policy.
    #[must_use]
    pub fn using_fallback(&self) -> bool {
        self.using_fallback
    }

    /// Returns the currently active valid configuration.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Returns the currently active valid theme tokens.
    #[must_use]
    pub fn theme(&self) -> &ThemeConfig {
        &self.theme
    }

    /// Returns the configuration paths watched by this store.
    #[must_use]
    pub fn paths(&self) -> &ConfigPaths {
        &self.paths
    }

    /// Returns the most recent reload error message, if the last load failed.
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }
}

fn load_toml_file<T>(
    path: &Path,
    had_non_empty: bool,
    is_reload: bool,
) -> Result<(T, bool), ConfigError>
where
    T: Default + DeserializeOwned,
{
    match fs::read_to_string(path) {
        Ok(contents) => {
            let is_non_empty = !contents.trim().is_empty();
            if is_reload && had_non_empty && !is_non_empty {
                return Err(ConfigError::Empty {
                    path: path.to_path_buf(),
                });
            }
            let parsed = toml::from_str(&contents).map_err(|source| ConfigError::Parse {
                path: path.to_path_buf(),
                source,
            })?;
            Ok((parsed, is_non_empty))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if is_reload && had_non_empty {
                return Err(ConfigError::Missing {
                    path: path.to_path_buf(),
                });
            }
            Ok((T::default(), false))
        }
        Err(source) => Err(ConfigError::Read {
            path: path.to_path_buf(),
            source,
        }),
    }
}
