//! Opens a configured project with all its applications, optionally on a workspace of its own.
//!
//! Umbriel creates named workspaces itself and places a window on the workspace it was spawned
//! from, even when the user has moved on. One switch before the spawns is therefore enough.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use gtk4::glib;
use rusti_umbriel::{UmbrielAction, UmbrielClient, UmbrielError, Window, Workspace};

use super::{
    backend::Result,
    model::{Item, Target},
    sources::project_spawn_action,
};

pub(super) fn projects(config: &super::LauncherConfig) -> Vec<Item> {
    let mut rows = super::sources::project_items(&config.projects);
    rows.extend(presets());
    rows
}

pub(super) fn unique_project<'a>(rows: &'a [Item], name: &str) -> Option<&'a Item> {
    if name.trim().is_empty() {
        return None;
    }
    let mut found = rows.iter().filter(
        |row| matches!(&row.target, Target::Project { workspace, .. } if workspace == name),
    );
    let item = found.next()?;
    found.next().is_none().then_some(item)
}

const CHANGED: &str = "Space changed or ambiguous. Refresh Spaces.";

/// Same compact UTF-8 array as Desk. Include all arguments, even those hidden
/// behind the same program label. Never put arguments in a control request.
fn fingerprint(item: &Item) -> Result<String> {
    let Target::Project {
        workspace,
        path,
        command,
        apps,
    } = &item.target
    else {
        return Err(CHANGED);
    };
    let bytes = serde_json::to_vec(&("rusti-space-v1", workspace, &item.name, path, command, apps))
        .map_err(|_| CHANGED)?;
    let mut digest = glib::Checksum::new(glib::ChecksumType::Sha256).ok_or(CHANGED)?;
    digest.update(&bytes);
    digest.string().ok_or(CHANGED)
}

pub(super) struct Revision {
    file: PathBuf,
    expected: String,
}

impl Revision {
    pub(super) fn new(item: &Item, file: &Path, expected: Option<&str>) -> Result<Self> {
        let stamp = fingerprint(item)?;
        if expected.is_some_and(|value| value != stamp) {
            return Err(CHANGED);
        }
        Ok(Self {
            file: file.into(),
            expected: stamp,
        })
    }

    fn verify(&self, name: &str) -> Result<()> {
        let config = match read_definition(&self.file, 1048576, false)? {
            Some(data) => {
                toml::from_str::<rusti_core::config::Config>(
                    std::str::from_utf8(&data).map_err(|_| CHANGED)?,
                )
                .map_err(|_| CHANGED)?
                .launcher
            }
            None => super::LauncherConfig::default(),
        };
        let mut rows = super::sources::project_items(&config.projects);
        rows.extend(checked_presets()?);
        let current = unique_project(&rows, name).ok_or(CHANGED)?;
        if fingerprint(current)? != self.expected {
            return Err(CHANGED);
        }
        Ok(())
    }

    async fn recheck(self, name: String) -> Result<()> {
        tokio::task::spawn_blocking(move || self.verify(&name))
            .await
            .map_err(|_| CHANGED)?
    }
}

fn read_definition(path: &Path, limit: u64, private: bool) -> Result<Option<Vec<u8>>> {
    use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
    use std::{fs::File, io::Read, os::unix::fs::MetadataExt};
    let fd = match openat2(
        CWD,
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(_) => return Err(CHANGED),
    };
    let file = File::from(fd);
    let meta = file.metadata().map_err(|_| CHANGED)?;
    if !meta.is_file()
        || meta.len() > limit
        || meta.nlink() != 1
        || meta.uid() != rustix::process::geteuid().as_raw()
        || (if private {
            meta.mode() & 0o777 != 0o600
        } else {
            meta.mode() & 0o022 != 0
        })
    {
        return Err(CHANGED);
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| CHANGED)?;
    if bytes.len() as u64 > limit {
        return Err(CHANGED);
    }
    Ok(Some(bytes))
}

// A reservation spans all awaits. Cancellation or an error drops it as well.
// No mutex is held across an IPC call.
static STARTING: Mutex<std::collections::BTreeSet<String>> =
    Mutex::new(std::collections::BTreeSet::new());
