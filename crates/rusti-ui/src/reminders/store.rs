use std::{collections::BTreeSet, path::Path};
pub(super) type Item = (i64, String);
pub(super) type Items = BTreeSet<Item>;
pub(super) type Result<T> = std::result::Result<T, &'static str>;
#[derive(Debug)]
pub(super) struct Update {
    pub items: Items,
    pub warning: Option<&'static str>,
}
pub(super) enum Change {
    Load,
    Add(Item),
    Remove(Item),
    Due,
}
use crate::launcher::folders;
use rustix::fs::{Mode, OFlags, open, openat};
use std::{
    fs::File,
    io::{Read, Write},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::PathBuf,
};
const FILE: &str = "reminders.json";
const INBOX: &str = "reminder-inbox.json";
const INBOX_UNAVAILABLE: &str = "Check reminder inbox. Delivery history may be incomplete.";
const INBOX_REPAIRED: &str = "Damaged reminder inbox saved as reminder-inbox.json.invalid.";
const MAX: usize = 64;
const LIMIT: u64 = 65536;
const STORAGE: &str = "Check reminder storage and permissions.";
const INVALID: &str = "Invalid reminders.json. Nothing changed.";

fn valid((time, title): &Item) -> bool {
    (0..=253402300799).contains(time)
        && time % 60 == 0
        && !title.trim().is_empty()
        && title.chars().count() <= 100
        && !title.chars().any(char::is_control)
}

pub(crate) fn private_bytes(dir: &File, name: &str, limit: u64) -> Result<Option<Vec<u8>>> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = match openat(dir, name, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(_) => return Err(STORAGE),
    };
    let meta = file.metadata().map_err(|_| STORAGE)?;
    if !meta.is_file()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.nlink() != 1
        || meta.mode() & 0o777 != 0o600
        || meta.len() > limit
    {
        return Err(STORAGE);
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| STORAGE)?;
    if bytes.len() as u64 > limit {
        return Err(INVALID);
    }
    Ok(Some(bytes))
}

fn read(dir: &File) -> Result<Items> {
    read_named(dir, FILE)
}
fn read_named(dir: &File, name: &str) -> Result<Items> {
    let Some(bytes) = private_bytes(dir, name, LIMIT)? else {
        return Ok(Items::new());
    };
    let list: Vec<Item> = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    let count = list.len();
    if count > MAX || !list.iter().all(valid) {
        return Err(INVALID);
    }
    let items = Items::from_iter(list);
    if items.len() != count {
        return Err(INVALID);
    }
    Ok(items)
}

fn save(dir: &File, items: &Items) -> Result<()> {
    save_named(dir, FILE, items)
}
fn save_named(dir: &File, name: &str, items: &Items) -> Result<()> {
    let path = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    let mut tmp = tempfile::NamedTempFile::new_in(&path).map_err(|_| STORAGE)?;
    let bytes = serde_json::to_vec(items).map_err(|_| STORAGE)?;
    tmp.write_all(&bytes).map_err(|_| STORAGE)?;
    tmp.as_file().sync_all().map_err(|_| STORAGE)?;
    tmp.persist(path.join(name)).map_err(|_| STORAGE)?;
    // Replacement has already committed even if the filesystem lacks directory fsync.
    if dir.sync_all().is_err() {
        tracing::warn!("could not sync reminder directory");
    }
    Ok(())
}

// Only malformed *private* data can be moved. Never follow or replace a
// link, an unsafe file or an earlier backup. Delivery is independent of Desk.
fn delivery_inbox(dir: &File, warning: &mut Option<&'static str>) -> Option<Items> {
    match read_named(dir, INBOX) {
        Ok(items) => Some(items),
        Err(INVALID)
            if rustix::fs::renameat_with(
                dir,
                INBOX,
                dir,
                "reminder-inbox.json.invalid",
                rustix::fs::RenameFlags::NOREPLACE,
            )
            .is_ok() =>
        {
            *warning = Some(INBOX_REPAIRED);
            Some(Items::new())
        }
        Err(_) => {
            *warning = Some(INBOX_UNAVAILABLE);
            None
        }
    }
}

// Read again under the same advisory lock as delivery and replacement, so a
// second shell can't overwrite another session's edits with a stale snapshot.
pub(super) fn transact(
    path: &Path,
    change: Change,
    now: i64,
    deliver: impl FnMut(&Item) -> bool,
) -> Result<Update> {
    if matches!(change, Change::Load)
        && path
            .symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(Update {
            items: Items::new(),
            warning: None,
        });
    }
    if !folders::check_directory(path, matches!(change, Change::Add(_))) {
        return Err(STORAGE);
    }
    let dir = File::from(
        open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|_| STORAGE)?,
    );
    let meta = dir.metadata().map_err(|_| STORAGE)?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o222 != 0o200 {
        return Err(STORAGE);
    }
    with_lock(dir, change, now, deliver)
}

