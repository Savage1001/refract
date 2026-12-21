use super::{Project, encode_metadata, move_project, new_metadata, write_new_file};
use crate::MAX_PROJECT_FILE_DEPTH;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque, hash_map::Entry},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read},
    path::{Path, PathBuf},
};
use zip::{CompressionMethod, ZipArchive};

const MAX_ARCHIVE_BYTES: u64 = 500 * 1024 * 1024;
const MAX_ENTRIES: usize = 10_000;

pub struct ProjectArchive {
    source: ZipArchive<File>,
    title: String,
    entries: Vec<ArchiveEntry>,
    roots: Vec<String>,
    project_folders: HashSet<String>,
}

struct ArchiveEntry {
    index: usize,
    path: String,
    directory: bool,
    size: u64,
}

struct ArchivePath {
    position: usize,
    spelling: String,
    directory: bool,
}

struct ExtractionBudget {
    entries: usize,
    bytes: u64,
}

impl ProjectArchive {
    pub fn open(path: &Path) -> io::Result<Self> {
        let info = fs::metadata(path)?;
        if !info.is_file() || info.len() > MAX_ARCHIVE_BYTES {
            return Err(invalid("Project archive is too large or is not a file"));
        }
        let mut source = ZipArchive::new(File::open(path)?).map_err(io::Error::other)?;
        let mut entries = read_entries(&mut source)?;
        remove_packaging_metadata(&mut entries);
        if let Some(wrapper) = common_wrapper(&entries) {
            let prefix = format!("{wrapper}/");
            entries.retain(|entry| entry.path != wrapper);
            for entry in &mut entries {
                entry.path.drain(..prefix.len());
            }
        }
        let roots = find_roots(&mut source, &entries)?;
        let project_folders = independent_folders(&roots);
        for entry in &entries {
            let relative = if project_folders.contains(first_component(&entry.path)) {
                entry.path.split_once('/').map_or("", |(_, rest)| rest)
            } else {
                entry.path.as_str()
            };
            if path_depth(relative) > MAX_PROJECT_FILE_DEPTH {
                return Err(invalid("Archive path is nested too deeply"));
            }
        }
        let name = path.file_stem().unwrap_or_default().to_string_lossy();
        let title = if name.trim().is_empty() {
            "Imported Project"
        } else {
            name.trim()
        }
        .to_owned();
        Ok(Self {
            source,
            title,
            entries,
            roots,
            project_folders,
        })
    }

    pub fn roots(&self) -> &[String] {
        &self.roots
    }

    pub fn can_import_all(&self) -> bool {
        !self.project_folders.is_empty()
    }

    pub fn import(mut self, projects_dir: &Path, roots: &[String]) -> io::Result<Project> {
        if roots.is_empty()
            || roots.iter().collect::<HashSet<_>>().len() != roots.len()
            || roots.iter().any(|root| !self.roots.contains(root))
        {
            return Err(invalid("Invalid LaTeX root selection"));
        }
        if roots.len() > 1 && !self.can_import_all() {
            return Err(invalid(
                "To split the archive, put each root in its own top-level folder.",
            ));
        }
        fs::create_dir_all(projects_dir)?;
        let projects_dir = projects_dir.canonicalize()?;
        let scratch = tempfile::Builder::new()
            .prefix(".refract-import-")
            .tempdir_in(&projects_dir)?;
        let mut projects = Vec::new();
        // Allow shared copies beyond the ZIP limit while bounding total staging.
        let mut budget = ExtractionBudget {
            entries: 2 * MAX_ENTRIES,
            bytes: 2 * MAX_ARCHIVE_BYTES,
        };
        for root in roots {
            let (title, relative_root, folder) = if self.can_import_all() {
                let (folder, relative_root) =
                    root.split_once('/').expect("a separate root has a folder");
                (folder, relative_root, Some(folder))
            } else {
                (self.title.as_str(), root.as_str(), None)
            };
            let mut fields = new_metadata(title);
            fields.insert(
                "rootFile".to_owned(),
                Value::String(relative_root.to_owned()),
            );
            let (project, metadata) = encode_metadata(&fields)?;
            let staged = scratch.path().join(&project.id);
            fs::create_dir(&staged)?;
            extract_project(
                &mut self.source,
                &self.entries,
                &self.project_folders,
                folder,
                &staged,
                &mut budget,
            )?;
            write_new_file(&staged.join(".refract.json"), &metadata)?;
            projects.push(project);
        }
        for (index, project) in projects.iter().enumerate() {
            let from = scratch.path().join(&project.id);
            let to = projects_dir.join(&project.id);
            if let Err(error) = move_project(&from, &to, &project.id) {
                let failed_rollback: Vec<_> = projects[..index]
                    .iter()
                    .filter_map(|published| {
                        move_project(
                            &projects_dir.join(&published.id),
                            &scratch.path().join(&published.id),
                            &published.id,
                        )
                        .err()
                        .map(|rollback| format!("{}: {rollback}", published.name))
                    })
                    .collect();
                if !failed_rollback.is_empty() {
                    return Err(io::Error::other(format!(
                        "Import failed. {error}. Couldn’t undo the import of {}",
                        failed_rollback.join(", ")
                    )));
                }
                return Err(error);
            }
        }
        Ok(projects.remove(0))
    }
}

