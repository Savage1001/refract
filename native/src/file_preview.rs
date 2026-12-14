use crate::{Project, SOURCE_LIMIT, project_directory, read_local_file, source_path};
use std::{fs, io, path::Path, time::SystemTime};

pub const NOT_TEXT: &str = "This file cannot be previewed as text.";
const TOO_LARGE: &str = "This file is too large to preview.";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageKind {
    Bmp,
    Gif,
    Jpeg,
    Png,
    Svg,
    WebP,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct ThumbnailStamp {
    size: u64,
    modified: SystemTime,
}

pub(crate) fn thumbnail_stamp(entry: &fs::DirEntry, name: &str) -> Option<ThumbnailStamp> {
    let extension = Path::new(name).extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(
        extension.as_str(),
        "bmp" | "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg"
    ) {
        return None;
    }
    let metadata = fs::symlink_metadata(entry.path()).ok()?;
    if metadata.file_type().is_symlink() || crate::project_management::is_link(&metadata) {
        return None;
    }
    Some(ThumbnailStamp {
        size: metadata.len(),
        modified: metadata.modified().ok()?,
    })
}

#[derive(Debug, Eq, PartialEq)]
pub enum Preview {
    Text(String),
    Image(ImageKind, Vec<u8>),
    Pdf(Vec<u8>),
    Unsupported(&'static str),
}

#[derive(PartialEq)]
enum Kind {
    Text,
    Image(ImageKind),
    Pdf,
    Binary,
}

pub fn inspect_file(projects_dir: &Path, project: &Project, name: &str) -> io::Result<Preview> {
    let root = project_directory(projects_dir, project)?;
    let file = source_path(&root, name)?;
    let bytes = match read_local_file(&root, &file, SOURCE_LIMIT) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            return Ok(Preview::Unsupported(TOO_LARGE));
        }
        Err(error) => return Err(error),
    };
    Ok(match kind(name, &bytes) {
        Kind::Text => {
            String::from_utf8(bytes).map_or(Preview::Unsupported(NOT_TEXT), Preview::Text)
        }
        Kind::Image(kind) => Preview::Image(kind, bytes),
        Kind::Pdf => Preview::Pdf(bytes),
        Kind::Binary => Preview::Unsupported(NOT_TEXT),
    })
}

pub fn is_text_asset(name: &str, bytes: &[u8]) -> bool {
    kind(name, bytes) == Kind::Text
}

fn is_pe_executable(bytes: &[u8]) -> bool {
    let Some(lfanew) = bytes.get(0x3c..0x40) else {
        return false;
    };
    let offset = u32::from_le_bytes([lfanew[0], lfanew[1], lfanew[2], lfanew[3]]) as usize;
    bytes
        .get(offset..)
        .is_some_and(|header| header.starts_with(b"PE\0\0"))
}

