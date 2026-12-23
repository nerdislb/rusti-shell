//! Headless XDG `.desktop` entry scanner, icon resolver, and `Exec=` sanitizer.
//!
//! This module deliberately avoids GTK initialization so view-model and resolver
//! tests run cleanly without a Wayland display.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Fallback themed icon name used when an app cannot be resolved or its icon file is missing.
pub const FALLBACK_ICON_NAME: &str = "application-x-executable-symbolic";

/// Resolved icon specification consumed by the GTK4 bar dock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IconSpec {
    /// Icon name resolved from the active XDG/GTK icon theme.
    Named(String),
    /// Existing absolute image file path referenced by `Icon=`.
    File(PathBuf),
}

/// Parsed `[Desktop Entry]` metadata from a `.desktop` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopEntry {
    /// XDG desktop identifier without the `.desktop` suffix (subdirectories joined with `-`).
    pub desktop_id: String,
    /// Display name from `Name=` (falls back to `desktop_id` if absent).
    pub name: String,
    /// Raw `Icon=` value, if present and non-empty.
    pub icon: Option<String>,
    /// Raw `Exec=` value, if present and non-empty.
    pub exec: Option<String>,
    /// `StartupWMClass=` value, if present and non-empty.
    pub startup_wm_class: Option<String>,
    /// Whether `NoDisplay=true` is set in `[Desktop Entry]`.
    pub no_display: bool,
    /// Source `.desktop` file path on disk.
    pub path: PathBuf,
}

/// In-memory index of XDG `.desktop` application entries.
#[derive(Debug, Clone, Default)]
pub struct DesktopIndex {
    entries: Vec<DesktopEntry>,
    by_id_exact: HashMap<String, usize>,
    by_id_lower: HashMap<String, usize>,
    by_wmclass_exact: HashMap<String, usize>,
    by_wmclass_lower: HashMap<String, usize>,
}

impl DesktopIndex {
    /// Returns the default XDG application directories in precedence order:
    /// `$XDG_DATA_HOME/applications` (or `$HOME/.local/share/applications`),
    /// followed by each `<dir>/applications` from `$XDG_DATA_DIRS`
    /// (defaulting to `/usr/local/share:/usr/share`).
    #[must_use]
    pub fn default_xdg_dirs() -> Vec<PathBuf> {
        let xdg_data_home = env::var("XDG_DATA_HOME").ok();
        let home = env::var("HOME").ok();
        let xdg_data_dirs = env::var("XDG_DATA_DIRS").ok();
        Self::xdg_dirs_from_env(
            xdg_data_home.as_deref(),
            home.as_deref(),
            xdg_data_dirs.as_deref(),
        )
    }

    /// Pure XDG application directory resolver honoring `XDG_DATA_HOME`, `HOME`,
    /// and `XDG_DATA_DIRS` without mutating process environment variables.
    #[must_use]
    pub fn xdg_dirs_from_env(
        xdg_data_home: Option<&str>,
        home: Option<&str>,
        xdg_data_dirs: Option<&str>,
    ) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        let mut seen = HashSet::new();

        if let Some(data_home) = non_empty(xdg_data_home) {
            push_unique_app_dir(&mut dirs, &mut seen, PathBuf::from(data_home));
        } else if let Some(home_dir) = non_empty(home) {
            push_unique_app_dir(
                &mut dirs,
                &mut seen,
                PathBuf::from(home_dir).join(".local").join("share"),
            );
        }

        let system_dirs = non_empty(xdg_data_dirs).unwrap_or("/usr/local/share:/usr/share");
        for raw_dir in system_dirs.split(':') {
            if let Some(trimmed) = non_empty(Some(raw_dir)) {
                push_unique_app_dir(&mut dirs, &mut seen, PathBuf::from(trimmed));
            }
        }

