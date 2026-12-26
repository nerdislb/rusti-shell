//! Ranking for the launcher. Literal matches always outrank corrections.
//! Queries never become commands. The combined view only accepts known targets.
use super::{
    model::{Item, Target, fold},
    sources::{self, SystemAction},
};
use std::{cmp::Reverse, collections::HashSet};

/// Match an approximate word prefix. Only branch at mismatches, never more than
/// twice, so that a long title cannot create a large edit-distance matrix.
fn near(mut q: &[char], mut word: &[char], left: usize) -> bool {
    if q.len() > word.len() + left {
        return false;
    }
    while !q.is_empty() && !word.is_empty() && q[0] == word[0] {
        q = &q[1..];
        word = &word[1..];
    }
    if q.is_empty() || word.is_empty() {
        return q.len() <= left;
    }
    if left == 0 {
        return false;
    }
    (q.len() > 1
        && word.len() > 1
        && q[0] == word[1]
        && q[1] == word[0]
        && near(&q[2..], &word[2..], left - 1))
        || near(&q[1..], &word[1..], left - 1)
        || near(&q[1..], word, left - 1)
        || near(q, &word[1..], left - 1)
}

/// Only correct words, never versions, operators or short abbreviations.
pub(super) fn typo(term: &str, text: &str, limit: usize) -> bool {
    // When a suffix is given, keep it literal. A .pdf query must not
    // silently select a similarly named executable instead.
    let (term, text) = if let Some((stem, ext)) = term.rsplit_once('.') {
        let Some((name, suffix)) = text.rsplit_once('.') else {
            return false;
        };
        if ext.is_empty() || suffix != ext {
            return false;
        }
        (stem, name)
    } else {
        (term, text)
    };
    if !(4..=128).contains(&term.len()) || !term.chars().all(char::is_alphabetic) {
        return false;
    }
    let q: Vec<_> = term.chars().collect();
    if !(4..=32).contains(&q.len()) {
        return false;
    }
    let budget = limit.min(if q.len() >= 9 { 2 } else { 1 });
    text.split(|c: char| !c.is_alphanumeric()).any(|part| {
        if part.len() + budget < q.len() {
            return false;
        }
        let mut buf = [' '; 34];
        let mut n = 0;
        for c in part.chars().take(q.len() + budget) {
            buf[n] = c;
            n += 1;
        }
        near(&q, &buf[..n], budget)
    })
}

fn subsequence(text: &str, q: &str) -> Option<i32> {
    let mut rest = text;
    let mut gaps = 0;
    for c in q.chars() {
        let gap = rest.find(c)?;
        gaps += gap;
        rest = &rest[gap + c.len_utf8()..];
    }
    Some(900 - gaps.min(899) as i32)
}

struct Query {
    phrase: String,
}
impl Query {
    fn new(raw: &str) -> Self {
        Self {
            phrase: fold(raw.strip_prefix('/').unwrap_or(raw).trim()),
        }
    }
    fn score(&self, item: &Item) -> Option<i32> {
        let q = self.phrase.as_str();
        let name = &item.search;
        let meta = &item.secondary;
        if q.is_empty() {
            return Some(0);
        }
        if name == q {
            return Some(10000);
        }
        if name.starts_with(q) {
            return Some(9000);
        }
        if name.contains(q) {
            return Some(8000);
        }
        if q.split_whitespace().all(|w| name.contains(w)) {
            return Some(7500);
        }
        if meta.contains(q) {
            return Some(7000);
        }
        if q.split_whitespace()
            .all(|w| name.contains(w) || meta.contains(w))
        {
            return Some(6500);
        }
        if !matches!(
            item.target,
            Target::Clip(_) | Target::PinnedClip(_) | Target::Wallpaper(_) | Target::Folder(_)
        ) {
            let mut in_title = true;
            if q.split_whitespace().all(|w| {
                if name.contains(w) || typo(w, name, 2) {
                    return true;
                }
                in_title = false;
                meta.contains(w)
                    || matches!(
                        item.target,
                        Target::Window(_) | Target::System(_) | Target::Agent(_)
                    ) && typo(w, meta, 1)
            }) {
                return Some(if in_title { 5000 } else { 4000 });
            }
        }
        subsequence(name, q)
            .map(|s| s + 1000)
            .or_else(|| subsequence(meta, q))
    }
}