fn independent_folders(roots: &[String]) -> HashSet<String> {
    let mut folders = HashSet::new();
    if roots.len() < 2
        || !roots.iter().all(|name| {
            name.split_once('/')
                .is_some_and(|(folder, _)| folders.insert(folder.to_owned()))
        })
    {
        return HashSet::new();
    }
    folders
}

fn first_component(path: &str) -> &str {
    path.split_once('/').map_or(path, |(first, _)| first)
}

fn read_entries(source: &mut ZipArchive<File>) -> io::Result<Vec<ArchiveEntry>> {
    if source.is_empty() || source.len() > MAX_ENTRIES {
        return Err(invalid("Archive has no files or too many files"));
    }
    if source.has_duplicate_names() {
        return Err(invalid("Archive contains duplicate file names"));
    }
    let mut entries = Vec::new();
    let mut paths = HashMap::new();
    let mut total = 0;
    for index in 0..source.len() {
        let entry = source.by_index_raw(index).map_err(io::Error::other)?;
        let directory = entry.is_dir();
        let size = entry.size();
        if size > MAX_ARCHIVE_BYTES - total {
            return Err(invalid("Project archive is too large"));
        }
        total += size;
        if !directory
            && entry.compression() == CompressionMethod::Stored
            && entry.compressed_size() != size
        {
            return Err(invalid("Invalid stored file size in project archive"));
        }
        let name = entry.name().map_err(io::Error::other)?;
        let name = name.strip_suffix('/').unwrap_or(&name);
        if entry.is_symlink() {
            return Err(invalid("Invalid path in project archive"));
        }
        let mut parent = 0;
        let mut depth = 0usize;
        let mut parts = name.split('/').peekable();
        while let Some(part) = parts.next() {
            depth += 1;
            if depth > MAX_PROJECT_FILE_DEPTH + 2 {
                return Err(invalid("Archive path is nested too deeply"));
            }
            let lower = part.to_lowercase();
            if !valid_archive_component(part, &lower) {
                return Err(invalid("Invalid path in project archive"));
            }
            let is_directory = parts.peek().is_some() || directory;
            let position = paths.len() + 1;
            match paths.entry((parent, lower)) {
                Entry::Occupied(previous) => {
                    let existing: &ArchivePath = previous.get();
                    if !is_directory || !existing.directory || existing.spelling != part {
                        return Err(invalid("Archive contains conflicting paths"));
                    }
                    parent = existing.position;
                }
                Entry::Vacant(entry) => {
                    entry.insert(ArchivePath {
                        position,
                        spelling: part.to_owned(),
                        directory: is_directory,
                    });
                    parent = position;
                }
            }
        }
        entries.push(ArchiveEntry {
            index,
            path: name.to_owned(),
            directory,
            size,
        });
    }
    if entries.iter().all(|entry| entry.directory) {
        return Err(invalid("Archive has no files or too many files"));
    }
    Ok(entries)
}

fn valid_archive_component(part: &str, _lower: &str) -> bool {
    // One shared component validator; archives keep the historical rule that
    // leading-dot components other than `.refract*` are allowed.
    crate::ProjectFilePath::is_valid_archive_component(part)
}