        dirs
    }

    /// Scans the given application directories in order and builds a [`DesktopIndex`].
    ///
    /// Earlier directories take precedence on duplicate `desktop_id` values.
    /// Entries marked `Hidden=true` are omitted completely and mask same-ID entries
    /// from lower-priority directories per the XDG Desktop Entry Specification.
    #[must_use]
    pub fn scan_dirs(dirs: &[PathBuf]) -> Self {
        let mut index = Self::default();
        let mut seen_ids = HashSet::new();

        for root in dirs {
            if !root.is_dir() {
                continue;
            }
            let mut visited_dirs = HashSet::new();
            let mut files = Vec::new();
            collect_desktop_files(root, root, &mut visited_dirs, &mut files);

            for (desktop_id, path) in files {
                if seen_ids.contains(&desktop_id) {
                    continue;
                }
                let Ok(contents) = fs::read_to_string(&path) else {
                    continue;
                };
                match parse_desktop_file(&desktop_id, &path, &contents) {
                    ParsedDesktopFile::Entry(entry) => {
                        seen_ids.insert(desktop_id);
                        index.insert_entry(entry);
                    }
                    ParsedDesktopFile::Hidden => {
                        // XDG spec: Hidden=true masks the same desktop_id in lower-precedence dirs.
                        seen_ids.insert(desktop_id);
                    }
                    ParsedDesktopFile::Ignored => {}
                }
            }
        }

        index
    }

    fn insert_entry(&mut self, entry: DesktopEntry) {
        let idx = self.entries.len();
        let id_exact = entry.desktop_id.clone();
        let id_lower = entry.desktop_id.to_ascii_lowercase();
        let wmclass_exact = entry.startup_wm_class.clone();
        let wmclass_lower = entry
            .startup_wm_class
            .as_deref()
            .map(str::to_ascii_lowercase);

        self.entries.push(entry);

        self.by_id_exact.entry(id_exact).or_insert(idx);
        insert_preferred(&mut self.by_id_lower, id_lower, idx, &self.entries);

        if let Some(wm_exact) = wmclass_exact {
            insert_preferred(&mut self.by_wmclass_exact, wm_exact, idx, &self.entries);
        }
        if let Some(wm_lower) = wmclass_lower {
            insert_preferred(&mut self.by_wmclass_lower, wm_lower, idx, &self.entries);
        }
    }

    /// Returns all indexed non-hidden entries (including `NoDisplay=true` entries).
    #[must_use]
    pub fn entries(&self) -> &[DesktopEntry] {
        &self.entries
    }

    /// Returns entries suitable for user-facing app menus (`NoDisplay=false`).
    #[must_use]
    pub fn visible_entries(&self) -> Vec<&DesktopEntry> {
        self.entries.iter().filter(|e| !e.no_display).collect()
    }

    /// Resolves a [`DesktopEntry`] by exact `desktop_id`, lowercase `desktop_id`,
    /// exact `StartupWMClass`, or lowercase `StartupWMClass`.
    ///
    /// Lookup tries the trimmed raw `app_id` first so reverse-DNS IDs ending in
    /// `.desktop` (such as `org.telegram.desktop`) resolve directly; only on a miss
    /// is a single trailing `.desktop` suffix stripped and retried once.
    #[must_use]
    pub fn find_entry(&self, app_id: &str) -> Option<&DesktopEntry> {
        let trimmed = app_id.trim();
        if trimmed.is_empty() {
            return None;
        }

        if let Some(entry) = self.lookup_candidate(trimmed) {
            return Some(entry);
        }

        let stripped = strip_single_desktop_suffix(trimmed)?;
        self.lookup_candidate(stripped)
    }

    fn lookup_candidate(&self, candidate: &str) -> Option<&DesktopEntry> {
        if let Some(&idx) = self.by_id_exact.get(candidate) {
            return self.entries.get(idx);
        }

        let lower = candidate.to_ascii_lowercase();
        if let Some(&idx) = self.by_id_lower.get(&lower) {
            return self.entries.get(idx);
        }

        if let Some(&idx) = self.by_wmclass_exact.get(candidate) {
            return self.entries.get(idx);
        }

        if let Some(&idx) = self.by_wmclass_lower.get(&lower) {
            return self.entries.get(idx);
        }

        None
    }

    /// Resolves the icon for `app_id` using deterministic fallback rules:
    /// exact `desktop_id` -> lowercase `desktop_id` -> exact `StartupWMClass` ->
    /// lowercase `StartupWMClass` -> existing absolute `Icon=` file path ->
    /// themed icon name -> [`FALLBACK_ICON_NAME`].
    #[must_use]
    pub fn resolve_icon(&self, app_id: &str) -> IconSpec {
        if let Some(entry) = self.find_entry(app_id)
            && let Some(icon) = entry
                .icon
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            let path = Path::new(icon);
            if path.is_absolute() {
                if path.is_file() {
                    return IconSpec::File(path.to_path_buf());
                }
                return IconSpec::Named(FALLBACK_ICON_NAME.to_owned());
            }
            return IconSpec::Named(icon.to_owned());
        }

        IconSpec::Named(FALLBACK_ICON_NAME.to_owned())
    }

    /// Returns a launchable command string for `app_id` derived from `Exec=`,
    /// stripping XDG field codes and unescaping `%%`.
    #[must_use]
    pub fn launch_command(&self, app_id: &str) -> Option<String> {
        let entry = self.find_entry(app_id)?;
        let raw_exec = entry.exec.as_deref()?;
        sanitize_exec(raw_exec)
    }
}

