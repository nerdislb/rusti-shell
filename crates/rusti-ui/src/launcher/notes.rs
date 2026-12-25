//! Opt-in, on-demand local note search restricted strictly to user-selected folders.
//!
//! Privacy & safety invariants:
//! - Disabled by default (`note_dirs` empty); never touches the filesystem unless configured.
//! - Queries, filenames, folder paths, and note content are kept strictly in-memory for the
//!   active launcher session and are never logged, persisted, or exposed in daemon status.
//! - Never follows symlinks (neither at the root nor inside subdirectories/files). Every opened
//!   file and directory is verified via `O_NONBLOCK | O_NOFOLLOW`, `fstat`, and `/proc/self/fd`
//!   containment inside the selected folder root to prevent escaping links and TOCTOU swaps.
//! - Supports prompt cooperative cancellation via an `AtomicBool` flag checked across directory
//!   traversal and chunked file reads.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use gtk4::glib;

use super::folders;
use super::model::{Item, Target};

pub const MAX_NOTE_DIRS: usize = 16;
pub const MAX_NOTE_DEPTH: usize = 6;
pub const MAX_VISITED_ENTRIES: usize = 4_000;
pub const MAX_SCANNED_FILES: usize = 1_000;
pub const MAX_NOTE_FILE_BYTES: u64 = 512 * 1024;
pub const MAX_NOTE_RESULTS: usize = 60;
const MAX_QUERY_CHARS: usize = 256;
const MAX_QUERY_BYTES: usize = 1024;
const READ_CHUNK_BYTES: usize = 16 * 1024;
const MAX_SNIPPET_CHARS: usize = 120;

#[cfg(any(
    target_arch = "x86_64",
    target_arch = "x86",
    target_arch = "riscv64",
    target_arch = "loongarch64",
    target_arch = "s390x"
))]
const O_NONBLOCK_NOFOLLOW: i32 = 0o4000 | 0o400000;

#[cfg(any(
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "powerpc",
    target_arch = "powerpc64"
))]
const O_NONBLOCK_NOFOLLOW: i32 = 0o4000 | 0o100000;

/// Aggregate counters from one note search (contains counts only — never paths or content).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NoteSearchStats {
    pub scanned_roots: usize,
    pub scanned_files: usize,
    pub skipped_inaccessible: usize,
    pub skipped_links: usize,
    pub skipped_oversized_or_binary: usize,
    pub truncated: bool,
}

/// Outcome of an on-demand local note search.
pub enum NoteSearchOutcome {
    /// `launcher.note_dirs` is empty (feature is opt-in and currently disabled).
    Disabled,
    /// Search was cancelled cooperatively before completion.
    Cancelled,
    /// Search completed with ranked local matches and non-sensitive aggregate counters.
    Completed {
        items: Vec<Item>,
        stats: NoteSearchStats,
    },
    /// All configured folders were unreadable, missing, or contained symlinks.
    Unavailable(&'static str),
}

fn is_valid_note_path(path: &Path) -> bool {
    let Some(raw) = path.to_str() else {
        return false;
    };
    if raw.len() < 2
        || raw.len() > 4096
        || !raw.starts_with('/')
        || raw.chars().any(char::is_control)
    {
        return false;
    }
    raw[1..]
        .split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

fn is_note_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "md" | "markdown" | "txt" | "org" | "rst" | "adoc"
            )
        })
}

fn fd_real_path(file: &File) -> Option<PathBuf> {
    fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()
}

