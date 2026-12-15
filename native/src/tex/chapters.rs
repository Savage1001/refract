//! LaTeX writes a separate auxiliary file for each \include. Only accept
//! the literal, single-level include records emitted by the standard kernel.
use super::{build_cache::verify_files, build_file, invalid, valid_project_component};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

const INPUT: &str = r"\@input";

fn unverifiable() -> io::Error {
    invalid("Cannot verify the chapter reference files")
}

fn chapter(line: &str) -> io::Result<&str> {
    let name = line
        .trim()
        .strip_prefix(r"\@input{")
        .and_then(|s| s.strip_suffix('}'))
        .ok_or_else(unverifiable)?;
    if !name.ends_with(".aux")
        || name.eq_ignore_ascii_case("main.aux")
        || !name.split('/').all(valid_project_component)
        || !name
            .chars()
            .all(|ch| ch.is_alphanumeric() || " -._/".contains(ch))
    {
        return Err(unverifiable());
    }
    Ok(name)
}

pub(super) fn names(main: &str) -> io::Result<BTreeSet<&str>> {
    let mut names = BTreeSet::new();
    if main.contains(INPUT) {
        for line in main.lines().filter(|line| line.contains(INPUT)) {
            if names.len() >= 4096 || !names.insert(chapter(line)?) {
                return Err(unverifiable());
            }
        }
    }
    Ok(names)
}

pub(super) fn read<'a>(
    output: &Path,
    main: &'a str,
    remaining: &mut u64,
) -> io::Result<BTreeMap<&'a str, String>> {
    let names: Vec<_> = names(main)?.into_iter().collect();
    let budget = AtomicU64::new(*remaining);
    let contents = verify_files(&names, |name| {
        let file = build_file(&crate::source_path(output, name)?)?;
        let size = file.metadata()?.len();
        budget
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                n.checked_sub(size)
            })
            .map_err(|_| unverifiable())?;
        let mut text = String::with_capacity(size as usize + 1);
        if file.take(size + 1).read_to_string(&mut text)? as u64 != size || text.contains(INPUT) {
            return Err(unverifiable());
        }
        Ok(text)
    })?;
    *remaining = budget.into_inner();
    Ok(names.into_iter().zip(contents).collect())
}

// BibTeX processes included citations where the command appears, not in
// filename order. Page labels and \bibcite records are LaTeX outputs.
pub(super) fn bibtex_request(main: &str, chapters: &BTreeMap<&str, String>) -> io::Result<String> {
    let mut request = String::new();
    let mut append = |line: &str| {
        if [r"\citation", r"\bibdata", r"\bibstyle"]
            .iter()
            .any(|command| line.trim_start().starts_with(command))
        {
            request.push_str(line);
            request.push('\n');
        }
    };
    for line in main.lines() {
        if line.contains(INPUT) {
            let contents = chapters.get(chapter(line)?).ok_or_else(unverifiable)?;
            contents.lines().for_each(&mut append);
        } else {
            append(line);
        }
    }
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn preserves_interleaved_citations_and_charges_every_chapter() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path();
        fs::create_dir(output.join("sections")).unwrap();
        let z = "\\citation{one}\n\\newlabel{fig}{{1}{2}}\n";
        let a = "\\citation{three,four}\n";
        fs::write(output.join("z.aux"), z).unwrap();
        fs::write(output.join("sections/a.aux"), a).unwrap();
        let main = "\\relax\n\\@input{z.aux}\n\\citation{two}\n\\@input{sections/a.aux}\n\
                    \\bibstyle{plain}\n\\bibdata{refs}\n\\bibcite{one}{1}\n";
        let mut budget = (z.len() + a.len()) as u64;
        let files = read(output, main, &mut budget).unwrap();
        assert_eq!(budget, 0);
        assert_eq!(
            bibtex_request(main, &files).unwrap(),
            "\\citation{one}\n\\citation{two}\n\\citation{three,four}\n\\bibstyle{plain}\n\\bibdata{refs}\n"
        );
        assert!(read(output, main, &mut ((z.len() + a.len() - 1) as u64)).is_err());
        fs::write(output.join("z.aux"), r"\@input{sections/a.aux}").unwrap();
        assert!(read(output, main, &mut 1024).is_err());
        fs::remove_file(output.join("z.aux")).unwrap();
        assert!(read(output, main, &mut 1024).is_err());
    }

    #[test]
    fn rejects_ambiguous_or_nonlocal_chapter_records() {
        for command in [
            r"\@input{../other.aux}",
            r"\@input{/other.aux}",
            r"\@input{C:/other.aux}",
            r"\@input{dir\other.aux}",
            r"\@input{chapter.tex}",
            r"\@input{\name.aux}",
            r"\@input{main.aux}",
            r"\@input{chapter.aux}\relax",
            r"\citation{a}\@input{chapter.aux}",
            "\\@input{chapter.aux}\n\\@input{chapter.aux}",
        ] {
            assert!(names(command).is_err(), "{command}");
        }
    }
}