/// Strips a single trailing `.desktop` suffix (case-insensitive) if the remaining
/// prefix is non-empty.
fn strip_single_desktop_suffix(trimmed: &str) -> Option<&str> {
    let suffix_len = ".desktop".len();
    if trimmed.len() <= suffix_len {
        return None;
    }
    let split_at = trimmed.len() - suffix_len;
    if trimmed.is_char_boundary(split_at) && trimmed[split_at..].eq_ignore_ascii_case(".desktop") {
        let prefix = &trimmed[..split_at];
        if !prefix.is_empty() {
            return Some(prefix);
        }
    }
    None
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn push_unique_app_dir(dirs: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, base: PathBuf) {
    let app_dir = base.join("applications");
    if seen.insert(app_dir.clone()) {
        dirs.push(app_dir);
    }
}

fn insert_preferred(
    map: &mut HashMap<String, usize>,
    key: String,
    idx: usize,
    entries: &[DesktopEntry],
) {
    match map.get(&key).copied() {
        None => {
            map.insert(key, idx);
        }
        Some(existing_idx) => {
            let existing_hidden = entries.get(existing_idx).is_some_and(|e| e.no_display);
            let candidate_visible = entries.get(idx).is_some_and(|e| !e.no_display);
            if existing_hidden && candidate_visible {
                map.insert(key, idx);
            }
        }
    }
}

fn collect_desktop_files(
    root: &Path,
    dir: &Path,
    visited_dirs: &mut HashSet<PathBuf>,
    out: &mut Vec<(String, PathBuf)>,
) {
    let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !visited_dirs.insert(canonical) {
        return;
    }

    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };

    let mut entries: Vec<_> = read_dir.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            collect_desktop_files(root, &path, visited_dirs, out);
        } else if path.is_file()
            && let Some(desktop_id) = desktop_id_from_path(root, &path)
        {
            out.push((desktop_id, path));
        }
    }
}

fn desktop_id_from_path(root: &Path, path: &Path) -> Option<String> {
    let file_name = path.file_name()?.to_str()?;
    if !file_name.ends_with(".desktop") {
        return None;
    }

    let relative = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for component in relative.components() {
        parts.push(component.as_os_str().to_str()?);
    }

    let joined = parts.join("-");
    let stripped = joined.strip_suffix(".desktop")?;
    if stripped.is_empty() {
        return None;
    }
    Some(stripped.to_owned())
}

enum ParsedDesktopFile {
    Entry(DesktopEntry),
    Hidden,
    Ignored,
}

