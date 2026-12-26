//! Cooperating Rusti writers use the same directory lock across a read-modify-write.
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::{fd::AsRawFd, unix::fs::MetadataExt};
use std::path::{Path, PathBuf};

/// Workers only. Retry lock acquisition briefly, never the mutation itself.
pub fn retry_busy<T>(mut acquire: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for _ in 0..10 {
        match acquire() {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(12));
            }
            result => return result,
        }
    }
    acquire()
}

/// Pins the checked directory even if a concurrent rename changes the original path.
pub struct LockedTarget {
    dir: File,
    root: PathBuf,
    target: PathBuf,
}

impl LockedTarget {
    /// Acquire before reading the old value. Never wait for another writer on the UI thread.
    pub fn acquire(path: &Path) -> io::Result<Self> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let before = parent.symlink_metadata()?;
        if !before.is_dir() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let dir = File::open(parent)?;
        let opened = dir.metadata()?;
        if (before.dev(), before.ino()) != (opened.dev(), opened.ino()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        dir.try_lock()?;
        let root = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        let target = root.join(name);
        let lock = Self { dir, root, target };
        match lock.target.symlink_metadata() {
            Ok(meta) if meta.is_file() => Ok(lock),
            Ok(_) => Err(io::ErrorKind::InvalidInput.into()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(lock),
            Err(err) => Err(err),
        }
    }

    /// Read relative to the locked directory even if its path has since moved.
    pub fn directory(&self) -> &File {
        &self.dir
    }

    /// Sync contents before publishing the replacement. After rename the
    /// new file is authoritative even on filesystems without directory sync.
    pub fn replace(&self, bytes: &[u8]) -> io::Result<()> {
        self.publish_checked(bytes, || Ok(()))?;
        self.sync();
        Ok(())
    }

    /// Check for non-cooperating edits after the slow write and sync, just before rename.
    /// Call sync_dir after publishing. Recovery must know whether this succeeded
    /// before committing a second file.
    pub(crate) fn publish_checked(
        &self,
        bytes: &[u8],
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(&self.root)?;
        temp.write_all(bytes)?;
        temp.as_file().sync_all()?;
        check()?;
        temp.persist(&self.target).map_err(|e| e.error)?;
        Ok(())
    }

    pub(crate) fn sync_dir(&self) -> io::Result<()> {
        self.dir.sync_all()
    }

    pub fn remove(&self) -> io::Result<()> {
        fs::remove_file(&self.target)?;
        self.sync();
        Ok(())
    }

    fn sync(&self) {
        if let Err(err) = self.sync_dir() {
            tracing::warn!(error = %err, "could not sync directory after update");
        }
    }
}

impl Drop for LockedTarget {
    fn drop(&mut self) {
        // A fork can keep the open file description alive beyond our drop.
        let _ = self.dir.unlock();
    }
}