fn remove_packaging_metadata(entries: &mut Vec<ArchiveEntry>) {
    let in_macos_metadata =
        |entry: &ArchiveEntry| entry.path == "__MACOSX" || entry.path.starts_with("__MACOSX/");
    let only_sidecars = entries
        .iter()
        .filter(|entry| !entry.directory && in_macos_metadata(entry))
        .all(|entry| {
            let name = entry.path.rsplit('/').next().unwrap_or_default();
            name.starts_with("._") || name == ".DS_Store"
        });
    entries.retain(|entry| {
        (entry.directory || entry.path.rsplit('/').next() != Some(".DS_Store"))
            && !(only_sidecars && in_macos_metadata(entry))
    });
}

fn common_wrapper(entries: &[ArchiveEntry]) -> Option<String> {
    let first_file = entries.iter().find(|entry| !entry.directory)?;
    let (wrapper, _) = first_file.path.split_once('/')?;
    let prefix = format!("{wrapper}/");
    entries
        .iter()
        .all(|entry| entry.path.starts_with(&prefix) || entry.directory && entry.path == wrapper)
        .then(|| wrapper.to_owned())
}

fn find_roots(source: &mut ZipArchive<File>, entries: &[ArchiveEntry]) -> io::Result<Vec<String>> {
    let mut roots = Vec::new();
    let mut default = None;
    for entry in entries.iter().filter(|entry| !entry.directory) {
        if !entry
            .path
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("tex"))
        {
            continue;
        }
        if entry.path.eq_ignore_ascii_case("main.tex") {
            default = Some(&entry.path);
        }
        let file = source.by_index(entry.index).map_err(io::Error::other)?;
        let mut reader = BufReader::new(file.take(entry.size + 1));
        let mut bytes_read = 0;
        let mut line = Vec::new();
        let mut has_document_class = false;
        loop {
            line.clear();
            let read = reader.read_until(b'\n', &mut line)?;
            if read == 0 {
                break;
            }
            bytes_read += read as u64;
            if !has_document_class {
                has_document_class = document_class_on_line(&String::from_utf8_lossy(&line));
            }
        }
        if bytes_read != entry.size {
            return Err(invalid("Invalid file data in project archive"));
        }
        if has_document_class {
            roots.push(entry.path.clone());
        }
    }
    if let Some(default) = default
        && !roots.contains(default)
    {
        roots.push(default.clone());
    }
    if roots.is_empty() {
        return Err(invalid("Project does not contain a LaTeX root file"));
    }
    Ok(roots)
}

fn document_class_on_line(line: &str) -> bool {
    let mut backslashes = 0;
    let end = line
        .bytes()
        .position(|byte| {
            let comment = byte == b'%' && backslashes % 2 == 0;
            backslashes = if byte == b'\\' { backslashes + 1 } else { 0 };
            comment
        })
        .unwrap_or(line.len());
    line[..end]
        .match_indices(r"\documentclass")
        .any(|(start, command)| {
            let arguments = line[start + command.len()..end].trim_start();
            if let Some(options) = arguments.strip_prefix('[') {
                options
                    .split_once(']')
                    .is_some_and(|(_, rest)| rest.trim_start().starts_with('{'))
            } else {
                arguments.starts_with('{')
            }
        })
}

fn extract_project(
    source: &mut ZipArchive<File>,
    entries: &[ArchiveEntry],
    project_folders: &HashSet<String>,
    project_folder: Option<&str>,
    directory: &Path,
    budget: &mut ExtractionBudget,
) -> io::Result<()> {
    let Some(project_folder) = project_folder else {
        for entry in entries {
            extract_entry(
                source,
                entry,
                &directory.join(&entry.path),
                path_depth(&entry.path),
                budget,
            )?;
        }
        return Ok(());
    };

    let mut occupied = HashSet::new();
    let mut shared = BTreeMap::<_, Vec<_>>::new();
    for entry in entries {
        let first = first_component(&entry.path);
        if first == project_folder {
            if let Some((_, relative)) = entry.path.split_once('/') {
                extract_entry(
                    source,
                    entry,
                    &directory.join(relative),
                    path_depth(relative),
                    budget,
                )?;
                occupied.insert(first_component(relative).to_lowercase());
            }
        } else if !project_folders.contains(first) {
            shared.entry(first).or_default().push(entry);
        }
    }

    // Materialize local paths first so the volume can detect aliases that a
    // string comparison misses. Keep the portable case check for ZIP export.
    let mut conflicts = VecDeque::new();
    for (name, group) in shared {
        if occupied.contains(&name.to_lowercase()) || path_occupied(&directory.join(name))? {
            conflicts.push_back(group);
        } else {
            conflicts.extend(extract_shared_group(source, group, directory, 0, budget)?);
            occupied.insert(name.to_lowercase());
        }
    }
    let basename = "Shared archive files";
    let mut names = std::iter::once(basename.to_owned())
        .chain((2..).map(|number| format!("{basename} ({number})")));
    while let Some(group) = conflicts.pop_front() {
        let target = create_shared_directory(directory, &occupied, &mut names)?;
        let count = group.len();
        let deferred = extract_shared_group(source, group, &target, 1, budget)?;
        if deferred.iter().map(Vec::len).sum::<usize>() == count {
            return Err(invalid(
                "Shared archive paths cannot be created on this volume",
            ));
        }
        conflicts.extend(deferred);
    }
    Ok(())
}