/// Opens `dir` with `O_NONBLOCK | O_NOFOLLOW`, verifies every ancestor is symlink-free and that
/// the opened FD is a real directory contained within `root` via `/proc/self/fd`, returning the
/// verified directory [`File`] handle and `(dev, ino)` identity so callers can enumerate
/// `/proc/self/fd/<fd>` without re-opening by path.
fn open_verified_dir(dir: &Path, root: &Path) -> Result<(File, (u64, u64)), DirReject> {
    if !is_valid_note_path(dir) || !dir.starts_with(root) {
        return Err(DirReject::Inaccessible);
    }
    let lmeta = fs::symlink_metadata(dir).map_err(|_| DirReject::Inaccessible)?;
    if lmeta.file_type().is_symlink() {
        return Err(DirReject::Link);
    }
    if !lmeta.is_dir() {
        return Err(DirReject::Inaccessible);
    }
    if !folders::safe_directory(dir) {
        return Err(DirReject::Link);
    }
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK_NOFOLLOW)
        .open(dir)
        .map_err(|err| {
            if err.raw_os_error() == Some(40) {
                // ELOOP on Linux
                DirReject::Link
            } else {
                DirReject::Inaccessible
            }
        })?;
    let fmeta = opened.metadata().map_err(|_| DirReject::Inaccessible)?;
    if !fmeta.is_dir() {
        return Err(DirReject::Inaccessible);
    }
    let Some(real) = fd_real_path(&opened) else {
        return Err(DirReject::Inaccessible);
    };
    if real.as_os_str() != dir.as_os_str() || !real.starts_with(root) {
        return Err(DirReject::Link);
    }
    Ok((opened, (fmeta.dev(), fmeta.ino())))
}

enum DirReject {
    Inaccessible,
    Link,
}

enum FileOpenReject {
    Inaccessible,
    Link,
    OversizedOrNonRegular,
}

/// Opens `candidate` with `O_NONBLOCK | O_NOFOLLOW` after checking that every parent component
/// is a symlink-free directory, and re-verifies via `fstat` and `/proc/self/fd` that the opened
/// FD is a bounded regular file strictly contained inside `root`.
fn open_contained_regular_file(candidate: &Path, root: &Path) -> Result<File, FileOpenReject> {
    if !is_valid_note_path(candidate) || !candidate.starts_with(root) {
        return Err(FileOpenReject::Inaccessible);
    }
    if !candidate.parent().is_some_and(folders::safe_directory) {
        return Err(FileOpenReject::Link);
    }
    let lmeta = fs::symlink_metadata(candidate).map_err(|_| FileOpenReject::Inaccessible)?;
    if lmeta.file_type().is_symlink() {
        return Err(FileOpenReject::Link);
    }
    if !lmeta.is_file() {
        return Err(FileOpenReject::OversizedOrNonRegular);
    }
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK_NOFOLLOW)
        .open(candidate)
        .map_err(|err| {
            if err.raw_os_error() == Some(40) {
                FileOpenReject::Link
            } else {
                FileOpenReject::Inaccessible
            }
        })?;
    let fmeta = opened
        .metadata()
        .map_err(|_| FileOpenReject::Inaccessible)?;
    if !fmeta.is_file() {
        return Err(FileOpenReject::OversizedOrNonRegular);
    }
    if fmeta.len() > MAX_NOTE_FILE_BYTES {
        return Err(FileOpenReject::OversizedOrNonRegular);
    }
    let Some(real) = fd_real_path(&opened) else {
        return Err(FileOpenReject::Inaccessible);
    };
    if real.as_os_str() != candidate.as_os_str() || !real.starts_with(root) {
        return Err(FileOpenReject::Link);
    }
    Ok(opened)
}

enum ReadOutcome {
    Ok(String),
    Cancelled,
    OversizedOrBinary,
    Inaccessible,
}