struct Reservation(String);
impl Reservation {
    fn acquire(name: &str) -> Result<Self> {
        if !STARTING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_string())
        {
            return Err("Workspace is already starting");
        }
        Ok(Self(name.to_string()))
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        STARTING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

/// How long a workspace without windows still counts as opening after its launch.
const OPENING: Duration = Duration::from_secs(10);

/// More launches than anyone makes within `OPENING`. The oldest one gives way.
const MAX_OPENING: usize = 16;

/// Recent launches, so that a second Enter does not start slow applications again.
static RECENT: Mutex<Recent> = Mutex::new(Recent(Vec::new()));

/// Workspaces and their launch times, oldest first.
struct Recent(Vec<(String, Instant)>);

impl Recent {
    fn insert(&mut self, name: String, now: Instant) {
        self.0
            .retain(|(old, at)| *old != name && now.duration_since(*at) < OPENING);
        if self.0.len() == MAX_OPENING {
            self.0.remove(0);
        }
        self.0.push((name, now));
    }

    fn contains(&self, name: &str, now: Instant) -> bool {
        self.0
            .iter()
            .any(|(old, at)| old == name && now.duration_since(*at) < OPENING)
    }
}

fn recent() -> std::sync::MutexGuard<'static, Recent> {
    RECENT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Opens the project and returns a message when some of its applications did not start.
pub(super) async fn open(
    target: Target,
    index: Option<usize>,
    client: Option<UmbrielClient>,
    check: Option<Revision>,
) -> Result<Option<String>> {
    let Target::Project {
        path,
        command,
        workspace,
        apps,
    } = target
    else {
        return Err(CHANGED);
    };
    let mut commands = vec![command];
    commands.extend(apps);
    if let Some(i) = index {
        if i >= commands.len() {
            return Err("Unknown project application");
        }
        commands = vec![commands.swap_remove(i)];
    }
    if workspace.is_empty() {
        return launch(path, commands, workspace, client, index.is_some(), None).await;
    }
    let _reservation = Reservation::acquire(&workspace)?;
    let check = check.ok_or(CHANGED)?;
    tokio::time::timeout(
        Duration::from_secs(4),
        launch(
            path,
            commands,
            workspace,
            client,
            index.is_some(),
            Some(check),
        ),
    )
    .await
    .map_err(|_| "Workspace launch timed out")?
}

async fn launch(
    path: PathBuf,
    commands: Vec<Vec<String>>,
    workspace: String,
    client: Option<UmbrielClient>,
    restore_one: bool,
    check: Option<Revision>,
) -> Result<Option<String>> {
    let client = client.ok_or("Compositor unavailable")?;
    let switch = UmbrielAction::WorkspaceOpen {
        name: workspace.clone(),
    };
    if !workspace.is_empty() {
        // Recheck all outputs, including when restoring just one application.
        let current = client
            .workspaces()
            .await
            .map_err(|_| "Compositor unavailable")?;
        let existing = unique_workspace(&current, &workspace)?;
        let opening = recent().contains(&workspace, Instant::now());
        let mut in_use = existing.is_some_and(|ws| ws.window_count > 0);
        // Inspecting a project from its own empty workspace maps Desk there.
        // On inconsistent snapshots or IPC errors prefer avoiding duplicate launches.
        if !restore_one
            && !opening
            && let Some(ws) = existing.filter(|ws| ws.window_count == 1)
            && let Ok(windows) = client.windows().await
        {
            in_use = !desk_only(ws, &windows);
        }
        if !restore_one && (in_use || opening) {
            if let Some(check) = check {
                check.recheck(workspace.clone()).await?;
            }
            return client
                .send_action(switch)
                .await
                .map(|()| None)
                .map_err(|_| "Compositor rejected action");
        }
    }

    // Validate everything before the first visible change.
    let total = commands.len();
    let plan = tokio::task::spawn_blocking(move || plan(&path, &commands))
        .await
        .map_err(|_| "Project launch worker failed")??;
    if let Some(check) = check {
        check.recheck(workspace.clone()).await?;
    }
    if !workspace.is_empty() {
        client
            .send_action(switch)
            .await
            .map_err(|_| "Compositor rejected action")?;
    }
    // If IPC times out after the compositor accepted a spawn, a retry
    // must not duplicate it while its window is still mapping.
    let guard = !workspace.is_empty() && plan.iter().any(|(_, action)| action.is_some());
    let was_opening = guard && recent().contains(&workspace, Instant::now());
    if guard {
        recent().insert(workspace.clone(), Instant::now());
    }
    let mut failed = Vec::new();
    let mut uncertain = false;
    for (name, action) in plan {
        if let Some(action) = action {
            match client.send_action(action).await {
                Ok(()) => continue,
                Err(UmbrielError::Remote(_)) => (),
                Err(_) => uncertain = true,
            }
        }
        failed.push(name);
    }
    if guard {
        if failed.len() < total || uncertain {
            recent().insert(workspace, Instant::now());
        } else if !was_opening {
            // A rejected individual restore must not clear an older launch.
            recent().0.retain(|(name, _)| name != &workspace);
        }
    }
    Ok(report(total, &failed))
}

/// Unnamed workspaces carry their position as name, so `"2"` must not match the second one.
fn unique_workspace<'a>(workspaces: &'a [Workspace], name: &str) -> Result<Option<&'a Workspace>> {
    let mut matching = workspaces.iter().filter(|ws| ws.named && ws.name == name);
    let first = matching.next();
    if matching.next().is_some() {
        return Err(CHANGED);
    }
    Ok(first)
}

