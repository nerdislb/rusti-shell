use super::sources::SystemAction;
use gtk4::glib;
use rusti_core::control::LauncherMode as Mode;
use std::path::PathBuf;
pub const MODES: [Mode; 11] = [
    Mode::Apps,
    Mode::Windows,
    Mode::Clipboard,
    Mode::Wallpaper,
    Mode::Calc,
    Mode::Emoji,
    Mode::Projects,
    Mode::Actions,
    Mode::Notes,
    Mode::Files,
    Mode::Agents,
];
pub fn prefix(text: &str) -> Option<(Mode, &str)> {
    let (key, rest) = text.split_once(' ')?;
    let m = match key.to_ascii_lowercase().as_str() {
        "w" => Mode::Windows,
        "wp" => Mode::Wallpaper,
        "a" => Mode::Apps,
        "c" => Mode::Clipboard,
        "=" | "calc" => Mode::Calc,
        ":" | "em" => Mode::Emoji,
        "p" => Mode::Projects,
        ">" | "act" => Mode::Actions,
        "n" | "notes" => Mode::Notes,
        "f" | "files" => Mode::Files,
        "ag" | "agents" => Mode::Agents,
        _ => return None,
    };
    Some((m, rest))
}
// Payloads are never formatted for logs or included in the control protocol.
#[derive(Clone, PartialEq, Eq)]
pub enum Target {
    App(String, PathBuf),
    Window(String),
    Clip(String),
    PinnedClip(String),
    Wallpaper(PathBuf),
    Folder(PathBuf),
    CopyText(String),
    Project {
        path: PathBuf,
        command: Vec<String>,
        workspace: String,
        apps: Vec<Vec<String>>,
    },
    System(SystemAction),
    Note {
        root: PathBuf,
        path: PathBuf,
    },
    File(PathBuf),
    Agent(String),
}
pub struct Item {
    pub name: String,
    pub detail: String,
    pub icon: String,
    pub target: Target,
    pub usage: u32,
    search: String,
    secondary: String,
}
impl Item {
    pub fn new(name: &str, detail: &str, icon: &str, target: Target) -> Self {
        let clean = |s: &str| {
            s.chars()
                .take(512)
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect::<String>()
        };
        let name = clean(name);
        let detail = clean(detail);
        Self {
            search: fold(&name),
            secondary: fold(&detail),
            name,
            detail,
            icon: icon.into(),
            target,
            usage: 0,
        }
    }
}
fn fold(s: &str) -> String {
    glib::normalize(glib::casefold(s), glib::NormalizeMode::Default)
        .chars()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .collect()
}
fn score(text: &str, q: &str) -> Option<i32> {
    if q.is_empty() {
        return Some(0);
    }
    if text == q {
        return Some(10000);
    }
    let mut rest = text;
    let mut points = if text.starts_with(q) { 5000 } else { 0 };
    for c in q.chars() {
        let gap = rest.find(c)?;
        points += if gap == 0 { 10 } else { -(gap as i32) };
        rest = &rest[gap + c.len_utf8()..];
    }
    Some(points)
}
pub fn matches(items: &[Item], query: &str) -> Vec<usize> {
    let q = fold(query.strip_prefix('/').unwrap_or(query).trim());
    let mut hits: Vec<_> = items
        .iter()
        .enumerate()
        .filter_map(|(i, row)| {
            let quality = score(&row.search, &q)
                .map(|s| (true, s))
                .or_else(|| score(&row.secondary, &q).map(|s| (false, s)))?;
            Some((
                std::cmp::Reverse((
                    matches!(row.target, Target::PinnedClip(_)),
                    quality,
                    row.usage,
                )),
                i,
            ))
        })
        .collect();
    hits.sort_unstable();
    hits.into_iter().map(|(_, i)| i).collect()
}

/// Computes the next selection index given `cursor`, result count `len`, step `delta`,
/// and whether movement wraps around (`Up`/`Down`) or clamps at the ends (`PageUp`/`PageDown`).
#[must_use]
pub fn step_cursor(cursor: usize, len: usize, delta: isize, wrap: bool) -> usize {
    if len == 0 {
        return 0;
    }
    let current = cursor.min(len - 1);
    if wrap {
        (current as isize + delta).rem_euclid(len as isize) as usize
    } else if delta >= 0 {
        current.saturating_add(delta as usize).min(len - 1)
    } else {
        current.saturating_sub(delta.unsigned_abs())
    }
}
