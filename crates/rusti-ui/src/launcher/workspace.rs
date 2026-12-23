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
use rusti_umbriel::{UmbrielAction, UmbrielClient, Workspace};

use super::{backend::Result, sources::project_spawn_action};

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
    path: PathBuf,
    commands: Vec<Vec<String>>,
    workspace: String,
    client: Option<UmbrielClient>,
    restore_one: bool,
) -> Result<Option<String>> {
    let client = client.ok_or("Compositor unavailable")?;
    let switch = UmbrielAction::WorkspaceOpen {
        name: workspace.clone(),
    };
    if !workspace.is_empty() && !restore_one {
        // Ask now: the event snapshot can lag behind a window that has just been opened or closed.
        let current = client
            .workspaces()
            .await
            .map_err(|_| "Compositor unavailable")?;
        if occupied(&current, &workspace) || recent().contains(&workspace, Instant::now()) {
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
    if !workspace.is_empty() {
        client
            .send_action(switch)
            .await
            .map_err(|_| "Compositor rejected action")?;
    }
    let mut failed = Vec::new();
    for (name, action) in plan {
        let started = match action {
            Some(action) => client.send_action(action).await.is_ok(),
            None => false,
        };
        if !started {
            failed.push(name);
        }
    }
    if failed.len() < total && !workspace.is_empty() {
        recent().insert(workspace, Instant::now());
    }
    Ok(report(total, &failed))
}

/// Unnamed workspaces carry their position as name, so `"2"` must not match the second one.
fn occupied(workspaces: &[Workspace], name: &str) -> bool {
    workspaces
        .iter()
        .any(|ws| ws.named && ws.name == name && ws.window_count > 0)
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
        assert!(occupied(&all, "rusti"));
        for name in ["2", "empty", "Rusti", "missing"] {
            assert!(!occupied(&all, name), "{name}");
        }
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
    use std::{
        fs::File,
        io::Read,
        os::unix::fs::{MetadataExt, OpenOptionsExt},
    };
    let dir = super::folders::state_dir();
    if !super::folders::check_directory(&dir, false) {
        return Vec::new();
    }
    let mut data = Vec::new();
    let Ok(f) = File::options()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(dir.join("desk-projects.json"))
    else {
        return Vec::new();
    };
    if !f.metadata().is_ok_and(|m| {
        m.is_file()
            && m.mode() & 0o777 == 0o600
            && m.uid() == rustix::process::geteuid().as_raw()
            && m.len() <= 65536
    }) || f.take(65537).read_to_end(&mut data).is_err()
    {
        return Vec::new();
    }
    parse_presets(&data)
}

type Preset = (String, String, Vec<String>);
fn parse_presets(data: &[u8]) -> Vec<super::model::Item> {
    let Ok(rows) = serde_json::from_slice::<Vec<Preset>>(data) else {
        return Vec::new();
    };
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
