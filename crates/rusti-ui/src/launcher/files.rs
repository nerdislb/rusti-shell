//! On-demand file name search through the system's `plocate` database.
//!
//! Rusti keeps no index of its own. Searches use short-lived `plocate` processes whose
//! output is filtered and ranked while it arrives, so noise cannot use up the result limit.
//! Queries and paths stay in memory and never reach logs, errors or `status`. Files are only
//! `lstat`ed here, never opened or followed.

use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    io,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime},
};

use gtk4::{gio, glib};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    time::{Instant, timeout, timeout_at},
};

use super::{
    backend::{self, Result},
    model::{Item, Target},
};

pub(super) const TOO_SHORT: &str = "Type at least two characters";
const NO_PLOCATE: &str = "Install plocate to search files";
const NO_DATABASE: &str = "The plocate database is missing or unreadable · run updatedb";
const NOT_INDEXED: &str = "These folders are not in the plocate database · check updatedb.conf";
const NO_FOLDER: &str = "The folders in launcher.file_dirs are unavailable";
const FAILED: &str = "File search failed";

const DEBOUNCE: Duration = Duration::from_millis(120);
const TIME_LIMIT: Duration = Duration::from_secs(3);
const COVERAGE_LIMIT: Duration = Duration::from_millis(300);
const MAX_OUTPUT: usize = 32 * 1024 * 1024;
const MAX_PATH: usize = 4096;
/// Best matches kept for the existence and age check, well above what is shown.
const MAX_CANDIDATES: usize = 1000;
const MAX_RESULTS: usize = 60;

/// Generated or internal trees, dropped wherever they appear below a search folder.
const NOISE: [&str; 11] = [
    "node_modules",
    "target",
    "__pycache__",
    ".git",
    ".hg",
    ".svn",
    ".cache",
    ".venv",
    ".tox",
    ".mypy_cache",
    ".pytest_cache",
];

pub(super) struct Found {
    pub items: Vec<Item>,
    /// The time or output limit ended the search before `plocate` was done.
    pub partial: bool,
}

/// Splits a query into lowercase words that must all match. `None` until it is long enough.
pub(super) fn words(query: &str) -> Option<Vec<String>> {
    let query = query.trim();
    let query = query.strip_prefix('/').unwrap_or(query);
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let long_enough = words.iter().flat_map(|w| w.chars()).nth(1).is_some();
    (long_enough && !query.chars().any(char::is_control)).then_some(words)
}

/// Runs one debounced search. Dropping the future kills its `plocate` process.
pub(super) async fn search(
    words: Vec<String>,
    dirs: Vec<PathBuf>,
    hidden: bool,
    combined: bool,
) -> Result<Found> {
    tokio::time::sleep(DEBOUNCE).await;
    let deadline = Instant::now()
        + if combined {
            Duration::from_millis(1100)
        } else {
            TIME_LIMIT
        };
    let (home, roots) = tokio::task::spawn_blocking(move || {
        let home = glib::home_dir();
        let home = home.canonicalize().unwrap_or(home);
        let mut roots = roots(&dirs, &home);
        if combined {
            roots.retain(|root| !root.split('/').any(|part| part.starts_with('.')));
        }
        (home, roots)
    })
    .await
    .map_err(|_| FAILED)?;
    if roots.is_empty() {
        return Err(NO_FOLDER);
    }

    // In the default tab, send only a short filename fragment to the index.
    // Recheck all complete terms against the returned paths inside Rusti.
    let args = if combined {
        let longest = words
            .iter()
            .max_by_key(|word| word.chars().count())
            .ok_or(FAILED)?;
        basename(&longest.chars().take(5).collect::<String>())
    } else {
        arguments(&roots, &words)
    };
    let mut hits = Hits::new(words, roots, hidden);
    let mut partial = collect(&args, &mut hits, deadline, MAX_OUTPUT).await?;
    if !partial && !hits.best.iter().any(|entry| entry.0 < 3) {
        // A literal index cannot return a misspelling. Ask for bounded, intact
        // fragments, then verify every candidate locally. No regular expression.
        hits.correcting = true;
        for anchor in anchors(&hits.words) {
            if Instant::now() >= deadline {
                partial = true;
                break;
            }
            partial |= collect(&basename(&anchor), &mut hits, deadline, 4 * 1024 * 1024).await?;
        }
    }

    if hits.best.is_empty() && !partial && !covered(&hits.roots).await {
        return Err(NOT_INDEXED);
    }
    let items = tokio::task::spawn_blocking(move || hits.items(&home))
        .await
        .map_err(|_| FAILED)?;
    Ok(Found { items, partial })
}