fn extract_shared_group<'a>(
    source: &mut ZipArchive<File>,
    group: Vec<&'a ArchiveEntry>,
    directory: &Path,
    extra_depth: usize,
    budget: &mut ExtractionBudget,
) -> io::Result<Vec<Vec<&'a ArchiveEntry>>> {
    let mut created_directories = HashSet::new();
    let mut conflicts = BTreeMap::<_, Vec<_>>::new();
    for entry in group {
        let ancestors = entry
            .path
            .match_indices('/')
            .map(|(index, _)| &entry.path[..index]);
        let mut conflict = None;
        // Reuse only directories created under this exact archive spelling.
        // If a component aliases another path, defer its whole subtree.
        for prefix in ancestors
            .clone()
            .chain(std::iter::once(entry.path.as_str()))
        {
            let expects_directory = prefix.len() < entry.path.len() || entry.directory;
            if expects_directory && created_directories.contains(prefix) {
                continue;
            }
            if path_occupied(&directory.join(prefix))? {
                conflict = Some(prefix);
                break;
            }
        }
        if let Some(prefix) = conflict {
            conflicts.entry(prefix).or_default().push(entry);
        } else {
            extract_entry(
                source,
                entry,
                &directory.join(&entry.path),
                extra_depth + path_depth(&entry.path),
                budget,
            )?;
            created_directories.extend(ancestors);
            if entry.directory {
                created_directories.insert(entry.path.as_str());
            }
        }
    }
    Ok(conflicts.into_values().collect())
}

