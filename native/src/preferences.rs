//! Atomic JSON writes for profile settings. Keep the existing on-disk
//! formatting and crash durability of each record.
use serde::Serialize;
use std::{
    fs,
    io::{self, Write},
    path::Path,
};

pub(crate) enum Durability {
    // A crash may lose the last UI change.
    Atomic,
    // Flush critical records to disk before replacing the old file.
    Sync,
}

pub(crate) fn directory(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub(crate) fn save_json(
    path: &Path,
    value: &impl Serialize,
    durability: Durability,
    trailing_newline: bool,
) -> io::Result<()> {
    let root = directory(path);
    fs::create_dir_all(root)?;
    let mut stage = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(&mut stage, value)?;
    if trailing_newline {
        stage.write_all(b"\n")?;
    }
    stage.flush()?;
    if matches!(durability, Durability::Sync) {
        stage.as_file().sync_all()?;
    }
    stage.persist(path).map(|_| ()).map_err(|error| error.error)
}