fn basename(word: &str) -> Vec<String> {
    vec![
        "-i".into(),
        "-0".into(),
        "-b".into(),
        "--".into(),
        format!("*{}*", literal(word)),
    ]
}

/// Leave a central gap so that swapping adjacent letters cannot corrupt both
/// fragments. With exactly six letters also probe the middle transposition.
fn anchors(words: &[String]) -> Vec<String> {
    let Some(word) = words
        .iter()
        .map(|w| w.rsplit_once('.').map_or(w.as_str(), |(stem, _)| stem))
        .filter(|w| w.chars().all(char::is_alphabetic))
        .max_by_key(|w| w.chars().count())
    else {
        return Vec::new();
    };
    let mut chars: Vec<_> = word.chars().collect();
    let n = chars.len();
    if !(6..=32).contains(&n) {
        return Vec::new();
    }
    let span = ((n - 1) / 2).clamp(3, 5);
    let mut keys: Vec<String> = vec![
        chars[..span].iter().collect(),
        chars[n - span..].iter().collect(),
    ];
    keys.dedup();
    if n == 6 {
        chars.swap(2, 3);
        keys.push(chars[..4].iter().collect());
    }
    keys
}

async fn collect(
    args: &[String],
    hits: &mut Hits,
    deadline: Instant,
    limit: usize,
) -> Result<bool> {
    let mut child = plocate(args)?;
    let mut stdout = child.stdout.take().ok_or(FAILED)?;
    let mut stderr = child.stderr.take().ok_or(FAILED)?;
    hits.carry.clear();
    let mut read = 0;
    let mut buf = vec![0; 64 * 1024];
    let partial = loop {
        match timeout_at(deadline, stdout.read(&mut buf)).await {
            Ok(Ok(0)) => break false,
            Ok(Ok(n)) => {
                hits.feed(&buf[..n]);
                read += n;
                if read > limit {
                    break true;
                }
            }
            Ok(Err(_)) => return Err(FAILED),
            Err(_) => break true,
        }
    };
    // plocate exits with 1 for an unusable database as well as for no match. Only the
    // former writes a message, whose text may contain paths and is not used.
    if read == 0 && !partial {
        let complained = timeout_at(deadline, stderr.read(&mut buf[..1])).await;
        if matches!(complained, Ok(Ok(1))) {
            return Err(NO_DATABASE);
        }
    }
    drop(child);

    Ok(partial)
}

/// Opens the file, or the folder containing it, with the default application.
pub(super) async fn open(path: PathBuf, folder: bool) -> Result<()> {
    let path = tokio::task::spawn_blocking(move || {
        path.symlink_metadata().ok()?;
        if folder {
            path.parent().map(Path::to_owned)
        } else {
            Some(path)
        }
    })
    .await
    .map_err(|_| "Cannot open this file")?
    .ok_or("This file no longer exists")?;
    // Umbriel logs its spawn arguments, so start gio directly.
    let mut command = Command::new("gio");
    command.arg("open").arg(path);
    backend::process(command, vec![], 0)
        .await
        .map(drop)
        .map_err(|_| "No application could open this")
}

/// Existing search folders as real paths, which is how the database stores them.
/// The root folder becomes an empty string so that appending `/` works for all of them.
fn roots(dirs: &[PathBuf], home: &Path) -> Vec<String> {
    let resolve = |dir: &Path| {
        let mut path = dir
            .canonicalize()
            .ok()?
            .into_os_string()
            .into_string()
            .ok()?;
        path.truncate(path.trim_end_matches('/').len());
        Some(path)
    };
    if dirs.is_empty() {
        resolve(home).into_iter().collect()
    } else {
        dirs.iter().filter_map(|dir| resolve(dir)).collect()
    }
}

/// Escapes glob characters. plocate reads every pattern as a glob, with or without wildcards.
fn literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn arguments(roots: &[String], words: &[String]) -> Vec<String> {
    // Anchoring every word below the common parent lets plocate reject the rest of the system
    // early. A word that only occurs in the parent itself then does not match everything in it.
    let common = roots.first().and_then(|first| {
        Path::new(first)
            .ancestors()
            .find(|dir| roots.iter().all(|root| Path::new(root).starts_with(dir)))
    });
    let anchor = common
        .filter(|dir| dir.parent().is_some())
        .and_then(Path::to_str)
        .map(literal);
    ["-i", "-0", "--"]
        .into_iter()
        .map(str::to_owned)
        .chain(words.iter().map(|word| match &anchor {
            Some(dir) => format!("{dir}*{}*", literal(word)),
            None => literal(word),
        }))
        .collect()
}