fn path_occupied(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn create_shared_directory(
    directory: &Path,
    occupied: &HashSet<String>,
    names: impl Iterator<Item = String>,
) -> io::Result<PathBuf> {
    for name in names {
        let key = name.to_ascii_lowercase();
        let target = directory.join(name);
        if !occupied.contains(&key) && !path_occupied(&target)? {
            fs::create_dir(&target)?;
            return Ok(target);
        }
    }
    unreachable!("archive names are finite")
}

fn extract_entry(
    source: &mut ZipArchive<File>,
    entry: &ArchiveEntry,
    path: &Path,
    depth: usize,
    budget: &mut ExtractionBudget,
) -> io::Result<()> {
    if depth > MAX_PROJECT_FILE_DEPTH {
        return Err(invalid("Archive path is nested too deeply"));
    }
    if budget.entries == 0 || entry.size > budget.bytes {
        return Err(invalid(
            "Imported projects exceed the archive extraction limit",
        ));
    }
    budget.entries -= 1;
    budget.bytes -= entry.size;
    if entry.directory {
        return fs::create_dir_all(path);
    }
    fs::create_dir_all(path.parent().expect("a file in the import has a parent"))?;
    let file = source.by_index(entry.index).map_err(io::Error::other)?;
    let mut target = File::create_new(path)?;
    if io::copy(&mut file.take(entry.size + 1), &mut target)? != entry.size {
        return Err(invalid("Invalid file data in project archive"));
    }
    target.sync_all()?;
    Ok(())
}

fn path_depth(path: &str) -> usize {
    if path.is_empty() {
        0
    } else {
        path.split('/').count()
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{list_projects, read_source};
    use std::io::{Seek, SeekFrom, Write};
    use zip::{ZipWriter, write::SimpleFileOptions};

    fn write_zip(path: &Path, files: &[(&str, &[u8])]) {
        let mut zip = ZipWriter::new(File::create(path).unwrap());
        for (name, content) in files {
            if name.ends_with('/') {
                zip.add_directory(*name, SimpleFileOptions::default())
                    .unwrap();
            } else {
                zip.start_file(*name, SimpleFileOptions::default()).unwrap();
                zip.write_all(content).unwrap();
            }
        }
        zip.finish().unwrap();
    }

    #[test]
    fn unwraps_single_projects_and_preserves_nested_empty_folders() {
        let profile = tempfile::tempdir().unwrap();
        let archive = profile.path().join("Thesis.zip");
        let projects = profile.path().join("projects");
        let paper = br"\% text \documentclass [11pt] {article}";
        write_zip(
            &archive,
            &[
                ("wrapper/paper.tex", paper),
                ("wrapper/chapter.tex", br"% \documentclass{book}"),
                ("wrapper/empty/nested/", b""),
            ],
        );
        let archive = ProjectArchive::open(&archive).unwrap();
        assert_eq!(archive.roots(), ["paper.tex"]);
        assert!(!projects.exists());
        let roots = archive.roots().to_vec();
        let project = archive.import(&projects, &roots).unwrap();
        assert_eq!(project.name, "Thesis");
        assert_eq!(project.root_file(), "paper.tex");
        assert_eq!(
            read_source(&projects, &project, "paper.tex")
                .unwrap()
                .as_bytes(),
            paper
        );
        assert!(projects.join(&project.id).join("empty/nested").is_dir());
        assert!(!projects.join(&project.id).join("wrapper").exists());
    }

    #[test]
    fn imports_all_distinct_project_folders_and_validates_root_choice() {
        let profile = tempfile::tempdir().unwrap();
        let archive = profile.path().join("bundle.zip");
        let projects = profile.path().join("projects");
        write_zip(
            &archive,
            &[
                ("bundle/One/main.tex", br"\documentclass{article}"),
                ("bundle/One/empty/", b""),
                ("bundle/Two/nested/paper.tex", br"\documentclass{book}"),
                ("bundle/Two/picture.bin", &[0, 255]),
            ],
        );
        assert!(
            ProjectArchive::open(&archive)
                .unwrap()
                .import(&projects, &["../outside.tex".into()])
                .is_err()
        );
        assert!(!projects.exists());
        let archive = ProjectArchive::open(&archive).unwrap();
        assert_eq!(archive.roots(), ["One/main.tex", "Two/nested/paper.tex"]);
        let roots = archive.roots().to_vec();
        let first = archive.import(&projects, &roots).unwrap();
        assert_eq!(first.name, "One");
        assert!(projects.join(&first.id).join("empty").is_dir());
        assert!(!projects.join(&first.id).join("picture.bin").exists());
        let all = list_projects(&projects).unwrap();
        assert_eq!(all.len(), 2);
        let second = all.iter().find(|project| project.name == "Two").unwrap();
        assert_eq!(second.root_file(), "nested/paper.tex");
        assert_eq!(
            fs::read(projects.join(&second.id).join("picture.bin")).unwrap(),
            [0, 255]
        );
    }

    #[test]
    fn selecting_one_root_keeps_shared_files_outside_its_folder() {
        let profile = tempfile::tempdir().unwrap();
        let path = profile.path().join("bundle.zip");
        let projects = profile.path().join("projects");
        write_zip(
            &path,
            &[
                ("README.md", b"Shared readme"),
                (".DS_Store", b"Finder metadata"),
                ("__MACOSX/Two/._main.tex", b"AppleDouble metadata"),
                ("One/main.tex", br"\documentclass{article}"),
                (
                    "Two/main.tex",
                    br"\documentclass{book}\input{./body.tex}\input{./shared/definitions.tex}",
                ),
                ("Two/body.tex", b"Body"),
                ("shared/definitions.tex", b"Definitions"),
            ],
        );
        let archive = ProjectArchive::open(&path).unwrap();
        assert!(archive.can_import_all());
        let project = archive.import(&projects, &["Two/main.tex".into()]).unwrap();
        let folder = projects.join(&project.id);
        assert_eq!(project.root_file(), "main.tex");
        assert_eq!(
            read_source(&projects, &project, "body.tex").unwrap(),
            "Body"
        );
        assert_eq!(
            read_source(&projects, &project, "shared/definitions.tex").unwrap(),
            "Definitions"
        );
        assert_eq!(
            fs::read_to_string(folder.join("README.md")).unwrap(),
            "Shared readme"
        );
        assert!(!folder.join("One").exists());
        assert!(!folder.join(".DS_Store").exists());
        assert!(!folder.join("__MACOSX").exists());
        assert_eq!(list_projects(&projects).unwrap().len(), 1);

        let all_projects = profile.path().join("all-projects");
        let archive = ProjectArchive::open(&path).unwrap();
        let roots = archive.roots().to_vec();
        archive.import(&all_projects, &roots).unwrap();
        let imported = list_projects(&all_projects).unwrap();
        assert_eq!(imported.len(), 2);
        for project in imported {
            assert_eq!(
                read_source(&all_projects, &project, "shared/definitions.tex").unwrap(),
                "Definitions"
            );
        }
    }

    #[test]
    fn preserves_relative_inputs_when_shared_paths_conflict() {
        let profile = tempfile::tempdir().unwrap();
        let path = profile.path().join("bundle.zip");
        let projects = profile.path().join("projects");
        write_zip(
            &path,
            &[
                (
                    "One/main.tex",
                    br"\documentclass{article}\input{./body.tex}",
                ),
                ("One/body.tex", b"One body"),
                (
                    "Two/main.tex",
                    br"\documentclass{book}\input{./body.tex}\input{./Shared/definitions.tex}",
                ),
                ("Two/body.tex", b"Two body"),
                ("Two/Shared/definitions.tex", b"Two definitions"),
                ("Two/shared archive files/note.txt", b"Existing folder"),
                ("shared/definitions.tex", b"Shared definitions"),
            ],
        );
        let archive = ProjectArchive::open(&path).unwrap();
        assert!(archive.can_import_all());
        let roots = archive.roots().to_vec();
        archive.import(&projects, &roots).unwrap();
        let imported = list_projects(&projects).unwrap();
        let one = imported
            .iter()
            .find(|project| project.name == "One")
            .unwrap();
        let two = imported
            .iter()
            .find(|project| project.name == "Two")
            .unwrap();
        assert_eq!(one.root_file(), "main.tex");
        assert_eq!(read_source(&projects, one, "body.tex").unwrap(), "One body");
        assert_eq!(
            read_source(&projects, one, "shared/definitions.tex").unwrap(),
            "Shared definitions"
        );
        assert_eq!(two.root_file(), "main.tex");
        assert_eq!(read_source(&projects, two, "body.tex").unwrap(), "Two body");
        assert_eq!(
            read_source(&projects, two, "Shared/definitions.tex").unwrap(),
            "Two definitions"
        );
        assert_eq!(
            read_source(
                &projects,
                two,
                "Shared archive files (2)/shared/definitions.tex"
            )
            .unwrap(),
            "Shared definitions"
        );
        assert_eq!(
            read_source(&projects, two, "shared archive files/note.txt").unwrap(),
            "Existing folder"
        );

        let selected = ProjectArchive::open(&path)
            .unwrap()
            .import(&projects, &["Two/main.tex".into()])
            .unwrap();
        assert_eq!(selected.root_file(), "main.tex");
        assert_eq!(
            read_source(&projects, &selected, "body.tex").unwrap(),
            "Two body"
        );
    }

    #[test]
    fn preserves_local_names_when_the_filesystem_aliases_unicode_paths() {
        let profile = tempfile::tempdir().unwrap();
        let path = profile.path().join("bundle.zip");
        let projects = profile.path().join("projects");
        let local = "\u{039f}\u{03a3}";
        let shared = "\u{03bf}\u{03c3}";
        assert_ne!(local.to_lowercase(), shared.to_lowercase());
        let local_entry = format!("One/{local}");
        fs::write(profile.path().join(local), "Probe").unwrap();
        let names_alias = profile.path().join(shared).is_file();
        write_zip(
            &path,
            &[
                (shared, b"Shared"),
                ("One/main.tex", br"\documentclass{article}"),
                (&local_entry, b"Local"),
                ("Two/main.tex", br"\documentclass{book}"),
            ],
        );
        for all in [false, true] {
            let archive = ProjectArchive::open(&path).unwrap();
            let roots = if all {
                archive.roots().to_vec()
            } else {
                vec!["One/main.tex".into()]
            };
            let one = archive.import(&projects, &roots).unwrap();
            assert_eq!(read_source(&projects, &one, local).unwrap(), "Local");
            let stored_shared = if names_alias {
                format!("Shared archive files/{shared}")
            } else {
                shared.to_owned()
            };
            assert_eq!(
                read_source(&projects, &one, &stored_shared).unwrap(),
                "Shared"
            );
        }
    }

    #[test]
    fn preserves_files_and_subtrees_with_aliased_shared_paths() {
        let profile = tempfile::tempdir().unwrap();
        let path = profile.path().join("bundle.zip");
        let projects = profile.path().join("projects");
        let initial = "\u{039f}\u{03a3}";
        let alternate = "\u{03bf}\u{03c3}";
        fs::write(profile.path().join(initial), "Probe").unwrap();
        let names_alias = profile.path().join(alternate).is_file();
        let first_asset = format!("assets/{initial}");
        let second_asset = format!("assets/{alternate}");
        let first_header = format!("preamble/{initial}/header.tex");
        let second_footer = format!("preamble/{alternate}/footer.tex");
        let second_extra = format!("preamble/{alternate}/extra.tex");
        let first_style = format!("styles/{initial}");
        let second_style = format!("styles/{alternate}/package.sty");
        write_zip(
            &path,
            &[
                ("One/main.tex", br"\documentclass{article}"),
                ("Two/main.tex", br"\documentclass{book}"),
                (&first_asset, b"First asset"),
                (&second_asset, b"Second asset"),
                (&first_header, b"Header"),
                (&second_footer, b"Footer"),
                (&second_extra, b"Extra"),
                (&first_style, b"Style file"),
                (&second_style, b"Style folder"),
            ],
        );
        for all in [false, true] {
            let archive = ProjectArchive::open(&path).unwrap();
            let roots = if all {
                archive.roots().to_vec()
            } else {
                vec!["One/main.tex".into()]
            };
            let one = archive.import(&projects, &roots).unwrap();
            let asset_prefix = if names_alias {
                "Shared archive files/"
            } else {
                ""
            };
            let preamble_prefix = if names_alias {
                "Shared archive files (2)/"
            } else {
                ""
            };
            let style_prefix = if names_alias {
                "Shared archive files (3)/"
            } else {
                ""
            };
            for (name, expected) in [
                (first_asset.clone(), "First asset"),
                (format!("{asset_prefix}{second_asset}"), "Second asset"),
                (first_header.clone(), "Header"),
                (format!("{preamble_prefix}{second_footer}"), "Footer"),
                (format!("{preamble_prefix}{second_extra}"), "Extra"),
                (first_style.clone(), "Style file"),
                (format!("{style_prefix}{second_style}"), "Style folder"),
            ] {
                assert_eq!(
                    read_source(&projects, &one, &name).unwrap(),
                    expected,
                    "{name}"
                );
            }
        }
    }

    #[test]
    #[ignore = "expands more than 500 MiB into temporary project files"]
    fn imports_all_when_shared_copies_exceed_the_size_of_one_archive() {
        let profile = tempfile::tempdir().unwrap();
        let path = profile.path().join("bundle.zip");
        let projects = profile.path().join("projects");
        let shared_size = 260 * 1024 * 1024;
        let mut zip = ZipWriter::new(File::create(&path).unwrap());
        for root in [
            "One/main.tex",
            "Two/main.tex",
            "Three/main.tex",
            "Four/main.tex",
        ] {
            zip.start_file(root, SimpleFileOptions::default()).unwrap();
            zip.write_all(br"\documentclass{article}").unwrap();
        }
        zip.start_file(
            "shared/asset.bin",
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        )
        .unwrap();
        io::copy(&mut io::repeat(0).take(shared_size), &mut zip).unwrap();
        drop(zip.finish().unwrap());

        let archive = ProjectArchive::open(&path).unwrap();
        let roots = archive.roots().to_vec();
        archive.import(&projects, &roots[..2]).unwrap();
        let imported = list_projects(&projects).unwrap();
        assert_eq!(imported.len(), 2);
        for project in imported {
            let asset = projects.join(&project.id).join("shared/asset.bin");
            assert_eq!(fs::metadata(asset).unwrap().len(), shared_size);
        }

        let all_projects = profile.path().join("all-projects");
        let error = ProjectArchive::open(&path)
            .unwrap()
            .import(&all_projects, &roots)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("archive extraction limit"));
        assert_eq!(fs::read_dir(all_projects).unwrap().count(), 0);
    }

    #[test]
    fn accepts_main_tex_fallback_and_rejects_ambiguous_import_all() {
        let profile = tempfile::tempdir().unwrap();
        let archive = profile.path().join("papers.zip");
        let projects = profile.path().join("projects");
        write_zip(
            &archive,
            &[
                ("main.TEX", b"Main text"),
                ("second.tex", br"\documentclass{book}"),
            ],
        );
        let plan = ProjectArchive::open(&archive).unwrap();
        assert_eq!(plan.roots(), ["second.tex", "main.TEX"]);
        let roots = plan.roots().to_vec();
        assert!(plan.import(&projects, &roots).is_err());
        assert!(!projects.exists());
        let project = ProjectArchive::open(&archive)
            .unwrap()
            .import(&projects, &["main.TEX".into()])
            .unwrap();
        assert_eq!(project.root_file(), "main.TEX");
        assert!(projects.join(&project.id).join("second.tex").exists());
    }

    #[test]
    fn rejects_unsafe_archive_paths_and_windows_aliases() {
        let profile = tempfile::tempdir().unwrap();
        let archive = profile.path().join("paper.zip");
        for invalid in [
            "../outside.txt",
            "assets/CON.dat",
            "assets/file. ",
            "assets/.Refract-settings",
            "main.TEX",
        ] {
            write_zip(&archive, &[("main.tex", b"Root"), (invalid, b"Invalid")]);
            assert!(
                ProjectArchive::open(&archive).is_err(),
                "accepted {invalid}"
            );
        }
    }

    #[test]
    fn leaves_no_partially_imported_projects_if_later_zip_data_is_corrupt() {
        let profile = tempfile::tempdir().unwrap();
        let archive = profile.path().join("bundle.zip");
        let projects = profile.path().join("projects");
        write_zip(
            &archive,
            &[
                ("One/main.tex", br"\documentclass{article}"),
                ("Two/main.tex", br"\documentclass{book}"),
                ("Two/broken.bin", b"Valid data"),
            ],
        );
        let mut zip = ZipArchive::new(File::open(&archive).unwrap()).unwrap();
        let offset = zip.by_name("Two/broken.bin").unwrap().data_start().unwrap();
        drop(zip);
        let mut corrupt = File::options().write(true).open(&archive).unwrap();
        corrupt.seek(SeekFrom::Start(offset)).unwrap();
        corrupt.write_all(b"X").unwrap();
        drop(corrupt);
        let archive = ProjectArchive::open(&archive).unwrap();
        let roots = archive.roots().to_vec();
        assert!(archive.import(&projects, &roots).is_err());
        assert!(fs::read_dir(&projects).unwrap().next().is_none());
    }

    #[test]
    fn rejects_archives_exceeding_project_file_depth() {
        let profile = tempfile::tempdir().unwrap();
        let archive = profile.path().join("deep.zip");
        let deep = format!("{}main.tex", "a/".repeat(140));
        write_zip(&archive, &[(&deep, br"\documentclass{article}")]);
        let error = ProjectArchive::open(&archive).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        let wrapper_deep = format!("{}main.tex", "a/".repeat(129));
        write_zip(&archive, &[(&wrapper_deep, br"\documentclass{article}")]);
        let error = ProjectArchive::open(&archive).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_shared_archive_conflict_shifted_beyond_depth_cap() {
        let profile = tempfile::tempdir().unwrap();
        let archive = profile.path().join("bundle.zip");
        let projects = profile.path().join("projects");
        let shared = format!("{}leaf.tex", "s/".repeat(MAX_PROJECT_FILE_DEPTH - 1));
        write_zip(
            &archive,
            &[
                ("One/main.tex", br"\documentclass{article}"),
                ("One/s/local.tex", b"Local"),
                ("Two/main.tex", br"\documentclass{book}"),
                (&shared, b"Shared"),
            ],
        );
        let opened = ProjectArchive::open(&archive).unwrap();
        let roots = opened.roots().to_vec();
        let error = opened.import(&projects, &roots).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(fs::read_dir(&projects).unwrap().next().is_none());
    }
}
