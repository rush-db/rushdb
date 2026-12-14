//! Filesystem operations whose form differs by platform: making directory
//! entries durable and telling two files at one path apart.

use std::io;
use std::path::Path;

/// fsync a directory so file creations, renames and removals in it survive a
/// crash.
///
/// On Windows this is a no-op: a directory cannot be opened as a file there,
/// and NTFS journals directory metadata itself (`SQLite` skips the directory
/// sync on Windows for the same reason).
///
/// # Errors
/// Returns the error from opening or syncing the directory.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let _ = dir;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::fs::File::open(dir)?.sync_all()
    }
}

/// An identity of the file now at `path` that differs from any other file's,
/// including one later created at the same path: device and inode on Unix,
/// volume serial number and file index on Windows. `None` when the file is
/// gone or the platform offers neither.
#[must_use]
pub fn file_identity(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path)
            .ok()
            .map(|meta| (meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let file = std::fs::File::open(path).ok()?;
        // SAFETY: the handle is open for the duration of the call and the
        // zeroed struct is plain data the call only writes into.
        unsafe {
            let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
            if GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) == 0 {
                return None;
            }
            let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
            Some((u64::from(info.dwVolumeSerialNumber), index))
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{file_identity, sync_dir};

    #[test]
    fn sync_dir_accepts_a_directory() {
        let dir = crate::TempPath::dir("platform-fs-sync-dir");
        sync_dir(dir.path()).unwrap();
    }

    #[test]
    fn a_file_recreated_at_the_same_path_has_a_new_identity() {
        let dir = crate::TempPath::dir("platform-fs-identity");
        let path = dir.path().join("segment");
        std::fs::write(&path, b"first").unwrap();
        let first = file_identity(&path).expect("identity of an existing file");
        assert_eq!(file_identity(&path), Some(first));
        // Keep the first file alive under another name so its inode or file
        // index cannot be reused by the file created next.
        let kept = dir.path().join("kept");
        std::fs::rename(&path, &kept).unwrap();
        std::fs::write(&path, b"second").unwrap();
        assert_ne!(file_identity(&path), Some(first));
        assert_eq!(file_identity(&kept), Some(first));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(file_identity(&path), None);
    }
}
