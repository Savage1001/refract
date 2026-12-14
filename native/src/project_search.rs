use crate::{
    Project, ProjectFilePath, file_preview::is_text_asset, open_local_file, project_directory,
    project_management,
};
use regex::{Regex, RegexBuilder};
use std::{
    fs,
    io::{self, Read},
    ops::Range,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

const MAX_SEARCH_BYTES: u64 = 2 * 1024 * 1024;
const MAX_RESULTS: usize = 200;
const MAX_EXCERPT_UNITS: usize = 240;
const SEARCH_PREFIX_BYTES: u64 = 8 * 1024;

#[derive(Clone)]
pub struct SearchHit {
    pub file: ProjectFilePath,
    pub line: u32,
    pub column: usize,
    pub length: usize,
    pub excerpt: String,
    pub highlight: Option<Range<usize>>,
}

/// Search saved UTF-8 files. Coordinates use UTF-16 so they agree with the existing editor.
pub fn search_project(
    projects_dir: &Path,
    project: &Project,
    query: &str,
    cancelled: &AtomicBool,
) -> io::Result<Vec<SearchHit>> {
    if query.trim().is_empty() || query.len() as u64 > MAX_SEARCH_BYTES {
        return Ok(Vec::new());
    }
    let needle = RegexBuilder::new(&regex::escape(query))
        .case_insensitive(true)
        .build()
        .map_err(io::Error::other)?;
    let root = project_directory(projects_dir, project)?;
    if project_management::is_link(&fs::symlink_metadata(&root)?) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Linked project folder",
        ));
    }
    let mut search = Search {
        needle,
        cancelled,
        results: Vec::new(),
        bytes: Vec::new(),
    };
    search.visit(&root, &ProjectFilePath::ROOT)?;
    Ok(search.results)
}

struct Search<'a> {
    needle: Regex,
    cancelled: &'a AtomicBool,
    results: Vec<SearchHit>,
    bytes: Vec<u8>,
}

