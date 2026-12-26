//! Observe only Desk's open-task count. Never open context files or send
//! task names across the worker boundary. Re-read after atomic replacement.
use crate::{bar::UiAction, launcher::folders, reminders::store::private_bytes};
use async_channel::Sender;
use gtk4::glib::{self, JoinHandle};
use gtk4::{gio, prelude::*};
use rustix::fs::{Mode, OFlags, open};
use std::{fs::File, os::unix::fs::MetadataExt, path::Path};
use tokio::runtime::Handle;

const FILE: &str = "desk-tasks.json";

fn count(path: &Path) -> Option<usize> {
    if path
        .symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        return Some(0);
    }
    if !folders::check_directory(path, false) {
        return None;
    }
    let dir = File::from(
        open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .ok()?,
    );
    let meta = dir.metadata().ok()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o022 != 0 {
        return None;
    }
    let Some(bytes) = private_bytes(&dir, FILE, 65536).ok()? else {
        return Some(0);
    };
    let items: Vec<serde_json::Value> = serde_json::from_slice(&bytes).ok()?;
    (items.len() <= 64
        && items.iter().all(|item| {
            item.as_str()
                .or_else(|| item.get("title")?.as_str())
                .is_some_and(|s| {
                    !s.trim().is_empty()
                        && s.chars().count() <= 180
                        && !s.chars().any(char::is_control)
                })
        }))
    .then_some(items.len())
}

pub(super) struct Tasks {
    pub count: Option<usize>,
    pub generation: u64,
    reload: Sender<()>,
    _monitor: Option<gio::FileMonitor>,
    worker: JoinHandle<()>,
}

impl Tasks {
    pub fn new(runtime: &Handle, tx: Sender<UiAction>, generation: u64) -> Self {
        let dir = folders::state_dir();
        let (reload, rx) = async_channel::bounded(1);
        let monitor = gio::File::for_path(dir.join(FILE))
            .monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE)
            .ok();
        if let Some(monitor) = &monitor {
            let tx = reload.clone();
            monitor.connect_changed(move |_, _, _, _| {
                let _ = tx.try_send(());
            });
        }
        let runtime = runtime.clone();
        let worker = glib::spawn_future_local(async move {
            while rx.recv().await.is_ok() {
                let path = dir.clone();
                let result = runtime
                    .spawn_blocking(move || count(&path))
                    .await
                    .unwrap_or(None);
                if tx
                    .send(UiAction::ExtensionTaskCount(generation, result))
                    .await
                    .is_err()
                {
                    break;
                }
                glib::timeout_future(std::time::Duration::from_millis(120)).await;
            }
        });
        let this = Self {
            count: None,
            generation,
            reload,
            _monitor: monitor,
            worker,
        };
        this.refresh();
        this
    }

    pub fn refresh(&self) {
        let _ = self.reload.try_send(());
    }
}

impl Drop for Tasks {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };
    #[test]
    fn read_only_private_legacy_and_project_counts() {
        let dir = tempfile::tempdir().expect("fixture");
        let p = dir.path().join(FILE);
        assert_eq!(count(dir.path()), Some(0));
        fs::write(&p, r#"["legacy",{"title":"Test","context":"/absent"}]"#).expect("data");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).expect("mode");
        assert_eq!(count(dir.path()), Some(2));
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).expect("mode");
        assert_eq!(count(dir.path()), None);
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).expect("mode");
        for bad in ["broken", "[{}]", "[7]", r#"[" "]"#] {
            fs::write(&p, bad).expect("data");
            assert_eq!(count(dir.path()), None);
        }
        let target = dir.path().join("other");
        fs::rename(&p, &target).expect("move");
        fs::write(&target, "[]").expect("data");
        symlink(target, p).expect("link");
        assert_eq!(count(dir.path()), None);
    }
}
