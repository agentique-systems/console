//! Unix file semantics (spec §10.1): `fsync`/`F_FULLFSYNC` + `rename` + directory `fsync`,
//! modes `0600`/`0700`.

use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};

use super::{FsError, RetryPolicy, retry_transient};

pub(super) fn is_transient_os(_err: &io::Error) -> bool {
    // Unix renames and unlinks do not fail because another process has the file open.
    // `EINTR` is handled by the platform-neutral check.
    false
}

pub(super) fn is_wsl_share(_path: &Path) -> bool {
    // The `\\wsl.localhost\` share exists only on a Windows host.
    false
}

pub(super) fn long_path(path: &Path) -> io::Result<PathBuf> {
    std::path::absolute(path)
}

/// Flushes file data and metadata to stable storage.
pub(super) fn sync_file(file: &File) -> io::Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        // On Apple platforms `fsync` only hands the data to the drive; `F_FULLFSYNC` asks the
        // drive to write it out (spec §10.1). Some file systems (network mounts, some FUSE
        // drivers) do not implement it, so fall back to `fsync` there.
        if rustix::fs::fcntl_fullfsync(file).is_ok() {
            return Ok(());
        }
    }
    rustix::fs::fsync(file).map_err(io::Error::from)
}

pub(super) fn rename_replace(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::rename(from, to)
}

/// Makes a rename or creation of `path` durable by flushing its parent directory
/// (spec §10.1: Linux "directory `fsync`"; harmless and equally correct on macOS).
pub(super) fn sync_parent_dir(path: &Path) -> io::Result<()> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let dir = File::open(parent)?;
    match rustix::fs::fsync(&dir) {
        Ok(()) => Ok(()),
        // File systems that cannot flush a directory report EINVAL; there is nothing more
        // that can be done for them.
        Err(err) if err == rustix::io::Errno::INVAL => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Flushes `temp`, renames it over `dest`, and makes the rename durable by flushing the parent
/// directory, where the new name lives (spec §10.2 "on Linux also `fsync` the directory").
pub(super) fn publish(temp: &Path, dest: &Path, policy: &RetryPolicy) -> Result<(), FsError> {
    retry_transient(policy, || {
        let file = OpenOptions::new().write(true).open(temp)?;
        sync_file(&file)
    })
    .map_err(|err| FsError::io("flush", temp, err))?;
    retry_transient(policy, || rename_replace(temp, dest))
        .map_err(|err| FsError::io("rename", dest, err))?;
    retry_transient(policy, || sync_parent_dir(dest))
        .map_err(|err| FsError::io("flush the rename of", dest, err))
}

pub(super) fn create_private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).create(path)?;
    // The mode given to mkdir is filtered by the umask, which can only remove bits. Setting it
    // again makes the result exactly 0700 whatever the umask is.
    std::fs::set_permissions(path, Permissions::from_mode(0o700))?;
    // The new directory entry must survive a crash before anything published inside it is
    // referenced from the database.
    sync_parent_dir(path)
}

pub(super) fn create_private_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(path)?;
    // As for directories: exactly 0600 whatever the umask is. The file was never wider than
    // 0600, so there is no window in which others could open it.
    file.set_permissions(Permissions::from_mode(0o600))?;
    Ok(file)
}

pub(super) fn is_private(path: &Path) -> io::Result<bool> {
    let meta = std::fs::metadata(path)?;
    let owned = meta.uid() == rustix::process::geteuid().as_raw();
    Ok(owned && meta.mode() & 0o077 == 0)
}
