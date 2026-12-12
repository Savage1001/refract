//! Atomic JSON writes for profile settings. Keep the existing on-disk
//! formatting and crash durability of each record.
use serde::Serialize;
use std::{
    fs,
    io::{self, BufWriter, Write},
    path::Path,
};

pub(crate) enum Durability {
    // A crash may lose the last UI change.
    Atomic,
    // Flush critical records to disk before replacing the old file.
    Sync,
}

pub(crate) enum TrailingNewline {
    Yes,
    No,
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
    trailing_newline: TrailingNewline,
) -> io::Result<()> {
    let root = directory(path);
    fs::create_dir_all(root)?;
    let mut stage = tempfile::NamedTempFile::new_in(root)?;
    {
        let mut writer = BufWriter::new(&mut stage);
        serde_json::to_writer(&mut writer, value)?;
        if matches!(trailing_newline, TrailingNewline::Yes) {
            writer.write_all(b"\n")?;
        }
        writer.flush()?;
    }
    if matches!(durability, Durability::Sync) {
        stage.as_file().sync_all()?;
    }
    stage.persist(path).map(|_| ()).map_err(|error| error.error)
}