pub(super) fn corrected(raw: &str, item: &Item) -> bool {
    matches!(Query::new(raw).score(item), Some(4000 | 5000))
}

pub(super) fn rank(items: &[Item], query: &str) -> Vec<usize> {
    let query = Query::new(query);
    let mut hits: Vec<_> = items
        .iter()
        .enumerate()
        .filter_map(|(i, row)| {
            let quality = query.score(row)?;
            Some((
                Reverse((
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

pub(super) fn calculation(text: &str) -> Option<Item> {
    let text = text.trim();
    if !text.contains(|c: char| c.is_ascii_digit()) || text.parse::<f64>().is_ok() {
        return None;
    }
    sources::calc_items(text).into_iter().next()
}

pub(super) fn combined<'a>(
    raw: &str,
    rows: impl Iterator<Item = &'a Item>,
    result: Option<&Item>,
) -> Vec<Item> {
    let query = Query::new(raw);
    if query.phrase.is_empty() {
        return Vec::new();
    }
    let mut note_paths = HashSet::new();
    let mut hits = Vec::new();
    for row in rows {
        let priority = match &row.target {
            Target::App(..) => 6,
            Target::Project { .. } => 5,
            Target::Window(_) => 4,
            Target::Agent(_) => 3,
            Target::Note { path, .. } => {
                note_paths.insert(path);
                2
            }
            Target::File(_) => 1,
            Target::System(
                SystemAction::ToggleControlCenter
                | SystemAction::ToggleOverview
                | SystemAction::ToggleFocus
                | SystemAction::ToggleDnd
                | SystemAction::ToggleCaffeine,
            ) if query.phrase.chars().count() >= 3 => 0,
            _ => continue,
        };
        // File paths may match across components missing from a shortened display string.
        let score = match query.score(row) {
            // Require a literal keyword for toggles, even when a spelling
            // correction would be close enough for a document.
            Some(s) if matches!(row.target, Target::System(_)) && s < 6500 => continue,
            Some(s) if s >= 1000 || query.phrase.chars().count() <= 4 => s,
            _ if matches!(row.target, Target::File(_) | Target::Note { .. }) => 3000,
            _ => continue,
        };
        hits.push((Reverse((score, priority, row.usage)), row));
    }
    hits.sort_by_key(|(key, _)| *key);
    result
        .into_iter()
        .chain(hits.into_iter().filter_map(|(_, item)| {
            if matches!(&item.target, Target::File(path) if note_paths.contains(path)) {
                return None;
            }
            Some(item)
        }))
        .cloned()
        .collect()
}

/// Keep paths, pasted links, complex expressions and long tokens out of plocate.
/// The dedicated file tab still supports literal special characters.
pub(super) fn file_words(text: &str) -> Option<Vec<String>> {
    let words = super::files::words(text)?;
    (words.len() <= 4
        && words.iter().any(|w| w.chars().count() >= 3)
        && words.iter().all(|w| {
            w.chars().count() <= 32
                && !w.starts_with('.')
                && w.chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
        })
        && calculation(text).is_none())
    .then_some(words)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launcher::notes::{self, NoteSearchOutcome};
    use std::{path::PathBuf, sync::atomic::AtomicBool};

    fn app(name: &str) -> Item {
        Item::new(name, "", "", Target::App(name.into(), PathBuf::new()))
    }

    #[test]
    fn corrections_handle_swaps_missing_extra_and_wrong_letters() {
        for input in [
            "projekplan",
            "prjoektplan",
            "projetkplan",
            "proojektplan",
            "projeztplan",
            "prkjektplam",
        ] {
            assert!(typo(input, "mein-projektplan.pdf", 2), "{input}");
        }
        for input in ["pro", "pr0jekt", "xxojektxxxx", "p", ""] {
            assert!(!typo(input, "projektplan", 2));
        }
        assert!(typo("projekplan.pdf", "projektplan.pdf", 1));
        assert!(!typo("projekplan.pdf", "projektplan.exe", 1));
        let rows = [app("Firefox"), app("Überblick"), app("Straße")];
        assert_eq!(rank(&rows, "Firefxo"), [0]);
        assert_eq!(rank(&rows, "uberblik"), [1]);
        assert_eq!(rank(&rows, "STRASSE"), [2]);
    }

    #[test]
    fn exact_beats_prefix_detail_correction_and_usage_across_sources() {
        let mut popular = app("Projektplan");
        popular.usage = u32::MAX;
        let rows = [
            popular,
            Item::new("Tab", "Projekplan", "", Target::Window("1".into())),
            app("Projekplaner"),
            Item::new("Projekplan", "", "", Target::File("/a/Projekplan".into())),
        ];
        let found = combined("projekplan", rows.iter(), None);
        assert_eq!(
            found.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["Projekplan", "Projekplaner", "Tab", "Projektplan"]
        );
        assert_eq!(rank(&rows, "tab projekplan"), [1]);
    }

    #[test]
    fn overview_is_searchable_by_action_and_workspace_name() {
        let items = sources::system_action_items();
        for q in ["overview", "workspaces", "übersicht", "verschieben"] {
            assert!(
                combined(q, items.iter(), None).iter().any(|item| matches!(
                    item.target,
                    Target::System(SystemAction::ToggleOverview)
                )),
                "{q}"
            );
        }
    }

    #[test]
    fn private_and_dangerous_targets_stay_in_dedicated_tabs() {
        let mut items = sources::system_action_items();
        for target in [
            Target::Clip("hi".into()),
            Target::PinnedClip("hi".into()),
            Target::Wallpaper("/secret".into()),
            Target::CopyText("hi".into()),
        ] {
            items.push(Item::new("secret", "", "", target));
        }
        for q in [
            "secret",
            "suspend",
            "lock screen",
            "log out",
            "reload",
            "lid-awake",
        ] {
            assert!(combined(q, items.iter(), None).is_empty(), "{q}");
        }
        assert!(
            combined("fokus", items.iter(), None)
                .iter()
                .any(|r| matches!(r.target, Target::System(SystemAction::ToggleFocus)))
        );
        for q in [
            "aa",
            ".hidden",
            "$HOME",
            "2*12",
            "12 km to mi",
            "https://example.com",
            "name@example.com",
            "/usr/bin/test",
        ] {
            assert!(file_words(q).is_none(), "{q}");
        }
        assert!(file_words("abc").is_some());
        assert!(calculation("2026").is_none());
        assert!(
            matches!(calculation("12*3").map(|i|i.target),Some(Target::CopyText(n)) if n=="36")
        );
    }

    #[test]
    fn windows_and_agents_are_actionable_and_not_hidden_by_similar_apps() {
        let rows = [
            app("Editor"),
            Item::new("Editor", "Editor · WS 1", "", Target::Window("win".into())),
            Item::new("Rusti", "Editor", "", Target::Agent("tty".into())),
        ];
        let found = combined("editor", rows.iter(), None);
        assert!(matches!(found[0].target, Target::App(..)));
        assert!(matches!(found[1].target, Target::Window(_)));
        assert!(matches!(found[2].target, Target::Agent(_)));
        assert!(corrected("editro", &found[0]));
        assert!(!corrected("editor", &found[0]));
    }

    #[test]
    fn title_only_search_keeps_one_safe_note_and_excludes_snippets() {
        let dir = tempfile::tempdir().expect("folder");
        let roots = [dir.path().to_path_buf()];
        let path = dir.path().join("Projektplan.md");
        std::fs::write(&path, "bodyprivate").expect("note");
        let cancel = AtomicBool::new(false);
        let titles = |q| match notes::search_titles(&roots, q, &cancel) {
            NoteSearchOutcome::Completed { items, .. } => items,
            _ => panic!("missing notes"),
        };
        assert!(titles("bodyprivate").is_empty());
        let mut rows = titles("Projekplan");
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].detail.contains("bodyprivate"));
        rows.push(Item::new("Projektplan.md", "", "", Target::File(path)));
        let hits = combined("projekplan", rows.iter(), None);
        assert_eq!(hits.len(), 1);
        assert!(matches!(hits[0].target, Target::Note { .. }));
        assert!(matches!(notes::search_notes(&roots,"bodyprivate",&cancel),
            NoteSearchOutcome::Completed {items,..} if items.len()==1));
        assert!(matches!(
            notes::search_titles(&roots, "projekt", &AtomicBool::new(true)),
            NoteSearchOutcome::Cancelled
        ));
    }
}