fn read_bounded_utf8_cancellable(mut file: File, cancel: &AtomicBool) -> ReadOutcome {
    let mut buf = Vec::new();
    let mut chunk = [0u8; READ_CHUNK_BYTES];
    loop {
        if cancel.load(Ordering::Acquire) {
            return ReadOutcome::Cancelled;
        }
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len().saturating_add(n) as u64 > MAX_NOTE_FILE_BYTES {
                    return ReadOutcome::OversizedOrBinary;
                }
                if chunk[..n].contains(&0) {
                    return ReadOutcome::OversizedOrBinary;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return ReadOutcome::Inaccessible,
        }
    }
    if cancel.load(Ordering::Acquire) {
        return ReadOutcome::Cancelled;
    }
    match String::from_utf8(buf) {
        Ok(text) => ReadOutcome::Ok(text),
        Err(_) => ReadOutcome::OversizedOrBinary,
    }
}

fn fold_text(s: &str) -> String {
    glib::normalize(glib::casefold(s), glib::NormalizeMode::Default)
        .chars()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .collect()
}

fn sanitize_snippet(line: &str) -> String {
    let cleaned: String = line
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    let mut chars = collapsed.chars();
    for _ in 0..MAX_SNIPPET_CHARS {
        let Some(c) = chars.next() else {
            return out;
        };
        out.push(c);
    }
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

fn score_note(
    file_name: &str,
    rel_display: &str,
    content: Option<&str>,
    terms: &[String],
) -> Option<(i32, String)> {
    if terms.is_empty() {
        return Some((0, String::new()));
    }
    let folded_name = fold_text(file_name);
    let folded_rel = fold_text(rel_display);
    let mut folded_body: Option<String> = None;

    let mut total_score = 0i32;
    let mut all_in_name = true;
    for term in terms {
        if folded_name == *term {
            total_score += 2000;
        } else if folded_name.starts_with(term.as_str()) {
            total_score += 1200;
        } else if folded_name.contains(term.as_str()) {
            total_score += 800;
        } else if folded_rel.contains(term.as_str()) {
            all_in_name = false;
            total_score += 450;
        } else if super::search::typo(term, &folded_name, 2) {
            all_in_name = false;
            total_score += 150;
        } else {
            let raw_body = content?;
            let body = folded_body.get_or_insert_with(|| fold_text(raw_body));
            if body.contains(term.as_str()) {
                all_in_name = false;
                total_score += 200;
            } else {
                return None;
            }
        }
    }
    if all_in_name {
        total_score += 500;
    }

    let snippet = content
        .and_then(|body| {
            // Prefer the first line matching all terms, else the first line matching any term.
            let mut first_any: Option<&str> = None;
            for line in body.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let folded_line = fold_text(trimmed);
                if terms.iter().all(|t| folded_line.contains(t.as_str())) {
                    return Some(sanitize_snippet(trimmed));
                }
                if first_any.is_none() && terms.iter().any(|t| folded_line.contains(t.as_str())) {
                    first_any = Some(trimmed);
                }
            }
            first_any.map(sanitize_snippet)
        })
        .unwrap_or_default();

    Some((total_score, snippet))
}

/// Searches user-selected local `note_dirs` on demand for `query`, honoring cooperative cancellation
/// via `cancel`.
///
/// Never logs queries, file paths, or note content. Never follows symlinks or escapes `note_dirs`.
#[must_use]
pub fn search_notes(note_dirs: &[PathBuf], query: &str, cancel: &AtomicBool) -> NoteSearchOutcome {
    search_inner(note_dirs, query, cancel, true)
}

/// The combined launcher only searches names, never note bodies or excerpts.
pub(super) fn search_titles(
    note_dirs: &[PathBuf],
    query: &str,
    cancel: &AtomicBool,
) -> NoteSearchOutcome {
    search_inner(note_dirs, query, cancel, false)
}

