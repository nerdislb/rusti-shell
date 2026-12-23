use std::{collections::BTreeSet, path::Path};
pub(super) type Item = (i64, String);
pub(super) type Items = BTreeSet<Item>;
pub(super) type Result<T> = std::result::Result<T, &'static str>;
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

// Read again under the same advisory lock as delivery and replacement, so a
// second shell can't overwrite another session's edits with a stale snapshot.
pub(super) fn transact(
    path: &Path,
    change: Change,
    now: i64,
    deliver: impl FnMut(&Item) -> bool,
) -> Result<Items> {
    if matches!(change, Change::Load)
        && path
            .symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(Items::new());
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
) -> Result<Items> {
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
) -> Result<Items> {
    let mut items = read(dir)?;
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
            // Keep a separate, bounded inbox for delivered reminders, including
            // silent delivery. Commit before removing anything from the schedule.
            const INBOX: &str = "reminder-inbox.json";
            let mut inbox = read_named(dir, INBOX)?;
            while let Some(item) = items.first() {
                if item.0 > now || !deliver(item) {
                    break;
                }
                inbox.insert(item.clone());
                if inbox.len() > MAX {
                    inbox.pop_first();
                }
                items.pop_first();
            }
            if items.len() != count {
                save_named(dir, INBOX, &inbox)?;
            }
        }
    }
    if count != items.len() {
        save(dir, &items)?;
    }
    Ok(items)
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
        assert_eq!(change(Change::Load).expect("reload").first(), Some(&first));
        assert!(change(Change::Add(first.clone())).is_err());
        assert!(change(Change::Add((NOW, "Past".into()))).is_err());
        assert!(change(Change::Add((NOW + 60, "  ".into()))).is_err());
        let due = |at, accept| transact(dir, Change::Due, at, |_| accept).expect("due");
        assert_eq!(due(NOW + 59, true).len(), 2);
        assert_eq!(due(NOW + 60, false).len(), 2);
        assert_eq!(due(NOW + 61, true).first(), Some(&last));
        let dir_fd = File::open(dir).expect("open fixture");
        let inbox = read_named(&dir_fd, "reminder-inbox.json").expect("delivered inbox");
        assert_eq!(inbox, Items::from([first]));
        change(Change::Remove(last)).expect("remove");
        assert!(change(Change::Load).expect("empty").is_empty());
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