fn desk_only(ws: &Workspace, windows: &[Window]) -> bool {
    let mut rows = windows.iter().filter(|w| w.workspace == ws.id);
    rows.next().is_some_and(|w| w.app_id == "org.rusti.Desk") && rows.next().is_none()
}

/// Pairs each program name with its spawn action, or `None` when the program does not exist.
/// Umbriel accepts any command line, so a missing program would otherwise go unnoticed.
fn plan(path: &Path, commands: &[Vec<String>]) -> Result<Vec<(String, Option<UmbrielAction>)>> {
    commands
        .iter()
        .map(|argv| {
            let action = project_spawn_action(path, argv)?;
            let program = argv.first().map_or("", String::as_str);
            let lookup = if program.contains('/') {
                path.join(program)
            } else {
                program.into()
            };
            let name = program.rsplit('/').next().unwrap_or(program);
            Ok((
                name.chars().take(24).collect(),
                glib::find_program_in_path(lookup).map(|_| action),
            ))
        })
        .collect()
}

fn report(total: usize, failed: &[String]) -> Option<String> {
    (!failed.is_empty()).then(|| {
        format!(
            "Started {} of {total} · failed: {}",
            total - failed.len(),
            failed.join(", ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn explicit_spawn_rejection_allows_immediate_retry() {
        use serde_json::{Value, json};
        use std::{
            io::{BufRead, BufReader, Write},
            os::unix::net::UnixListener,
        };
        let temp = tempfile::tempdir().expect("test IPC");
        let socket = temp.path().join("mock");
        let listener = UnixListener::bind(&socket).expect("test IPC");
        let probe = std::thread::spawn(move || {
            let mut events = vec![];
            let mut spawns = 0;
            while let Ok((mut pipe, _)) = listener.accept() {
                let mut line = String::new();
                BufReader::new(&pipe)
                    .read_line(&mut line)
                    .expect("test IPC");
                if line.is_empty() {
                    break;
                }
                let req: Value = serde_json::from_str(&line).expect("test IPC");
                let kind = req["action"]
                    .as_str()
                    .or_else(|| req["cmd"].as_str())
                    .expect("test IPC");
                events.push(kind.to_owned());
                let response = match kind {
                    "workspaces" => {
                        json!({"ok":[{"id":"test","name":"RetryRejected","named":true,"window_count":0}]})
                    }
                    "workspace-switch" => json!({"ok":true}),
                    "spawn" => {
                        spawns += 1;
                        match spawns {
                            1 | 5 => json!({"err":"Rejected for test"}),
                            3 => continue, // Connection lost after the request.
                            _ => json!({"ok":true}),
                        }
                    }
                    _ => panic!("Unexpected test action: {kind}"),
                };
                writeln!(pipe, "{response}").expect("test IPC");
            }
            events
        });
        let client = UmbrielClient::new(socket.clone());
        let attempt = |workspace: &str, count| {
            launch(
                PathBuf::new(),
                vec![vec!["/bin/true".into()]; count],
                workspace.to_owned(),
                Some(client.clone()),
                false,
                None,
            )
        };
        let initial = attempt("RetryRejected", 1).await.expect("test IPC");
        assert!(
            initial
                .as_deref()
                .is_some_and(|s| s.starts_with("Started 0 of 1"))
        );
        assert!(!recent().contains("RetryRejected", Instant::now()));
        let retry = attempt("RetryRejected", 1).await.expect("test IPC");
        assert_eq!(retry, None);
        for (name, count, message) in [
            ("RetryRejected", 1, None),
            ("LostReply", 1, Some("Started 0 of 1")),
            ("Partial", 2, Some("Started 1 of 2")),
        ] {
            if let Some(prefix) = message {
                let result = attempt(name, count).await.expect("test IPC");
                assert!(result.as_deref().is_some_and(|s| s.starts_with(prefix)));
            }
            assert!(recent().contains(name, Instant::now()));
            assert_eq!(attempt(name, count).await.expect("test IPC"), None);
        }
        drop(std::os::unix::net::UnixStream::connect(&socket).expect("test IPC"));
        let events = probe.join().expect("test IPC");
        assert_eq!(events.iter().filter(|s| *s == "spawn").count(), 5);
        assert_eq!(
            events.iter().filter(|s| *s == "workspace-switch").count(),
            7
        );
    }

    #[test]
    fn only_a_named_workspace_with_windows_is_occupied() {
        let ws = |name: &str, named, window_count| Workspace {
            name: name.into(),
            named,
            window_count,
            ..Workspace::default()
        };
        let all = [
            ws("2", false, 3),
            ws("rusti", true, 1),
            ws("empty", true, 0),
        ];
        let occupied = |name| {
            unique_workspace(&all, name)
                .expect("unique")
                .is_some_and(|ws| ws.window_count > 0)
        };
        assert!(occupied("rusti"));
        for name in ["2", "empty", "Rusti", "missing"] {
            assert!(!occupied(name), "{name}");
        }
    }

    #[test]
    fn ambiguous_live_workspace_cannot_switch_or_launch() {
        let mut a = Workspace {
            id: "1".into(),
            name: "Docs".into(),
            named: true,
            output: "DP-1".into(),
            window_count: 1,
            ..Workspace::default()
        };
        let b = Workspace {
            id: "2".into(),
            output: "DP-2".into(),
            window_count: 0,
            ..a.clone()
        };
        assert_eq!(
            unique_workspace(&[a.clone(), b.clone()], "Docs"),
            Err(CHANGED)
        );
        a.name = "docs".into();
        assert_eq!(unique_workspace(&[a, b.clone()], "Docs"), Ok(Some(&b)));
    }

    #[test]
    fn launches_are_remembered_per_workspace_until_they_expire() {
        let start = Instant::now();
        let after = |secs| start + Duration::from_secs(secs);
        let mut recent = Recent(Vec::new());
        recent.insert("a".into(), start);
        recent.insert("b".into(), after(4));
        assert!(recent.contains("a", after(9)) && recent.contains("b", after(9)));
        assert!(!recent.contains("a", after(10)) && recent.contains("b", after(10)));

        recent.insert("c".into(), after(11));
        assert_eq!(recent.0.len(), 2, "expired launch kept");
        for i in 0..2 * MAX_OPENING {
            recent.insert(i.to_string(), after(12));
        }
        assert_eq!(recent.0.len(), MAX_OPENING);
        assert!(recent.contains(&(2 * MAX_OPENING - 1).to_string(), after(12)));
    }

    #[test]
    fn a_missing_program_is_reported_without_blocking_the_others() {
        let dir = tempfile::tempdir().expect("fixture");
        let path = dir.path().canonicalize().expect("path");
        let argv = |args: &[&str]| args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        let commands = [
            argv(&["sh", "-c", "exit"]),
            argv(&["./tools/not-installed", "."]),
            argv(&["rusti-no-such-program"]),
        ];
        let plan = plan(&path, &commands).expect("plan");
        let failed: Vec<_> = plan
            .iter()
            .filter(|(_, action)| action.is_none())
            .map(|(name, _)| name.clone())
            .collect();
        assert_eq!(
            report(plan.len(), &failed).as_deref(),
            Some("Started 1 of 3 · failed: not-installed, rusti-no-such-program")
        );
        assert_eq!(report(3, &[]), None);
        assert!(super::plan(&path.join("gone"), &commands).is_err());
    }
}

/// Desk presets are declarative and never contain executable names or shell commands.
pub(super) fn presets() -> Vec<super::model::Item> {
    checked_presets().unwrap_or_default()
}

fn checked_presets() -> Result<Vec<Item>> {
    let path = super::folders::state_dir().join("desk-projects.json");
    let Some(bytes) = read_definition(&path, 65536, true)? else {
        return Ok(Vec::new());
    };
    let rows = serde_json::from_slice::<Vec<Preset>>(&bytes).map_err(|_| CHANGED)?;
    if rows.len() > 32
        || rows.iter().any(|(_, _, apps)| {
            apps.is_empty()
                || apps.len() > 3
                || apps
                    .iter()
                    .any(|a| !matches!(a.as_str(), "Terminal" | "Editor" | "Files"))
        })
    {
        return Err(CHANGED);
    }
    let count = rows.len();
    let result = preset_items(rows);
    if result.len() != count {
        return Err(CHANGED);
    }
    Ok(result)
}

type Preset = (String, String, Vec<String>);
#[cfg(test)]
fn parse_presets(data: &[u8]) -> Vec<super::model::Item> {
    let Ok(rows) = serde_json::from_slice::<Vec<Preset>>(data) else {
        return Vec::new();
    };
    preset_items(rows)
}

fn preset_items(rows: Vec<Preset>) -> Vec<Item> {
    let projects: Vec<_> = rows
        .into_iter()
        .take(32)
        .filter_map(|(name, path, apps)| {
            if name.is_empty()
                || name.len() > 48
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
                || !path.starts_with('/')
                || path.chars().any(char::is_control)
            {
                return None;
            }
            let mut commands = apps
                .iter()
                .filter_map(|key| match key.as_str() {
                    "Terminal" => Some(vec!["foot".to_string()]),
                    "Editor" => Some(vec!["code".into(), "--new-window".into(), ".".into()]),
                    "Files" => Some(vec!["xdg-open".into(), ".".into()]),
                    _ => None,
                })
                .take(3);
            Some(rusti_core::config::ProjectShortcutConfig {
                workspace: name.clone(),
                name,
                path: path.into(),
                command: commands.next()?,
                apps: commands.collect(),
            })
        })
        .collect();
    super::sources::project_items(&projects)
}

#[test]
fn desk_only_accepts_named_applications() {
    let rows=parse_presets(br#"[["Demo","/tmp",["Terminal","Editor"]],["Reject","/tmp",["sh"]],["Bad name","/tmp",["Files"]]]"#);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, "Demo");
}

/// Read metadata only. A gitdir pointer must refer to a real worktree record
/// whose backlink names this exact checkout. No Git invocation or repo config.
pub(super) fn branch(dir: &Path) -> Option<String> {
    let dir = dir.canonicalize().ok()?;
    let dot = dir.join(".git");
    let metadata = dot.symlink_metadata().ok()?;
    let git = if metadata.is_dir() {
        dot
    } else if metadata.is_file() {
        let pointer = metadata_line(&dot)?;
        let record = dir.join(pointer.strip_prefix("gitdir: ")?);
        let record = record.canonicalize().ok()?;
        if !record.parent()?.ends_with("worktrees") || !super::folders::safe_directory(&record) {
            return None;
        }
        let back = metadata_line(&record.join("gitdir"))?;
        // Git can write relative links in both directions.
        let back = record.join(back);
        if back.canonicalize().ok()? != dot || metadata_line(&record.join("commondir"))? != "../.."
        {
            return None;
        }
        record
    } else {
        return None;
    };
    let bytes = read_definition(&git.join("HEAD"), 512, false).ok()??;
    let value = std::str::from_utf8(&bytes)
        .ok()?
        .trim_end_matches(['\r', '\n']);
    if let Some(name) = value.strip_prefix("ref: refs/heads/") {
        return (!name.is_empty() && !name.chars().any(char::is_control)).then(|| name.to_owned());
    }
    (matches!(value.len(), 40 | 64) && value.bytes().all(|c| c.is_ascii_hexdigit()))
        .then(|| value[..10].to_owned())
}

fn metadata_line(path: &Path) -> Option<String> {
    let bytes = read_definition(path, 4096, false).ok()??;
    let text = std::str::from_utf8(&bytes)
        .ok()?
        .trim_end_matches(['\r', '\n']);
    (!text.is_empty() && !text.chars().any(char::is_control)).then(|| text.to_owned())
}

#[test]
fn separate_worktree_heads_require_matching_backlinks() -> std::io::Result<()> {
    use std::fs;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    for name in ["app", "app-alt"] {
        let dir = root.join(name);
        let rec = root.join("main/.git/worktrees").join(name);
        fs::create_dir_all(&rec)?;
        fs::create_dir(&dir)?;
        fs::write(dir.join(".git"), format!("gitdir: {}\n", rec.display()))?;
        fs::write(rec.join("gitdir"), format!("{}/.git\n", dir.display()))?;
        fs::write(rec.join("commondir"), "../..\n")?;
        fs::write(rec.join("HEAD"), format!("ref: refs/heads/{name}\n"))?;
        assert_eq!(branch(&dir).as_deref(), Some(name));
    }
    fs::copy(root.join("app/.git"), root.join("app-alt/.git"))?;
    assert_eq!(branch(&root.join("app-alt")), None);
    Ok(())
}

#[test]
fn preview_reads_only_a_bounded_local_branch() -> std::io::Result<()> {
    use std::{fs, os::unix::fs::symlink};
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    fs::create_dir(dir.join(".git"))?;
    let head = dir.join(".git/HEAD");
    fs::write(&head, "ref: refs/heads/dev/demo\n")?;
    assert_eq!(branch(dir).as_deref(), Some("dev/demo"));
    fs::write(&head, "ref: refs/heads/demo\nextra")?;
    assert!(branch(dir).is_none());
    fs::write(&head, format!("ref: refs/heads/{}", "a".repeat(513)))?;
    assert!(branch(dir).is_none());
    fs::rename(&head, dir.join("other"))?;
    fs::write(dir.join("other"), "ref: refs/heads/demo")?;
    symlink("../other", &head)?;
    assert!(branch(dir).is_none());
    Ok(())
}

#[test]
fn spaces_require_an_exact_unique_named_project() {
    let projects =
        || parse_presets(br#"[["Demo","/tmp",["Terminal"]],["Demo2","/tmp",["Files"]]]"#);
    let Some(Target::Project { command, .. }) =
        unique_project(&projects(), "Demo").map(|item| item.target.clone())
    else {
        panic!("missing preset")
    };
    assert_eq!(command, ["foot"]);
    for input in ["", " ", "Dem", "demo", "Demo; true", "Demo2\n"] {
        assert!(unique_project(&projects(), input).is_none());
    }
    let mut twice = projects();
    twice.extend(projects());
    assert!(unique_project(&twice, "Demo").is_none());
}

#[test]
fn inspecting_a_project_does_not_count_as_starting_it() {
    let workspace = Workspace {
        id: "atlas".into(),
        ..Workspace::default()
    };
    let desk = Window {
        workspace: "atlas".into(),
        app_id: "org.rusti.Desk".into(),
        ..Window::default()
    };
    let term = Window {
        workspace: "atlas".into(),
        app_id: "foot".into(),
        ..Window::default()
    };
    assert!(desk_only(&workspace, std::slice::from_ref(&desk)));
    assert!(!desk_only(&workspace, &[]));
    assert!(!desk_only(&workspace, std::slice::from_ref(&term)));
    assert!(!desk_only(&workspace, &[desk, term]));
}

#[test]
fn revision_covers_hidden_args_and_matches_desk() {
    let mut rows = parse_presets(br#"[["Demo","/tmp",["Terminal","Editor"]]]"#);
    let before = fingerprint(&rows[0]).expect("revision");
    assert_eq!(
        before,
        "fb5946486962a2302956cc5a435768557cbbaa2c40f6964b0a7be19151428bf7"
    );
    if let Target::Project { apps, .. } = &mut rows[0].target {
        apps[0].push("another".into());
    }
    assert!(Revision::new(&rows[0], Path::new("/tmp/unused"), Some(&before)).is_err());
}

#[test]
fn a_reservation_blocks_only_its_workspace_and_releases_on_drop() {
    let first = Reservation::acquire("fixture-a").expect("first");
    assert!(Reservation::acquire("fixture-a").is_err());
    let _second = Reservation::acquire("fixture-b").expect("second");
    drop(first);
    assert!(Reservation::acquire("fixture-a").is_ok());
}