fn kind(name: &str, bytes: &[u8]) -> Kind {
    let extension = Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if extension == "pdf" || bytes.starts_with(b"%PDF-") {
        return Kind::Pdf;
    }
    match extension.as_str() {
        "bmp" => Kind::Image(ImageKind::Bmp),
        "png" => Kind::Image(ImageKind::Png),
        "jpg" | "jpeg" => Kind::Image(ImageKind::Jpeg),
        "gif" => Kind::Image(ImageKind::Gif),
        "webp" => Kind::Image(ImageKind::WebP),
        "svg" => Kind::Image(ImageKind::Svg),
        "bin" | "sqlite" | "sqlite3" | "db" | "class" | "wasm" | "npy" | "pkl" | "rds" | "zip"
        | "gz" | "tar" | "7z" | "rar" | "exe" | "dll" | "so" | "dylib" | "woff" | "woff2"
        | "ttf" | "otf" | "eot" | "docx" | "xlsx" | "pptx" | "mp3" | "mp4" | "mov" | "avi"
        | "eps" => Kind::Binary,
        _ if bytes.starts_with(b"\x7fELF")
            || (bytes.starts_with(b"MZ") && is_pe_executable(bytes))
            || matches!(
                bytes,
                [b'P', b'K', 3, 4, ..] | [b'P', b'K', 5, 6, ..] | [b'P', b'K', 7, 8, ..]
            )
            || bytes
                .iter()
                .any(|&byte| matches!(byte, 0..=8 | 11 | 14..=31 | 127)) =>
        {
            Kind::Binary
        }
        _ => Kind::Text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::create_project;
    use std::fs::{self, File};

    #[test]
    fn opens_the_same_asset_types_as_the_desktop_file_store() {
        let projects = tempfile::tempdir().unwrap();
        let project = create_project(projects.path(), "Assets").unwrap();
        let root = projects.path().join(&project.id);
        for (path, value, expected) in [
            (
                "note.txt",
                "\u{feff}Plain UTF-8 ✓".as_bytes(),
                Preview::Text("\u{feff}Plain UTF-8 ✓".into()),
            ),
            (
                "bad.tex",
                b"\xff\x80".as_slice(),
                Preview::Unsupported(NOT_TEXT),
            ),
            ("binary.txt", b"A\0B", Preview::Unsupported(NOT_TEXT)),
            (
                "program.EXE",
                b"printable bytes",
                Preview::Unsupported(NOT_TEXT),
            ),
            (
                "empty-archive.txt",
                b"PK\x05\x06 printable",
                Preview::Unsupported(NOT_TEXT),
            ),
            (
                "paper.dat",
                b"%PDF-1.7\n",
                Preview::Pdf(b"%PDF-1.7\n".to_vec()),
            ),
            (
                "diagram.SVG",
                b"<svg/>",
                Preview::Image(ImageKind::Svg, b"<svg/>".to_vec()),
            ),
        ] {
            fs::write(root.join(path), value).unwrap();
            assert_eq!(
                inspect_file(projects.path(), &project, path).unwrap(),
                expected,
                "{path}"
            );
        }
        File::create(root.join("large.txt"))
            .unwrap()
            .set_len(SOURCE_LIMIT as u64 + 1)
            .unwrap();
        assert_eq!(
            inspect_file(projects.path(), &project, "large.txt").unwrap(),
            Preview::Unsupported(TOO_LARGE)
        );
        assert!(inspect_file(projects.path(), &project, "../escape").is_err());
    }

    #[test]
    fn plain_text_starting_with_mz_is_not_binary() {
        for (name, text) in [
            (
                "mz.tex",
                "MZ theorem: every non-empty set of natural numbers has a least element.\n",
            ),
            ("mz.csv", "MZ,value\nfirst,1\nsecond,2\nthird,3\n"),
            ("mz.bib", "MZ reference key\n"),
        ] {
            assert!(kind(name, text.as_bytes()) == Kind::Text, "{name}");
            assert!(is_text_asset(name, text.as_bytes()), "{name}");
        }
    }

    #[test]
    fn mz_headers_with_a_pe_signature_or_control_bytes_stay_binary() {
        let mut pe = vec![b' '; 0x80];
        pe[..2].copy_from_slice(b"MZ");
        pe[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        pe[0x40..0x44].copy_from_slice(b"PE\0\0");
        assert!(is_pe_executable(&pe));
        assert!(kind("program", &pe) == Kind::Binary);
        assert!(!is_text_asset("program", &pe));

        let mut misaligned = pe.clone();
        misaligned[0x3c..0x40].copy_from_slice(&0x10u32.to_le_bytes());
        assert!(!is_pe_executable(&misaligned));

        assert!(kind("short.tex", b"MZ") == Kind::Text);

        let mut dos = b"MZ".to_vec();
        dos.extend_from_slice(&[0; 62]);
        assert!(kind("dos.com", &dos) == Kind::Binary);

        assert!(kind("control.txt", b"MZ\x01text") == Kind::Binary);
    }

    fn dir_entry(root: &Path, name: &str) -> fs::DirEntry {
        fs::read_dir(root)
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| entry.file_name().to_str() == Some(name))
            .unwrap()
    }

    #[test]
    fn thumbnail_stamp_covers_bmp_and_rejects_links() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("photo.bmp"), b"BM").unwrap();
        fs::write(dir.path().join("note.txt"), b"text").unwrap();
        assert!(thumbnail_stamp(&dir_entry(dir.path(), "photo.bmp"), "photo.bmp").is_some());
        assert!(thumbnail_stamp(&dir_entry(dir.path(), "note.txt"), "note.txt").is_none());

        let real = dir.path().join("real.png");
        fs::write(&real, b"\x89PNG").unwrap();
        let link = dir.path().join("link.png");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();
        #[cfg(windows)]
        match std::os::windows::fs::symlink_file(&real, &link) {
            Ok(()) => {}
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied
                    || error.raw_os_error() == Some(1314) =>
            {
                return;
            }
            Err(error) => panic!("Could not create test link. {error}"),
        }
        assert!(thumbnail_stamp(&dir_entry(dir.path(), "link.png"), "link.png").is_none());
    }
}
