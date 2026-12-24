use rayon::{ThreadPool, ThreadPoolBuilder, prelude::*};
use std::{io, sync::LazyLock, thread};

// Share one budget across documents and passes. More simultaneous opens
// can slow down the filesystem, even on machines with many logical CPUs.
pub(super) fn pool() -> Option<&'static ThreadPool> {
    static POOL: LazyLock<Option<ThreadPool>> = LazyLock::new(|| {
        let threads = thread::available_parallelism().ok()?.get().min(8);
        if threads < 2 {
            return None;
        }
        ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("tex-worker-{i}"))
            .build()
            .ok()
    });
    POOL.as_ref()
}

// Parallel BLAKE3 pays for dispatch on large buffers. Always run it in
// the build pool so it shares the limit with concurrent file checks.
pub(super) fn update_hash(hash: &mut blake3::Hasher, bytes: &[u8]) {
    if bytes.len() >= 1024 * 1024
        && let Some(pool) = pool()
    {
        pool.install(|| {
            hash.update_rayon(bytes);
        });
    } else {
        hash.update(bytes);
    }
}

// Keep the original path order when work is stolen between workers.
// A short project can still contain several large figures. Parallelize
// independent files even when there are only two.
pub(super) fn verify_files<T: Sync, U: Send>(
    paths: &[T],
    verify: impl Fn(&T) -> io::Result<U> + Sync,
) -> io::Result<Vec<U>> {
    if paths.len() >= 2
        && let Some(pool) = pool()
    {
        return pool.install(|| paths.par_iter().map(&verify).collect());
    }
    paths.iter().map(verify).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tex::invalid;

    #[test]
    fn verification_preserves_path_order_and_propagates_errors_across_batches() {
        let paths: Vec<usize> = (0..137).collect();
        for count in [0, 1, 2, 5] {
            let small = &paths[..count];
            assert_eq!(verify_files(small, |path| Ok(*path)).unwrap(), small);
        }
        let values = verify_files(&paths, |path| Ok(*path)).unwrap();
        assert_eq!(paths, values);
        let result = verify_files(&paths, |path| {
            if *path == 110 {
                Err(invalid("missing figure"))
            } else {
                Ok(*path)
            }
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn concurrent_builds_keep_their_own_results_and_errors() {
        let paths: Vec<_> = (0..100).collect();
        thread::scope(|scope| {
            let failed = scope.spawn(|| {
                verify_files(&paths, |&index| {
                    if index == 12 {
                        Err(io::Error::other("unreadable chapter"))
                    } else {
                        Ok(index)
                    }
                })
            });
            let verified = verify_files(&paths, |&index| Ok(index + 1)).unwrap();
            assert_eq!(verified, (1..=100).collect::<Vec<_>>());
            assert_eq!(
                failed.join().unwrap().unwrap_err().kind(),
                io::ErrorKind::Other
            );
        });
    }
}