fn plocate(args: &[String]) -> Result<tokio::process::Child> {
    // Case folding in a UTF-8 locale makes plocate several times slower. ASCII does not need it.
    let locale = if args.iter().all(|arg| arg.is_ascii()) {
        "C"
    } else {
        "C.UTF-8"
    };
    Command::new("plocate")
        .args(args)
        .env("LC_ALL", locale)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                NO_PLOCATE
            } else {
                FAILED
            }
        })
}

/// Tells "no such file" from "these folders were never indexed", the usual case for a separate
/// home subvolume. plocate reports a missing prefix at once but takes long to list a large
/// indexed one, so running into the time limit counts as covered.
async fn covered(roots: &[String]) -> bool {
    timeout(COVERAGE_LIMIT, async {
        for root in roots {
            let args = ["-0".into(), "--".into(), format!("{}/", literal(root))];
            let Some(mut stdout) = plocate(&args).ok().and_then(|mut child| {
                // The child lives as long as its pipe is read; dropping the handle would kill it.
                child.stdout.take().map(|stdout| (stdout, child))
            }) else {
                return true;
            };
            if !matches!(stdout.0.read(&mut [0]).await, Ok(0)) {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(true)
}

/// Incremental filter for NUL-separated paths that keeps only the best matches.
struct Hits {
    words: Vec<String>,
    /// The words as typed, for the exact name comparison.
    phrase: String,
    roots: Vec<String>,
    hidden: bool,
    carry: Vec<u8>,
    correcting: bool,
    /// Match quality, length, full length and path. The worst entry is on top.
    best: BinaryHeap<(u8, usize, usize, String)>,
}

impl Hits {
    fn new(words: Vec<String>, roots: Vec<String>, hidden: bool) -> Self {
        Self {
            phrase: words.join(" "),
            words,
            roots,
            hidden,
            carry: Vec::new(),
            correcting: false,
            best: BinaryHeap::new(),
        }
    }

    /// Takes the next output chunk. A last path without its NUL is incomplete and never used.
    fn feed(&mut self, mut chunk: &[u8]) {
        while let Some(end) = chunk.iter().position(|byte| *byte == 0) {
            let path = &chunk[..end];
            if self.carry.is_empty() {
                self.offer(path);
            } else {
                let mut joined = std::mem::take(&mut self.carry);
                joined.extend_from_slice(path);
                self.offer(&joined);
            }
            chunk = &chunk[end + 1..];
        }
        // Past the limit the path is dropped anyway, so stop collecting it.
        if self.carry.len() <= MAX_PATH {
            self.carry.extend_from_slice(chunk);
        }
    }

    fn offer(&mut self, path: &[u8]) {
        if path.len() > MAX_PATH {
            return;
        }
        let Ok(path) = std::str::from_utf8(path) else {
            return;
        };
        let name = path.rsplit('/').next().unwrap_or(path);
        let mut quality = self.quality(name);
        if !self.kept(path, quality != 3 || self.correcting) {
            return;
        }
        if self.correcting && quality == 3 {
            let lower = name.to_lowercase();
            if !self.words.iter().all(|w| {
                lower.contains(w) || (w.chars().count() >= 6 && super::search::typo(w, &lower, 1))
            }) {
                return;
            }
            quality = 4;
        }
        let length = if quality == 3 { path } else { name }.chars().count();
        let key = (quality, length, path.len());
        if self.best.len() == MAX_CANDIDATES {
            if self
                .best
                .peek()
                .is_some_and(|worst| (worst.0, worst.1, worst.2) <= key)
            {
                return;
            }
            self.best.pop();
        }
        self.best.push((key.0, key.1, key.2, path.to_owned()));
    }

    /// Words, hidden and noise checks apply below the search folder, not to the folder itself.
    fn kept(&self, path: &str, in_name: bool) -> bool {
        self.roots.iter().any(|root| {
            path.strip_prefix(root.as_str())
                .filter(|rest| rest.starts_with('/'))
                .is_some_and(|rest| {
                    rest[1..].split('/').all(|part| {
                        !part.is_empty()
                            && !NOISE.contains(&part)
                            && (self.hidden || !part.starts_with('.'))
                    }) && (in_name || {
                        let rest = rest.to_lowercase();
                        self.words.iter().all(|word| rest.contains(word.as_str()))
                    })
                })
        })
    }

    /// 0 exact name, 1 name prefix, 2 all words in the name, 3 path only.
    /// The correction pass assigns 4 to approximate names.
    fn quality(&self, name: &str) -> u8 {
        let name = name.to_lowercase();
        if !self.words.iter().all(|word| name.contains(word.as_str())) {
            3
        } else if name == self.phrase {
            0
        } else if name.starts_with(self.words[0].as_str()) {
            1
        } else {
            2
        }
    }

    /// Drops vanished entries and puts recently modified files first among equals.
    fn items(self, home: &Path) -> Vec<Item> {
        let mut seen = std::collections::HashSet::new();
        let mut found: Vec<_> = self
            .best
            .into_iter()
            .filter_map(|(quality, length, _, path)| {
                if !seen.insert(path.clone()) {
                    return None;
                }
                let meta = Path::new(&path).symlink_metadata().ok()?;
                let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                Some((quality, length, Reverse(modified), path, meta.is_dir()))
            })
            .collect();
        found.sort_unstable();
        found.truncate(MAX_RESULTS);
        found
            .into_iter()
            .map(|(_, _, _, path, is_dir)| {
                let (parent, name) = path.rsplit_once('/').unwrap_or(("", &path));
                Item::new(
                    name,
                    &short(parent, home),
                    icon(name, is_dir),
                    Target::File(PathBuf::from(&path)),
                )
            })
            .collect()
    }
}

fn short(dir: &str, home: &Path) -> String {
    match Path::new(dir).strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) if dir.is_empty() => "/".to_owned(),
        Err(_) => dir.to_owned(),
    }
}

/// Chooses an icon from the name alone. Only names every icon theme is expected to have.
fn icon(name: &str, is_dir: bool) -> &'static str {
    if is_dir {
        return "folder-symbolic";
    }
    let (kind, _) = gio::content_type_guess(Some(name), None);
    match gio::content_type_get_generic_icon_name(&kind).as_deref() {
        Some("audio-x-generic") => "audio-x-generic-symbolic",
        Some("font-x-generic") => "font-x-generic-symbolic",
        Some("image-x-generic") => "image-x-generic-symbolic",
        Some("package-x-generic") => "package-x-generic-symbolic",
        Some("video-x-generic") => "video-x-generic-symbolic",
        Some("x-office-document") => "x-office-document-symbolic",
        Some("x-office-presentation") => "x-office-presentation-symbolic",
        Some("x-office-spreadsheet") => "x-office-spreadsheet-symbolic",
        _ => "text-x-generic-symbolic",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    fn hits(query: &str, root: &Path, hidden: bool) -> Hits {
        Hits::new(
            words(query).expect("words"),
            roots(&[root.to_owned()], root),
            hidden,
        )
    }

    fn output(root: &Path, paths: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for path in paths {
            out.extend_from_slice(root.join(path).as_os_str().as_encoded_bytes());
            out.push(0);
        }
        out
    }

    fn names(items: &[Item]) -> Vec<&str> {
        items.iter().map(|item| item.name.as_str()).collect()
    }

    #[test]
    fn queries_become_literal_arguments_after_the_option_marker() {
        for short in ["", " ", "a", " /a ", "a\u{7}b"] {
            assert!(words(short).is_none(), "{short:?}");
        }
        assert_eq!(words("é b"), Some(vec!["é".into(), "b".into()]));

        let query = words(r#"--Help $(id) "a'b" *.[ch]? c:\x"#).expect("words");
        let args = arguments(&["/srv/my [docs]".into()], &query);
        assert_eq!(
            args,
            [
                "-i",
                "-0",
                "--",
                r"/srv/my \[docs\]*--help*",
                r"/srv/my \[docs\]*$(id)*",
                r#"/srv/my \[docs\]*"a'b"*"#,
                r"/srv/my \[docs\]*\*.\[ch\]\?*",
                r"/srv/my \[docs\]*c:\\x*",
            ]
        );
    }

    #[test]
    fn only_a_shared_parent_of_all_folders_narrows_the_search() {
        let query = ["ab".to_owned()];
        let pattern = |roots: &[&str]| {
            let roots: Vec<_> = roots.iter().map(|root| (*root).to_owned()).collect();
            arguments(&roots, &query)[3..].to_vec()
        };
        assert_eq!(pattern(&["/a/b/c", "/a/b/d"]), ["/a/b*ab*"]);
        assert_eq!(pattern(&["/a/b", "/a/bc"]), ["/a*ab*"]);
        assert_eq!(pattern(&["/a", "/b"]), ["ab"]);
        assert_eq!(pattern(&[""]), ["ab"]);
    }

    #[test]
    fn words_must_match_below_the_search_folder() {
        let listed = |query: &str, path: &str| {
            let roots = vec!["/home/me/work".into(), "/home/me/work/docs".into()];
            let mut hits = Hits::new(words(query).expect("words"), roots, false);
            hits.feed(format!("{path}\0").as_bytes());
            !hits.best.is_empty()
        };
        for query in ["home", "me", "work", "home plan", "work/docs"] {
            assert!(!listed(query, "/home/me/work/docs/plan.md"), "{query}");
        }
        // One folder is enough, and words may be spread over the path and the name.
        for query in ["docs", "DOCS plan", "plan /docs", "docs/plan"] {
            assert!(listed(query, "/home/me/work/docs/plan.md"), "{query}");
        }
        assert!(listed("home", "/home/me/work/home.md"));
    }

    #[test]
    fn hidden_and_noise_checks_start_below_the_search_folder() {
        let hits = |hidden| {
            let roots = vec!["/home/me/.config".into(), "/srv/target/app".into()];
            Hits::new(vec!["ab".into()], roots, hidden)
        };
        let all = hits(true);
        let visible = hits(false);
        for path in ["/home/me/.config/ab", "/srv/target/app/src/ab.rs"] {
            assert!(visible.kept(path, true), "{path}");
        }
        for path in ["/home/me/.config/x/.ab", "/srv/target/app/.env/ab"] {
            assert!(!visible.kept(path, true) && all.kept(path, true), "{path}");
        }
        for path in [
            "/home/me/.config",
            "/home/me/.config2/ab",
            "/home/me/ab",
            "/srv/target/app/target/ab",
            "/srv/target/app/node_modules/x/ab",
            "/srv/target/app/.git/ab",
            "/srv/target/app/py/__pycache__/ab.pyc",
        ] {
            assert!(!all.kept(path, true), "{path}");
        }
    }

    #[test]
    fn ranks_by_match_then_length_then_age_and_drops_vanished_files() {
        let dir = tempfile::tempdir().expect("fixture");
        let root = dir.path().canonicalize().expect("root");
        let files = [
            "report/unrelated.txt",
            "my-report.txt",
            "report-long-name.txt",
            "old/report.txt",
            "new/report.txt",
            "Report",
        ];
        for (i, file) in files.iter().enumerate() {
            let path = root.join(file);
            fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
            let age = Duration::from_secs(1_700_000_000 + i as u64);
            fs::File::create(&path)
                .and_then(|f| f.set_modified(SystemTime::UNIX_EPOCH + age))
                .expect("file");
        }
        symlink(root.join("nowhere"), root.join("report.link")).expect("link");
        let mut found = hits("report", &root, false);
        found.feed(&output(&root, &files));
        found.feed(&output(&root, &["report.gone", "report.link"]));
        let items = found.items(&root);
        let shown: Vec<_> = items
            .iter()
            .map(|i| format!("{} {}", i.detail, i.name))
            .collect();
        assert_eq!(
            shown,
            [
                "~ Report",
                "~/new report.txt",
                "~/old report.txt",
                "~ report.link",
                "~ report-long-name.txt",
                "~ my-report.txt",
                "~/report unrelated.txt",
            ]
        );
    }

    #[test]
    fn chunks_noise_and_malformed_output_cannot_displace_or_forge_results() {
        let dir = tempfile::tempdir().expect("fixture");
        let root = dir.path().canonicalize().expect("root");
        fs::write(root.join("wanted note.md"), "").expect("file");
        fs::write(root.join("wanted"), "").expect("file");

        let mut out = Vec::new();
        for i in 0..3000 {
            out.extend(output(&root, &[&format!("node_modules/{i}/wanted")]));
        }
        out.extend(b"/\xff/wanted\0");
        out.extend(vec![b'x'; 3 * MAX_PATH]);
        out.push(0);
        out.extend(output(&root, &["wanted note.md"]));
        // Killed in the middle of "wanted-elsewhere": the prefix names another real file.
        out.extend(root.join("wanted").as_os_str().as_encoded_bytes());

        let mut found = hits("wanted", &root, false);
        for chunk in out.chunks(7) {
            found.feed(chunk);
        }
        assert_eq!(names(&found.items(&root)), ["wanted note.md"]);
    }

    #[test]
    fn candidate_limit_keeps_the_best_matches_regardless_of_order() {
        let mut found = Hits::new(vec!["ab".into()], vec!["/r".into()], false);
        for i in 0..MAX_CANDIDATES + 500 {
            found.feed(format!("/r/ab/{i:05}\0").as_bytes());
        }
        found.feed(b"/r/x/ab\0");
        assert_eq!(found.best.len(), MAX_CANDIDATES);
        assert!(found.best.iter().any(|hit| hit.3 == "/r/x/ab"));
    }
}