fn search_inner(
    note_dirs: &[PathBuf],
    query: &str,
    cancel: &AtomicBool,
    bodies: bool,
) -> NoteSearchOutcome {
    if note_dirs.is_empty() {
        return NoteSearchOutcome::Disabled;
    }
    if cancel.load(Ordering::Acquire) {
        return NoteSearchOutcome::Cancelled;
    }
    if query.len() > MAX_QUERY_BYTES
        || query.chars().count() > MAX_QUERY_CHARS
        || query.chars().any(char::is_control)
    {
        return NoteSearchOutcome::Completed {
            items: Vec::new(),
            stats: NoteSearchStats::default(),
        };
    }

    let trimmed = query
        .trim()
        .strip_prefix('/')
        .unwrap_or(query.trim())
        .trim();
    let terms: Vec<String> = trimmed
        .split_whitespace()
        .map(fold_text)
        .filter(|t| !t.is_empty())
        .collect();
    let need_content = bodies && !terms.is_empty();

    let mut stats = NoteSearchStats::default();
    let mut budget_exhausted = false;
    let mut visited_dirs: HashSet<(u64, u64)> = HashSet::new();
    let mut visited_entries = 0usize;
    let mut scored_hits: Vec<(i32, String, Item)> = Vec::new();
    let multi_root = note_dirs.len() > 1;

    for root in note_dirs.iter().take(MAX_NOTE_DIRS) {
        if cancel.load(Ordering::Acquire) {
            return NoteSearchOutcome::Cancelled;
        }
        if !is_valid_note_path(root) {
            stats.skipped_inaccessible += 1;
            continue;
        }
        let (root_fd, root_id) = match open_verified_dir(root, root) {
            Ok(verified) => verified,
            Err(DirReject::Link) => {
                stats.skipped_links += 1;
                stats.skipped_inaccessible += 1;
                continue;
            }
            Err(DirReject::Inaccessible) => {
                stats.skipped_inaccessible += 1;
                continue;
            }
        };
        if !visited_dirs.insert(root_id) {
            continue;
        }
        stats.scanned_roots += 1;

        let root_label = root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("notes")
            .to_owned();

        let mut stack: Vec<(PathBuf, Option<File>, usize)> = vec![(root.clone(), Some(root_fd), 0)];
        while let Some((dir, preopened, depth)) = stack.pop() {
            if cancel.load(Ordering::Acquire) {
                return NoteSearchOutcome::Cancelled;
            }
            let dir_fd = match preopened {
                Some(fd) => fd,
                None => match open_verified_dir(&dir, root) {
                    Ok((fd, _)) => fd,
                    Err(DirReject::Link) => {
                        stats.skipped_links += 1;
                        continue;
                    }
                    Err(DirReject::Inaccessible) => {
                        stats.skipped_inaccessible += 1;
                        continue;
                    }
                },
            };
            let Ok(read_dir) = fs::read_dir(format!("/proc/self/fd/{}", dir_fd.as_raw_fd())) else {
                stats.skipped_inaccessible += 1;
                continue;
            };
            for entry_res in read_dir {
                if cancel.load(Ordering::Acquire) {
                    return NoteSearchOutcome::Cancelled;
                }
                if visited_entries >= MAX_VISITED_ENTRIES
                    || stats.scanned_files >= MAX_SCANNED_FILES
                {
                    stats.truncated = true;
                    budget_exhausted = true;
                    break;
                }
                visited_entries += 1;

                let Ok(entry) = entry_res else {
                    stats.skipped_inaccessible += 1;
                    continue;
                };
                let Ok(file_name) = entry.file_name().into_string() else {
                    continue;
                };
                if file_name.starts_with('.') {
                    continue;
                }
                let child = dir.join(&file_name);
                if !is_valid_note_path(&child) {
                    stats.skipped_inaccessible += 1;
                    continue;
                }
                let Ok(file_type) = entry.file_type() else {
                    stats.skipped_inaccessible += 1;
                    continue;
                };
                if file_type.is_symlink() {
                    stats.skipped_links += 1;
                    continue;
                }
                if file_type.is_dir() {
                    if depth >= MAX_NOTE_DEPTH {
                        stats.truncated = true;
                        continue;
                    }
                    match open_verified_dir(&child, root) {
                        Ok((_sub_fd, dir_id)) => {
                            if visited_dirs.insert(dir_id) {
                                // Drop `_sub_fd` before pushing so we never hold many open FDs;
                                // popping re-opens and re-verifies via `open_verified_dir`.
                                stack.push((child, None, depth + 1));
                            }
                        }
                        Err(DirReject::Link) => {
                            stats.skipped_links += 1;
                        }
                        Err(DirReject::Inaccessible) => {
                            stats.skipped_inaccessible += 1;
                        }
                    }
                    continue;
                }
                if !file_type.is_file() || !is_note_extension(&child) {
                    continue;
                }

                let file = match open_contained_regular_file(&child, root) {
                    Ok(f) => f,
                    Err(FileOpenReject::Link) => {
                        stats.skipped_links += 1;
                        continue;
                    }
                    Err(FileOpenReject::OversizedOrNonRegular) => {
                        stats.skipped_oversized_or_binary += 1;
                        continue;
                    }
                    Err(FileOpenReject::Inaccessible) => {
                        stats.skipped_inaccessible += 1;
                        continue;
                    }
                };
                stats.scanned_files += 1;

                let rel_display = child
                    .strip_prefix(root)
                    .ok()
                    .and_then(|p| p.to_str())
                    .unwrap_or(&file_name);
                let title = if multi_root {
                    format!("{root_label}/{rel_display}")
                } else {
                    rel_display.to_owned()
                };

                let content = if need_content {
                    match read_bounded_utf8_cancellable(file, cancel) {
                        ReadOutcome::Ok(text) => Some(text),
                        ReadOutcome::Cancelled => return NoteSearchOutcome::Cancelled,
                        ReadOutcome::OversizedOrBinary => {
                            stats.skipped_oversized_or_binary += 1;
                            continue;
                        }
                        ReadOutcome::Inaccessible => {
                            stats.skipped_inaccessible += 1;
                            continue;
                        }
                    }
                } else {
                    drop(file);
                    None
                };

                if let Some((score, snippet)) =
                    score_note(&file_name, rel_display, content.as_deref(), &terms)
                {
                    let detail = if snippet.is_empty() {
                        root_label.clone()
                    } else {
                        snippet
                    };
                    let sort_key = title.to_lowercase();
                    let item = Item::new(
                        &title,
                        &detail,
                        "text-x-generic-symbolic",
                        Target::Note {
                            root: root.clone(),
                            path: child,
                        },
                    );
                    scored_hits.push((score, sort_key, item));
                }
            }
            drop(dir_fd);
            if budget_exhausted {
                break;
            }
        }
        if budget_exhausted {
            break;
        }
    }

    if cancel.load(Ordering::Acquire) {
        return NoteSearchOutcome::Cancelled;
    }
    if stats.scanned_roots == 0 && stats.skipped_inaccessible > 0 {
        return NoteSearchOutcome::Unavailable(
            "Selected note folders are unreadable or contain symlinks",
        );
    }

    scored_hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let items = scored_hits
        .into_iter()
        .take(MAX_NOTE_RESULTS)
        .map(|(_, _, item)| item)
        .collect();
    NoteSearchOutcome::Completed { items, stats }
}

/// Re-verifies that `path` is still a symlink-free regular note file strictly inside `root`
/// and builds a direct `gio open` command. Umbriel logs its spawn arguments.
pub fn open_note_action(
    root: &Path,
    path: &Path,
) -> std::result::Result<std::process::Command, &'static str> {
    if !is_valid_note_path(root)
        || !is_valid_note_path(path)
        || !is_note_extension(path)
        || !folders::safe_directory(root)
    {
        return Err("Note is unavailable or outside the selected folder");
    }
    let _file = open_contained_regular_file(path, root)
        .map_err(|_| "Note is unavailable or outside the selected folder")?;
    let mut command = std::process::Command::new("gio");
    command.arg("open").arg(path);
    Ok(command)
}
