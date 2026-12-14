//! Permission-tolerant removal for trashed files and projects.
//!
//! Deleted items keep the permissions they had when they were trashed.
//! Windows refuses to delete read-only files, and Unix refuses to empty a
//! directory that is not writable, so an expired item marked read-only
//! could never be cleaned up. Expiry clears those permissions and retries
//! once instead of leaving the item stuck forever.

use crate::project_management::is_link;
use std::{fs, io, path::Path};

/// Remove a file or a directory tree, clearing read-only permissions and
/// retrying once when the first attempt is denied.
pub(crate) fn remove_file_or_tree(path: &Path) -> io::Result<()> {
    match remove(path) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            clear_readonly(path)?;
            remove(path)
        }
        result => result,
    }
}

fn remove(path: &Path) -> io::Result<()> {
    if path.symlink_metadata()?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Give the owner write access to `path`, recursively for a real
/// directory tree. Links and reparse points are left alone: their
/// targets are not part of the payload.
fn clear_readonly(path: &Path) -> io::Result<()> {
    let info = path.symlink_metadata()?;
    if is_link(&info) {
        return Ok(());
    }
    let mut permissions = info.permissions();
    if permissions.readonly() {
        make_writable(&mut permissions, info.is_dir());
        fs::set_permissions(path, permissions)?;
    }
    if info.is_dir() {
        for entry in fs::read_dir(path)? {
            clear_readonly(&entry?.path())?;
        }
    }
    Ok(())
}

/// Make a permissions value writable by its owner. On Windows this
/// clears the read-only attribute; on Unix it adds owner-write (and
/// owner-search for directories) without widening access for anyone else.
fn make_writable(permissions: &mut fs::Permissions, directory: bool) {
    #[cfg(windows)]
    {
        let _ = directory;
        permissions.set_readonly(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let added = if directory { 0o300 } else { 0o200 };
        permissions.set_mode(permissions.mode() | added);
    }
    #[cfg(not(any(windows, unix)))]
    let _ = (permissions, directory);
}

/// Test-only guard that keeps `target` undeletable until it drops, so
/// listing tests can prove one failed expiry does not hide the rest.
#[cfg(all(test, any(windows, unix)))]
pub(crate) fn block_removal(target: &Path) -> RemovalBlock {
    #[cfg(windows)]
    {
        use std::{fs::OpenOptions, os::windows::fs::OpenOptionsExt};
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        fn first_file(path: &Path) -> Option<std::path::PathBuf> {
            if !path.is_dir() {
                return Some(path.to_path_buf());
            }
            for entry in fs::read_dir(path).ok()? {
                if let Some(file) = first_file(&entry.ok()?.path()) {
                    return Some(file);
                }
            }
            None
        }
        // A handle without delete sharing blocks removal, like a file
        // another process still has open. Reading stays allowed so the
        // listing can still verify the record before expiry.
        RemovalBlock {
            _file: OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(first_file(target).unwrap())
                .unwrap(),
        }
    }
    #[cfg(unix)]
    {
        // An unwritable parent keeps the payload from being removed, and
        // clearing the payload's own permissions cannot fix that.
        let directory = target.parent().unwrap().to_path_buf();
        let permissions = fs::metadata(&directory).unwrap().permissions();
        let mut locked = permissions.clone();
        locked.set_readonly(true);
        fs::set_permissions(&directory, locked).unwrap();
        RemovalBlock {
            directory,
            permissions,
        }
    }
}

#[cfg(all(test, any(windows, unix)))]
pub(crate) struct RemovalBlock {
    #[cfg(windows)]
    _file: fs::File,
    #[cfg(unix)]
    directory: std::path::PathBuf,
    #[cfg(unix)]
    permissions: fs::Permissions,
}

#[cfg(all(test, unix))]
impl Drop for RemovalBlock {
    fn drop(&mut self) {
        fs::set_permissions(&self.directory, self.permissions.clone()).unwrap();
    }
}