impl Search<'_> {
    fn finished(&self) -> bool {
        self.results.len() == MAX_RESULTS || self.cancelled.load(Ordering::Relaxed)
    }

    fn visit(&mut self, root: &Path, folder: &ProjectFilePath) -> io::Result<()> {
        // Iterative walk: folders beyond the depth cap implied by
        // `ProjectFilePath` are skipped instead of recursing without bound.
        let mut pending = vec![folder.clone()];
        while let Some(folder) = pending.pop() {
            for entry in fs::read_dir(root.join(&folder))? {
                if self.finished() {
                    break;
                }
                let entry = entry?;
                let name = entry.file_name();
                let Some(name) = name
                    .to_str()
                    .filter(|name| ProjectFilePath::validate_component(name).is_ok())
                else {
                    continue;
                };
                // Inspect the entry itself, not its target: `symlink_metadata`
                // never follows the link, so a linked folder or Windows
                // junction is skipped instead of being searched through.
                let info = match fs::symlink_metadata(entry.path()) {
                    Ok(info) => info,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                if info.file_type().is_symlink() || project_management::is_link(&info) {
                    continue;
                }
                let Ok(path) = folder.join_component(name) else {
                    continue;
                };
                if info.is_dir() {
                    pending.push(path);
                } else if info.is_file()
                    && info.len() <= MAX_SEARCH_BYTES
                    && let Err(error) = self.search_file(root, &path)
                    && error.kind() != io::ErrorKind::NotFound
                {
                    return Err(error);
                }
            }
            if self.finished() {
                break;
            }
        }
        Ok(())
    }

    fn search_file(&mut self, root: &Path, path: &ProjectFilePath) -> io::Result<()> {
        // Known binary assets cannot hold searchable text, so skip them
        // before opening or reading the file at all.
        if is_known_binary_asset(path) {
            return Ok(());
        }
        self.bytes.clear();
        let mut file = open_local_file(root, &root.join(path))?;
        // For unknown extensions, a small prefix is enough to spot the
        // binary signatures and control bytes `is_text_asset` looks for.
        // A text prefix can never be misclassified here: those checks only
        // inspect the leading magic bytes and bytes present in the prefix,
        // which are also present in the whole file.
        file.by_ref()
            .take(SEARCH_PREFIX_BYTES)
            .read_to_end(&mut self.bytes)?;
        if !is_text_asset(path, &self.bytes) {
            return Ok(());
        }
        // A short prefix read (`< SEARCH_PREFIX_BYTES`) reached EOF, so the
        // prefix is the whole file and the check above already settled it:
        // skip both the remaining read and a repeat classification.
        let prefix_len = self.bytes.len();
        if prefix_len == SEARCH_PREFIX_BYTES as usize {
            file.take(MAX_SEARCH_BYTES + 1 - prefix_len as u64)
                .read_to_end(&mut self.bytes)?;
            if self.bytes.len() as u64 > MAX_SEARCH_BYTES {
                return Ok(());
            }
            // The prefix check settled the extension and leading-magic
            // classification, so only control bytes in the remainder can
            // still reclassify the file. Scanning just the remainder also
            // keeps magic bytes at the boundary from being mistaken for
            // leading magic. The byte set mirrors `file_preview::kind`.
            if self.bytes[prefix_len..]
                .iter()
                .any(|&byte| matches!(byte, 0..=8 | 11 | 14..=31 | 127))
            {
                return Ok(());
            }
        }
        let Ok(text) = std::str::from_utf8(&self.bytes) else {
            return Ok(());
        };
        // One whole-buffer scan lets non-matching files skip the per-line
        // regex work below. Any per-line match (which excludes a leading
        // BOM on the first line) is also present in `text`, so this gate
        // can only over-accept, never miss a hit the loop would produce.
        if !self.needle.is_match(text) {
            return Ok(());
        }
        for (index, line) in text.split('\n').enumerate() {
            if self.finished() {
                break;
            }
            let line = line.strip_suffix('\r').unwrap_or(line);
            // Skip the BOM during search. Keep it in offsets because the editor
            // opens the same source with the BOM preserved.
            let start =
                usize::from(index == 0 && line.starts_with('\u{feff}')) * '\u{feff}'.len_utf8();
            let Some(found) = self.needle.find(&line[start..]) else {
                continue;
            };
            let (excerpt, highlight) = windowed_excerpt(
                &line[start..],
                found.start()..found.end(),
                MAX_EXCERPT_UNITS,
            );
            self.results.push(SearchHit {
                file: path.clone(),
                line: index as u32 + 1,
                column: line[..start + found.start()].encode_utf16().count(),
                length: found.as_str().encode_utf16().count(),
                excerpt,
                highlight: Some(highlight),
            });
        }
        Ok(())
    }
}

fn is_known_binary_asset(path: &ProjectFilePath) -> bool {
    let extension = Path::new(path.as_str())
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    [
        "pdf", "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "zip", "gz", "tar", "ttf", "otf",
        "woff", "woff2",
    ]
    .iter()
    .any(|binary| extension.eq_ignore_ascii_case(binary))
}

/// Longest prefix of `text` that fits within `max_units` UTF-16 code units.
fn truncate_utf16(text: &str, max_units: usize) -> &str {
    &text[..floor_units(text, max_units)]
}

/// Byte index of the last char boundary at most `max_units` UTF-16 code
/// units into `text`.
fn floor_units(text: &str, max_units: usize) -> usize {
    let mut units = 0;
    for (byte, ch) in text.char_indices() {
        units += ch.len_utf16();
        if units > max_units {
            return byte;
        }
    }
    text.len()
}

/// Byte index reached by walking back from `end` over at most `max_units`
/// UTF-16 code units.
fn extend_back_units(text: &str, end: usize, max_units: usize) -> usize {
    let mut units = 0;
    let mut start = end;
    for (byte, ch) in text[..end].char_indices().rev() {
        units += ch.len_utf16();
        if units > max_units {
            break;
        }
        start = byte;
    }
    start
}

