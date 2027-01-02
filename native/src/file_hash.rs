//! File identity and bounded hash reuse for project scans.
//! Builds use BLAKE3 and versions use SHA-256. Each owns a separate cache.
//! Callers verify the handle and reopened path after reading, and use the
//! read start time so slow reads cannot cross the settling threshold.

use serde::Serialize;
use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Coarse timestamps can hide a same-size edit within one tick (up to
/// two seconds on FAT). Only reuse hashes whose reads began after that tick.
/// Windows change time catches ordinary writes that restore the mtime,
/// but mapped writes can leave the entire stamp unchanged.
pub(crate) const STABLE_STAMP_AGE: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize)]
pub(crate) struct FileStamp {
    pub(crate) size: u64,
    #[cfg(unix)]
    identity: (u64, u64, u32),
    #[cfg(unix)]
    times: [(i64, i64); 2],
    #[cfg(windows)]
    identity: (u64, [u8; 16], u32),
    #[cfg(windows)]
    times: [i64; 3],
}

impl FileStamp {
    /// The newest timestamp in the stamp, for settling-age checks.
    pub(crate) fn latest(&self) -> SystemTime {
        #[cfg(unix)]
        {
            let (seconds, nanos) = self.times.iter().max().copied().unwrap_or((0, 0));
            if seconds <= 0 {
                UNIX_EPOCH
            } else {
                UNIX_EPOCH + Duration::new(seconds as u64, nanos.clamp(0, 999_999_999) as u32)
            }
        }
        #[cfg(windows)]
        {
            // FILETIME counts 100ns intervals since 1601-01-01.
            const FILETIME_EPOCH_OFFSET_SECONDS: i64 = 11_644_473_600;
            let filetime = self.times.iter().max().copied().unwrap_or(0);
            let seconds = filetime / 10_000_000 - FILETIME_EPOCH_OFFSET_SECONDS;
            if seconds <= 0 {
                UNIX_EPOCH
            } else {
                UNIX_EPOCH + Duration::new(seconds as u64, ((filetime % 10_000_000) * 100) as u32)
            }
        }
    }
}

#[cfg(unix)]
pub(crate) fn file_stamp(file: &File) -> io::Result<FileStamp> {
    use std::os::unix::fs::MetadataExt;
    let info = file.metadata()?;
    Ok(FileStamp {
        size: info.len(),
        identity: (info.dev(), info.ino(), info.mode()),
        times: [
            (info.mtime(), info.mtime_nsec()),
            (info.ctime(), info.ctime_nsec()),
        ],
    })
}

#[cfg(windows)]
pub(crate) fn file_stamp(file: &File) -> io::Result<FileStamp> {
    use std::{mem::MaybeUninit, os::windows::io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FILE_ID_INFO, FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx,
    };
    let mut basic = MaybeUninit::<FILE_BASIC_INFO>::uninit();
    let mut id = MaybeUninit::<FILE_ID_INFO>::uninit();
    let handle = file.as_raw_handle();
    // Windows initializes each buffer only when the corresponding call succeeds.
    let (basic, id) = unsafe {
        if GetFileInformationByHandleEx(
            handle,
            FileBasicInfo,
            basic.as_mut_ptr().cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        ) == 0
            || GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                id.as_mut_ptr().cast(),
                size_of::<FILE_ID_INFO>() as u32,
            ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        (basic.assume_init(), id.assume_init())
    };
    Ok(FileStamp {
        size: file.metadata()?.len(),
        identity: (
            id.VolumeSerialNumber,
            id.FileId.Identifier,
            basic.FileAttributes,
        ),
        times: [basic.CreationTime, basic.LastWriteTime, basic.ChangeTime],
    })
}

pub(crate) struct HashMemo<T = [u8; 32]> {
    entries: HashMap<PathBuf, MemoEntry<T>>,
    // Scans revisit the same files in order. Hits and updates leave FIFO order intact.
    order: VecDeque<PathBuf>,
    capacity: usize,
}

struct MemoEntry<T> {
    stamp: FileStamp,
    hash: T,
    recorded_at: SystemTime,
}

impl<T: Copy> HashMemo<T> {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        assert!(capacity > 0);
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            capacity,
        }
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, path: &Path) -> bool {
        self.entries.contains_key(path)
    }

    pub(crate) fn get(&self, path: &Path, stamp: &FileStamp) -> Option<T> {
        let entry = self.entries.get(path)?;
        if &entry.stamp != stamp {
            return None;
        }
        let age = entry.recorded_at.duration_since(stamp.latest()).ok()?;
        (age >= STABLE_STAMP_AGE).then_some(entry.hash)
    }

    pub(crate) fn insert(
        &mut self,
        path: PathBuf,
        stamp: FileStamp,
        hash: T,
        recorded_at: SystemTime,
    ) {
        let entry = MemoEntry {
            stamp,
            hash,
            recorded_at,
        };
        if let Some(existing) = self.entries.get_mut(&path) {
            *existing = entry;
            return;
        }
        if self.order.len() == self.capacity {
            let oldest = self.order.pop_front().unwrap();
            self.entries.remove(&oldest);
        }
        self.order.push_back(path.clone());
        self.entries.insert(path, entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuse_requires_a_settled_read_and_matching_stamp() {
        let stamp = file_stamp(&tempfile::tempfile().unwrap()).unwrap();
        let settled = stamp.latest() + STABLE_STAMP_AGE;
        let path = Path::new("figure");
        let mut memo = HashMemo::with_capacity(2);
        memo.insert(
            path.into(),
            stamp.clone(),
            [1; 32],
            settled - Duration::from_millis(1),
        );
        assert_eq!(memo.get(path, &stamp), None);
        memo.insert(path.into(), stamp.clone(), [2; 32], settled);
        assert_eq!(memo.get(path, &stamp), Some([2; 32]));
        let changed = FileStamp {
            size: stamp.size + 1,
            ..stamp
        };
        assert_eq!(memo.get(path, &changed), None);
    }

    #[test]
    fn reads_and_updates_do_not_change_eviction_order_or_consume_slots() {
        let stamp = file_stamp(&tempfile::tempfile().unwrap()).unwrap();
        let settled = stamp.latest() + STABLE_STAMP_AGE;
        let mut memo = HashMemo::with_capacity(2);
        for i in 0..2 {
            memo.insert(i.to_string().into(), stamp.clone(), [1; 32], settled);
        }
        let first = Path::new("0");
        memo.insert(first.into(), stamp.clone(), [2; 32], settled);
        assert_eq!(memo.get(first, &stamp), Some([2; 32]));
        memo.insert("next".into(), stamp.clone(), [3; 32], settled);
        assert_eq!(memo.get(first, &stamp), None);
        assert_eq!(memo.get(Path::new("1"), &stamp), Some([1; 32]));
        assert_eq!(memo.get(Path::new("next"), &stamp), Some([3; 32]));
        assert_eq!(memo.order.len(), 2);
    }
}