fn parse_desktop_file(desktop_id: &str, path: &Path, contents: &str) -> ParsedDesktopFile {
    let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);

    let mut in_desktop_entry = false;
    let mut saw_desktop_entry = false;
    let mut name: Option<String> = None;
    let mut icon: Option<String> = None;
    let mut exec: Option<String> = None;
    let mut startup_wm_class: Option<String> = None;
    let mut entry_type: Option<String> = None;
    let mut no_display = false;
    let mut hidden = false;

    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') {
            if in_desktop_entry {
                // Stop at the first subsequent section (e.g. [Desktop Action ...]).
                break;
            }
            if line == "[Desktop Entry]" {
                in_desktop_entry = true;
                saw_desktop_entry = true;
            }
            continue;
        }

        if !in_desktop_entry {
            continue;
        }

        let Some((raw_key, raw_value)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        let value = raw_value.trim();

        match key {
            "Name" => name = non_empty(Some(value)).map(str::to_owned),
            "Icon" => icon = non_empty(Some(value)).map(str::to_owned),
            "Exec" => exec = non_empty(Some(value)).map(str::to_owned),
            "StartupWMClass" => startup_wm_class = non_empty(Some(value)).map(str::to_owned),
            "Type" => entry_type = non_empty(Some(value)).map(str::to_owned),
            "NoDisplay" => no_display = value.eq_ignore_ascii_case("true"),
            "Hidden" => hidden = value.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }

    if !saw_desktop_entry {
        return ParsedDesktopFile::Ignored;
    }

    if hidden {
        return ParsedDesktopFile::Hidden;
    }

    if let Some(ref kind) = entry_type
        && kind != "Application"
    {
        return ParsedDesktopFile::Ignored;
    }

    ParsedDesktopFile::Entry(DesktopEntry {
        desktop_id: desktop_id.to_owned(),
        name: name.unwrap_or_else(|| desktop_id.to_owned()),
        icon,
        exec,
        startup_wm_class,
        no_display,
        path: path.to_path_buf(),
    })
}

fn is_xdg_field_code(ch: char) -> bool {
    matches!(
        ch,
        'f' | 'F' | 'u' | 'U' | 'd' | 'D' | 'n' | 'N' | 'i' | 'c' | 'k' | 'v' | 'm'
    )
}

fn sanitize_exec(raw: &str) -> Option<String> {
    let tokens = split_exec_tokens(raw);
    let mut cleaned = Vec::with_capacity(tokens.len());

    for token in tokens {
        if let Some((quote, inner)) = single_quoted_wrapper(&token) {
            let (stripped, removed_code) = strip_field_codes(inner);
            if removed_code && stripped.trim().is_empty() {
                continue;
            }
            let mut rebuilt = String::with_capacity(stripped.len() + 2);
            rebuilt.push(quote);
            rebuilt.push_str(&stripped);
            rebuilt.push(quote);
            cleaned.push(rebuilt);
        } else {
            let (stripped, _) = strip_field_codes(&token);
            if !stripped.is_empty() {
                cleaned.push(stripped);
            }
        }
    }

    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.join(" "))
    }
}

fn split_exec_tokens(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut active_quote: Option<char> = None;
    let mut escaped = false;

    for ch in raw.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }

        match active_quote {
            Some('\'') => {
                current.push(ch);
                if ch == '\'' {
                    active_quote = None;
                }
            }
            Some('"') => {
                current.push(ch);
                if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    active_quote = None;
                }
            }
            Some(_) => {
                current.push(ch);
            }
            None => {
                if ch.is_ascii_whitespace() {
                    if !current.is_empty() {
                        tokens.push(std::mem::take(&mut current));
                    }
                } else {
                    if ch == '"' || ch == '\'' {
                        active_quote = Some(ch);
                    } else if ch == '\\' {
                        escaped = true;
                    }
                    current.push(ch);
                }
            }
        }
    }

    if !current.is_empty() {
        tokens.push(current);
    }

    tokens
}

fn single_quoted_wrapper(token: &str) -> Option<(char, &str)> {
    let mut chars = token.char_indices();
    let (_, quote) = chars.next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }

    let mut escaped = false;
    let mut close_idx = None;
    for (idx, ch) in chars {
        if escaped {
            escaped = false;
            continue;
        }
        if quote == '"' && ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == quote {
            close_idx = Some(idx);
            break;
        }
    }

    let last_idx = token.len().checked_sub(quote.len_utf8())?;
    if close_idx == Some(last_idx) {
        Some((quote, &token[quote.len_utf8()..last_idx]))
    } else {
        None
    }
}

fn strip_field_codes(input: &str) -> (String, bool) {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut removed_code = false;

    while let Some(ch) = chars.next() {
        if ch == '%' {
            match chars.peek().copied() {
                Some('%') => {
                    let _ = chars.next();
                    out.push('%');
                }
                Some(code) if is_xdg_field_code(code) => {
                    let _ = chars.next();
                    removed_code = true;
                }
                _ => out.push('%'),
            }
        } else {
            out.push(ch);
        }
    }

    (out, removed_code)
}