/// Excerpt of `line` around `match_range` (byte offsets), capped at
/// `max_units` UTF-16 code units. Returns the excerpt and the byte range of
/// the match inside it.
///
/// A match that fits within the budget keeps the line's start as the
/// excerpt start. A match past the budget gets a window centered around it,
/// marked with `…` where the line was trimmed, so a match far down a long
/// LaTeX line still carries its text and a valid highlight.
fn windowed_excerpt(
    line: &str,
    match_range: Range<usize>,
    max_units: usize,
) -> (String, Range<usize>) {
    let match_end_units = line[..match_range.end].encode_utf16().count();
    if match_end_units <= max_units {
        return (truncate_utf16(line, max_units).to_owned(), match_range);
    }

    let match_start_units = line[..match_range.start].encode_utf16().count();
    let match_units = match_end_units - match_start_units;
    // Reserve one unit for each ellipsis, and keep at least one unit of
    // the match visible when the budget allows it.
    let shown_units = match_units.min(max_units.saturating_sub(2).max(1));
    let shown_end =
        match_range.start + floor_units(&line[match_range.start..match_range.end], shown_units);

    // Spend the remaining budget mostly after the match, but keep a third
    // of it as leading context so the match does not sit at the very edge.
    let remaining = max_units.saturating_sub(shown_units + 2);
    let leading_units = remaining / 3;
    let trailing_units = remaining - leading_units;
    let window_start = extend_back_units(line, match_range.start, leading_units);
    let window_end = shown_end + floor_units(&line[shown_end..], trailing_units);

    let mut excerpt = String::new();
    if window_start > 0 {
        excerpt.push('…');
    }
    let prefix = excerpt.len();
    excerpt.push_str(&line[window_start..window_end]);
    let highlight =
        (prefix + match_range.start - window_start)..(prefix + shown_end - window_start);
    if window_end < line.len() {
        excerpt.push('…');
    }
    (excerpt, highlight)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::create_project;

    /// Make a directory link that does not need Developer Mode on Windows: a
    /// junction is a reparse point, so it is skipped like a symlink.
    fn link_directory(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .status()
                .expect("Could not run mklink for the test link");
            assert!(status.success(), "Could not create the test junction");
        }
    }

    fn search_one_file(contents: &str, query: &str) -> Vec<SearchHit> {
        let projects = tempfile::tempdir().unwrap();
        let project = create_project(projects.path(), "Paper").unwrap();
        let folder = projects.path().join(&project.id);
        fs::write(folder.join("main.tex"), contents).unwrap();
        let cancelled = AtomicBool::new(false);
        search_project(projects.path(), &project, query, &cancelled).unwrap()
    }

    #[test]
    fn centers_excerpt_on_a_match_past_the_budget() {
        // 150 "é" (1 unit each) then an emoji (2 units) then 149 "x":
        // the match starts at UTF-16 unit 301, well past the 240 budget.
        let prefix = format!("{}🚀{}", "é".repeat(150), "x".repeat(149));
        let hits = search_one_file(&format!("{prefix}needle 🚀 tail\n"), "needle");
        assert_eq!(hits.len(), 1);
        let hit = &hits[0];
        assert_eq!(hit.column, 301);
        assert!(hit.excerpt.encode_utf16().count() <= MAX_EXCERPT_UNITS);
        assert!(hit.excerpt.starts_with('…'));
        let highlight = hit
            .highlight
            .clone()
            .expect("a match past the budget must be highlighted");
        assert!(hit.excerpt.is_char_boundary(highlight.start));
        assert!(hit.excerpt.is_char_boundary(highlight.end));
        assert_eq!(&hit.excerpt[highlight], "needle");
    }

    #[test]
    fn keeps_short_line_excerpts_starting_at_zero() {
        let hits = search_one_file("needle at the start\n", "needle");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].excerpt, "needle at the start");
        assert_eq!(hits[0].highlight, Some(0..6));
        assert!(!hits[0].excerpt.contains('…'));
    }

    #[test]
    fn clamps_a_match_longer_than_the_excerpt_budget() {
        let line = format!("before {}", "🚀".repeat(MAX_EXCERPT_UNITS));
        let start = "before ".len();
        let (excerpt, highlight) = windowed_excerpt(&line, start..line.len(), MAX_EXCERPT_UNITS);
        assert!(excerpt.encode_utf16().count() <= MAX_EXCERPT_UNITS);
        assert!(excerpt.is_char_boundary(highlight.start));
        assert!(excerpt.is_char_boundary(highlight.end));
        assert!(highlight.end > highlight.start);
        assert!(excerpt[highlight].chars().all(|ch| ch == '🚀'));
        // Both ends of the line are cut, so both are marked.
        assert!(excerpt.starts_with('…'));
        assert!(excerpt.ends_with('…'));
    }

    #[test]
    fn finds_literal_unicode_matches_in_nested_files() {
        let projects = tempfile::tempdir().unwrap();
        let project = create_project(projects.path(), "Paper").unwrap();
        let folder = projects.path().join(&project.id);
        fs::create_dir(folder.join("sections")).unwrap();
        fs::write(
            folder.join("sections/paper.tex"),
            "\u{feff}İ A.b axb\r\n𐐀 FINDING finding\n",
        )
        .unwrap();
        fs::write(folder.join("binary.bin"), b"finding\0").unwrap();
        fs::write(folder.join("graphic.svg"), "<svg>finding</svg>").unwrap();
        fs::write(folder.join("document.pdf"), "%PDF-1.7\nfinding").unwrap();
        fs::write(folder.join("control.txt"), b"finding\x01").unwrap();
        fs::write(folder.join("invalid.txt"), b"finding\xff").unwrap();
        fs::write(folder.join(".hidden"), "finding").unwrap();
        let cancelled = AtomicBool::new(false);

        let matches = search_project(projects.path(), &project, "a.b", &cancelled).unwrap();
        assert_eq!(matches.len(), 1);
        let hit = &matches[0];
        assert_eq!(
            (hit.file.as_str(), hit.line, hit.column, hit.length),
            ("sections/paper.tex", 1, 3, 3)
        );
        assert_eq!(&hit.excerpt[hit.highlight.clone().unwrap()], "A.b");
        let matches = search_project(projects.path(), &project, "finding", &cancelled).unwrap();
        assert_eq!(matches.len(), 1);
        let hit = &matches[0];
        assert_eq!((hit.line, hit.column, hit.length), (2, 3, 7));
        assert_eq!(&hit.excerpt[hit.highlight.clone().unwrap()], "FINDING");
    }

    #[test]
    fn limits_results_and_skips_oversized_files() {
        let projects = tempfile::tempdir().unwrap();
        let project = create_project(projects.path(), "Paper").unwrap();
        let folder = projects.path().join(&project.id);
        let long_line = format!("{}🚀 needle", "x".repeat(MAX_EXCERPT_UNITS - 1));
        fs::write(
            folder.join("main.tex"),
            format!("{long_line}\n{}", "needle\n".repeat(MAX_RESULTS)),
        )
        .unwrap();
        fs::write(
            folder.join("oversized.tex"),
            "oversized needle\n".repeat(125_000),
        )
        .unwrap();
        let cancelled = AtomicBool::new(false);

        let hits = search_project(projects.path(), &project, "needle", &cancelled).unwrap();
        assert_eq!(hits.len(), MAX_RESULTS);
        assert!(hits.iter().all(|hit| hit.file == "main.tex"));
        assert_eq!(hits[0].column, MAX_EXCERPT_UNITS + 2);
        assert!(hits[0].excerpt.encode_utf16().count() <= MAX_EXCERPT_UNITS);
        let highlight = hits[0]
            .highlight
            .clone()
            .expect("a match past the budget must be highlighted");
        assert_eq!(&hits[0].excerpt[highlight], "needle");
        assert!(
            search_project(projects.path(), &project, "oversized needle", &cancelled)
                .unwrap()
                .is_empty()
        );
        cancelled.store(true, Ordering::Relaxed);
        assert!(
            search_project(projects.path(), &project, "needle", &cancelled)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn skips_linked_folders() {
        let projects = tempfile::tempdir().unwrap();
        let project = create_project(projects.path(), "Paper").unwrap();
        let folder = projects.path().join(&project.id);
        fs::write(folder.join("main.tex"), "needle at home\n").unwrap();
        let outside = projects.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("secret.tex"), "needle outside\n").unwrap();
        link_directory(&outside, &folder.join("linked"));
        let cancelled = AtomicBool::new(false);

        let hits = search_project(projects.path(), &project, "needle", &cancelled).unwrap();
        let files = hits.iter().map(|hit| hit.file.as_str()).collect::<Vec<_>>();
        assert_eq!(files, ["main.tex"], "linked folder was searched");
    }

    #[test]
    fn skips_folders_beyond_the_depth_cap_without_overflowing() {
        let projects = tempfile::tempdir().unwrap();
        let project = create_project(projects.path(), "Paper").unwrap();
        let folder = projects.path().join(&project.id);
        fs::write(folder.join("main.tex"), "needle at the root\n").unwrap();
        #[cfg(windows)]
        let deep_folder = Path::new(&format!(r"\\?\{}", folder.display())).join("a");
        #[cfg(not(windows))]
        let deep_folder = folder.join("a");
        let deep_parent = deep_folder.join("a/".repeat(149));
        fs::create_dir_all(&deep_parent).unwrap();
        fs::write(deep_parent.join("deep.tex"), "needle far below\n").unwrap();
        let cancelled = AtomicBool::new(false);

        let hits = search_project(projects.path(), &project, "needle", &cancelled).unwrap();
        assert_eq!(
            hits.len(),
            1,
            "deep hits: {:?}",
            hits.iter().map(|h| h.file.to_string()).collect::<Vec<_>>()
        );
        assert_eq!(hits[0].file, "main.tex");
    }

    #[test]
    fn skips_known_binary_extensions_without_opening_the_file() {
        const BINARY_EXTENSIONS: [&str; 15] = [
            "pdf", "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "zip", "gz", "tar", "ttf",
            "otf", "woff", "woff2",
        ];
        let projects = tempfile::tempdir().unwrap();
        let project = create_project(projects.path(), "Paper").unwrap();
        let folder = projects.path().join(&project.id);
        for extension in BINARY_EXTENSIONS {
            fs::write(folder.join(format!("asset.{extension}")), "finding\n").unwrap();
        }
        fs::write(folder.join("asset.PNG"), "finding\n").unwrap();
        fs::write(folder.join("main.tex"), "finding\n").unwrap();
        let cancelled = AtomicBool::new(false);

        // A missing binary-extension file is skipped successfully, which
        // can only happen before any open/read is attempted. A missing
        // text file still errors, proving the contrast above is real.
        let mut search = Search {
            needle: Regex::new("finding").unwrap(),
            cancelled: &cancelled,
            results: Vec::new(),
            bytes: Vec::new(),
        };
        for extension in BINARY_EXTENSIONS {
            let missing = ProjectFilePath::new(&format!("missing.{extension}")).unwrap();
            assert!(
                search.search_file(projects.path(), &missing).is_ok(),
                ".{extension} should be skipped without opening"
            );
        }
        assert!(search.results.is_empty());
        let missing_text = ProjectFilePath::new("missing.tex").unwrap();
        assert!(search.search_file(projects.path(), &missing_text).is_err());

        // Plain-text payloads inside binary-extension files never match,
        // while the same payload in a text file still does.
        let hits = search_project(projects.path(), &project, "finding", &cancelled).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].file, "main.tex");
    }

    #[test]
    fn reads_past_the_prefix_but_still_skips_late_binary_bytes() {
        let prefix_len = SEARCH_PREFIX_BYTES as usize;
        let projects = tempfile::tempdir().unwrap();
        let project = create_project(projects.path(), "Paper").unwrap();
        let folder = projects.path().join(&project.id);
        fs::write(
            folder.join("big.tex"),
            format!("{}\nneedle here\n", "x".repeat(9_000)),
        )
        .unwrap();
        // Control byte as the first byte past the prefix still skips.
        fs::write(
            folder.join("late-binary.dat"),
            format!("{}\0needle", "y".repeat(prefix_len)),
        )
        .unwrap();
        // Leading-magic bytes at the boundary are not leading magic: the
        // file starts with text, so it stays searchable.
        fs::write(
            folder.join("boundary-magic.dat"),
            format!("{}%PDF-needle\n", "z".repeat(prefix_len)),
        )
        .unwrap();
        // Exactly one prefix long: the remainder read yields nothing.
        fs::write(
            folder.join("exact-prefix.tex"),
            format!("{}needle", "x".repeat(prefix_len - "needle".len())),
        )
        .unwrap();
        let cancelled = AtomicBool::new(false);

        let hits = search_project(projects.path(), &project, "needle", &cancelled).unwrap();
        assert_eq!(
            hits.len(),
            3,
            "hits: {:?}",
            hits.iter().map(|h| h.file.to_string()).collect::<Vec<_>>()
        );
        for expected in [
            ("big.tex", 2, 0),
            ("boundary-magic.dat", 1, prefix_len + "%PDF-".len()),
            ("exact-prefix.tex", 1, prefix_len - "needle".len()),
        ] {
            assert!(
                hits.iter()
                    .any(|hit| (hit.file.as_str(), hit.line as usize, hit.column) == expected),
                "missing hit {expected:?}"
            );
        }
    }
}