fn with_lock(
    dir: File,
    change: Change,
    now: i64,
    deliver: impl FnMut(&Item) -> bool,
) -> Result<Update> {
    dir.try_lock().map_err(|_| "Reminders busy. Try again.")?;
    let result = apply(&dir, change, now, deliver);
    // Closing just our copy leaves flock held until a concurrent fork execs.
    let _ = dir.unlock();
    result
}

fn apply(
    dir: &File,
    change: Change,
    now: i64,
    mut deliver: impl FnMut(&Item) -> bool,
) -> Result<Update> {
    let mut items = read(dir)?;
    let mut warning = None;
    let count = items.len();
    match change {
        Change::Load => (),
        Change::Add(item) => {
            if !valid(&item) {
                return Err("Use 1–100 printable characters.");
            }
            if item.0 <= now {
                return Err("Choose a future time.");
            }
            if count >= MAX {
                return Err("Limit of 64 reminders reached.");
            }
            if !items.insert(item) {
                return Err("Reminder already exists.");
            }
        }
        Change::Remove(item) => {
            items.remove(&item);
        }
        Change::Due => {
            let mut inbox = delivery_inbox(dir, &mut warning);
            while let Some(item) = items.first() {
                // A saved receipt survives a restart after a failed schedule
                // update. The controller also tracks receipts in memory.
                let recorded = inbox.as_ref().is_some_and(|rows| rows.contains(item));
                if item.0 > now || (!recorded && !deliver(item)) {
                    break;
                }
                if let Some(rows) = inbox.as_mut() {
                    rows.insert(item.clone());
                    if rows.len() > MAX {
                        rows.pop_first();
                    }
                }
                items.pop_first();
            }
            if items.len() != count
                && let Some(rows) = inbox
                && save_named(dir, INBOX, &rows).is_err()
            {
                // Still commit the schedule so a history failure alone cannot replay a notification.
                warning = Some(INBOX_UNAVAILABLE);
            }
        }
    }
    if count != items.len() {
        save(dir, &items)?;
    }
    if let Some(message) = warning {
        tracing::warn!(message);
    }
    Ok(Update { items, warning })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{MetadataExt, symlink},
    };
    const NOW: i64 = 1_800_000_000;

    #[test]
    fn broken_inbox_does_not_block_delivery_or_replace_unsafe_files() {
        for unsafe_path in [false, true] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let dir = tmp.path();
            let item = (NOW + 60, "One".into());
            transact(dir, Change::Add(item.clone()), NOW, |_| false).expect("add");
            let path = dir.join("reminder-inbox.json");
            if unsafe_path {
                symlink("other", &path).expect("link");
            } else {
                use std::os::unix::fs::PermissionsExt;
                fs::write(&path, "broken").expect("write");
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("mode");
            }
            let mut attempts = 0;
            let outcome = transact(dir, Change::Due, NOW + 60, |_| {
                attempts += 1;
                true
            });
            assert_eq!(attempts, 1);
            assert_eq!(
                outcome.expect("delivery").warning,
                Some(if unsafe_path {
                    INBOX_UNAVAILABLE
                } else {
                    INBOX_REPAIRED
                })
            );
            transact(dir, Change::Due, NOW + 120, |_| panic!("duplicate")).expect("retry");
            if unsafe_path {
                assert!(path.is_symlink() && !dir.join("other").exists());
            } else {
                let fd = File::open(dir).expect("dir");
                assert_eq!(
                    read_named(&fd, "reminder-inbox.json").expect("new inbox"),
                    Items::from([item])
                );
                assert_eq!(
                    fs::read(dir.join("reminder-inbox.json.invalid")).expect("preserved"),
                    b"broken"
                );
            }
        }
    }

    #[test]
    fn unsafe_inbox_and_prior_backup_are_never_overwritten() {
        use std::os::unix::fs::PermissionsExt;
        for mode in [0o600, 0o644] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let dir = tmp.path();
            let path = dir.join(INBOX);
            let previous = dir.join("reminder-inbox.json.invalid");
            if mode == 0o600 {
                fs::write(&previous, "previous").expect("old backup");
            }
            fs::write(&path, "broken").expect("write");
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("mode");
            transact(dir, Change::Add((NOW + 60, "One".into())), NOW, |_| false).expect("add");
            let mut attempts = 0;
            let result = transact(dir, Change::Due, NOW + 60, |_| {
                attempts += 1;
                true
            })
            .expect("delivery");
            assert_eq!(attempts, 1);
            assert!(result.items.is_empty());
            assert_eq!(result.warning, Some(INBOX_UNAVAILABLE));
            assert_eq!(fs::read(&path).expect("original"), b"broken");
            if mode == 0o600 {
                assert_eq!(fs::read(&previous).expect("backup"), b"previous");
            } else {
                assert!(!previous.exists());
            }
        }
    }

    #[test]
    fn inbox_write_failure_does_not_replay_on_restart() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        transact(dir, Change::Add((NOW + 60, "One".into())), NOW, |_| false).expect("add");
        let path = dir.join("reminder-inbox.json");
        let first = transact(dir, Change::Due, NOW + 60, |_| {
            fs::create_dir(&path).expect("prevent inbox replacement");
            true
        });
        fs::remove_dir(&path).expect("repair");
        transact(dir, Change::Due, NOW + 61, |_| panic!("duplicate")).expect("retry");
        assert_eq!(
            first.expect("schedule saved").warning,
            Some(INBOX_UNAVAILABLE)
        );
    }

    #[test]
    fn saved_receipt_survives_a_failed_schedule_update() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        let item = (NOW + 60, "One".into());
        transact(dir, Change::Add(item), NOW, |_| false).expect("add");
        let file = dir.join(FILE);
        let old = dir.join("old");
        let first = transact(dir, Change::Due, NOW + 60, |_| {
            fs::rename(&file, &old).expect("keep old schedule");
            fs::create_dir(&file).expect("prevent replacement");
            true
        });
        assert!(first.is_err());
        fs::remove_dir(&file).expect("repair");
        fs::rename(&old, &file).expect("restore old schedule");
        let retry = transact(dir, Change::Due, NOW + 61, |_| panic!("duplicate")).expect("retry");
        assert!(retry.items.is_empty());
    }

    #[test]
    fn persists_sorted_and_only_removes_acknowledged_reminders() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        let first = (NOW + 60, "One".into());
        let last = (NOW + 120, "Two".into());
        let change = |op| transact(dir, op, NOW, |_| panic!("too early"));
        change(Change::Add(last.clone())).expect("add last");
        change(Change::Add(first.clone())).expect("add first");
        assert_eq!(
            fs::metadata(dir.join("reminders.json"))
                .expect("file")
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            change(Change::Load).expect("reload").items.first(),
            Some(&first)
        );
        assert!(change(Change::Add(first.clone())).is_err());
        assert!(change(Change::Add((NOW, "Past".into()))).is_err());
        assert!(change(Change::Add((NOW + 60, "  ".into()))).is_err());
        let due = |at, accept| {
            transact(dir, Change::Due, at, |_| accept)
                .expect("due")
                .items
        };
        assert_eq!(due(NOW + 59, true).len(), 2);
        assert_eq!(due(NOW + 60, false).len(), 2);
        assert_eq!(due(NOW + 61, true).first(), Some(&last));
        let dir_fd = File::open(dir).expect("open fixture");
        let inbox = read_named(&dir_fd, "reminder-inbox.json").expect("delivered inbox");
        assert_eq!(inbox, Items::from([first]));
        change(Change::Remove(last)).expect("remove");
        assert!(change(Change::Load).expect("empty").items.is_empty());
    }

    #[test]
    fn unlocks_even_if_a_concurrent_fork_still_holds_the_descriptor() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        let file = fs::File::open(dir).expect("dir");
        let inherited = file.try_clone().expect("duplicate");
        with_lock(file, Change::Load, NOW, |_| false).expect("load");
        transact(dir, Change::Load, NOW, |_| false).expect("not locked");
        drop(inherited);
    }

    #[test]
    fn dangling_state_directory_is_not_an_empty_store() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("rusti");
        symlink("missing", &dir).expect("symlink");
        assert!(transact(&dir, Change::Load, NOW, |_| false).is_err());
    }

    #[test]
    fn rejects_symlinks_bad_files_and_competing_writers() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("reminders.json");
        let add = || {
            transact(
                tmp.path(),
                Change::Add((NOW + 60, "One".into())),
                NOW,
                |_| false,
            )
        };
        symlink("missing", &path).expect("symlink");
        assert!(add().is_err());
        fs::remove_file(&path).expect("unlink");
        let lock = fs::File::open(tmp.path()).expect("dir");
        lock.try_lock().expect("lock");
        assert!(add().is_err());
        lock.unlock().expect("unlock");
        drop(lock);
        add().expect("real write");
        for bad in [
            "not JSON",
            "[[9223372036854775807,\"oops\"]]",
            "[[1800000000,\"\\n\"]]",
        ] {
            fs::write(&path, bad).expect("bad data");
            assert!(add().is_err());
            assert_eq!(fs::read_to_string(&path).expect("untouched"), bad);
        }
    }
}
