use std::path::{Path, PathBuf};

/// The display name of a dropped path (its final component), falling
/// back to the whole path for root-like inputs.
pub(super) fn dropped_file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// One-line summary of the unsupported files a mixed drop skipped,
/// naming the first two and counting the rest.
pub(super) fn skipped_unsupported_message(rejected: &[PathBuf]) -> String {
    let names: Vec<String> = rejected
        .iter()
        .take(2)
        .map(|path| dropped_file_name(path))
        .collect();
    match rejected.len() {
        0 => String::new(),
        1 => format!("Skipped unsupported file: {}", names[0]),
        2 => format!("Skipped unsupported files: {}", names.join(", ")),
        count => format!(
            "Skipped {count} unsupported files: {}, and {} more",
            names.join(", "),
            count - 2
        ),
    }
}

/// Summary when every file in a drop was rejected (more than one):
/// `Couldn’t attach 3 unsupported files: a.dmg, b.mp4, and 1 more.`
/// with an empty `place`, or `Couldn’t add 3 unsupported files to
/// Project Files: ...` with `place` = `" to Project Files"`. Names
/// the first two files and counts the rest.
pub(super) fn rejected_all_message(verb: &str, place: &str, rejected: &[PathBuf]) -> String {
    let names: Vec<String> = rejected
        .iter()
        .take(2)
        .map(|path| dropped_file_name(path))
        .collect();
    let more = if rejected.len() > 2 {
        format!(", and {} more", rejected.len() - 2)
    } else {
        String::new()
    };
    format!(
        "Couldn’t {verb} {} unsupported files{place}: {}{more}.",
        rejected.len(),
        names.join(", ")
    )
}
