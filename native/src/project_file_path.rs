use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{borrow::Borrow, error::Error, fmt, ops::Deref, path::Path, str::FromStr};

/// Maximum number of components in a project-relative path. Tree walks stop
/// (with an error) beyond this depth instead of recursing without bound.
pub const MAX_PROJECT_FILE_DEPTH: usize = 128;

/// Maximum bytes in one path component (the Windows/NTFS component limit).
pub const MAX_PROJECT_COMPONENT_BYTES: usize = 255;

const INVALID_MESSAGE: &str = "Invalid project file path";

/// A validated, slash-normalized, project-relative file or folder path.
///
/// The empty path is the project root. Every other path is one or more
/// components joined by `/`; backslashes in input are normalized to `/`
/// before validation. Construction is the single validation point, so a
/// `ProjectFilePath` can never hold a traversal, an absolute path, a hidden
/// (leading-dot) component, a case-insensitive `.refract*` component, a
/// Windows device name, a trailing-dot/space component, a control or
/// `<>:"|?*` character, or an over-long component.
#[derive(Clone, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ProjectFilePath {
    inner: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidProjectFilePath(&'static str);

impl InvalidProjectFilePath {
    pub fn new(message: &'static str) -> Self {
        Self(message)
    }
}

impl fmt::Display for InvalidProjectFilePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl Error for InvalidProjectFilePath {}

impl From<InvalidProjectFilePath> for std::io::Error {
    fn from(error: InvalidProjectFilePath) -> Self {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, error.0)
    }
}

fn invalid() -> InvalidProjectFilePath {
    InvalidProjectFilePath(INVALID_MESSAGE)
}

/// One component validator shared by project paths, archive entries, uploads,
/// and view-layer name checks. `reject_leading_dot` is the stricter project
/// tree rule (hidden entries are never visible project paths); archive
/// extraction keeps the historical rule that only `.refract*` components are
/// reserved, so packaging sidecars such as `.DS_Store` stay importable.
fn component_is_valid(part: &str, reject_leading_dot: bool) -> bool {
    if part.is_empty()
        || part.len() > MAX_PROJECT_COMPONENT_BYTES
        || part == "."
        || part == ".."
        || (reject_leading_dot && part.starts_with('.'))
        || part.ends_with(['.', ' '])
        || part
            .chars()
            .any(|c| c <= '\u{1f}' || c == '\u{7f}' || "<>:\"|?*/\\".contains(c))
    {
        return false;
    }
    let lower = part.to_lowercase();
    if lower.starts_with(".refract") {
        return false;
    }
    let device = lower
        .split('.')
        .next()
        .unwrap_or(lower.as_str())
        .trim_end_matches(' ');
    if matches!(device, "con" | "prn" | "aux" | "nul") {
        return false;
    }
    !device
        .strip_prefix("com")
        .or_else(|| device.strip_prefix("lpt"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

impl ProjectFilePath {
    pub const ROOT: Self = Self {
        inner: String::new(),
    };

    /// Normalize separators and validate `value` as a project-relative path.
    /// The empty string is the project root.
    pub fn new(value: &str) -> Result<Self, InvalidProjectFilePath> {
        let normalized: String = value
            .chars()
            .map(|c| if c == '\\' { '/' } else { c })
            .collect();
        Self::from_normalized(normalized)
    }

    fn from_normalized(normalized: String) -> Result<Self, InvalidProjectFilePath> {
        if normalized.is_empty() {
            return Ok(Self::ROOT);
        }
        let mut components = 0usize;
        for part in normalized.split('/') {
            if !component_is_valid(part, true) {
                return Err(invalid());
            }
            components += 1;
            if components > MAX_PROJECT_FILE_DEPTH {
                return Err(invalid());
            }
        }
        Ok(Self { inner: normalized })
    }

    /// Validate a single file or folder name (no separators) with the same
    /// rules used for each component of a project path.
    pub fn validate_component(name: &str) -> Result<(), InvalidProjectFilePath> {
        if component_is_valid(name, true) {
            Ok(())
        } else {
            Err(invalid())
        }
    }

    /// The archive-entry component rule: like [`Self::validate_component`]
    /// except that leading-dot components other than `.refract*` are allowed.
    pub(crate) fn is_valid_archive_component(part: &str) -> bool {
        component_is_valid(part, false)
    }

    /// Whether a single component is a reserved `.refract*` name, compared
    /// case-insensitively.
    pub(crate) fn is_refract_reserved(name: &str) -> bool {
        name.to_lowercase().starts_with(".refract")
    }

    pub fn as_str(&self) -> &str {
        &self.inner
    }

    pub fn is_root(&self) -> bool {
        self.inner.is_empty()
    }

    pub fn depth(&self) -> usize {
        if self.is_root() {
            0
        } else {
            self.inner.split('/').count()
        }
    }

    pub fn components(&self) -> Vec<&str> {
        if self.is_root() {
            Vec::new()
        } else {
            self.inner.split('/').collect()
        }
    }

    /// The final component, or `""` for the root.
    pub fn name(&self) -> &str {
        self.inner.rsplit('/').next().unwrap_or("")
    }

    /// The parent path: `None` for the root, the root for a top-level path.
    pub fn parent(&self) -> Option<ProjectFilePath> {
        if self.is_root() {
            None
        } else {
            Some(
                Self::from_normalized(self.parent_str().to_owned())
                    .expect("parent of a valid path"),
            )
        }
    }

    /// The parent path as a slice (`""` for the root and top-level paths).
    pub fn parent_str(&self) -> &str {
        self.inner.rsplit_once('/').map_or("", |(parent, _)| parent)
    }

    /// Every proper ancestor below the root, shallowest first. For
    /// `a/b/c.tex` this is `["a", "a/b"]`.
    pub fn ancestors(&self) -> Vec<ProjectFilePath> {
        let mut ancestors = Vec::new();
        let mut prefix = String::new();
        let parts = self.components();
        for part in &parts[..parts.len().saturating_sub(1)] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            ancestors
                .push(Self::from_normalized(prefix.clone()).expect("ancestor of a valid path"));
        }
        ancestors
    }

    pub fn join_component(&self, name: &str) -> Result<Self, InvalidProjectFilePath> {
        Self::validate_component(name)?;
        if self.is_root() {
            Self::new(name)
        } else if self.depth() + 1 > MAX_PROJECT_FILE_DEPTH {
            Err(invalid())
        } else {
            Ok(Self {
                inner: format!("{}/{name}", self.inner),
            })
        }
    }

    pub fn join(&self, relative: &ProjectFilePath) -> Result<Self, InvalidProjectFilePath> {
        if relative.is_root() {
            return Ok(self.clone());
        }
        if self.is_root() {
            return Ok(relative.clone());
        }
        if self.depth() + relative.depth() > MAX_PROJECT_FILE_DEPTH {
            return Err(invalid());
        }
        Ok(Self {
            inner: format!("{}/{}", self.inner, relative.inner),
        })
    }

    /// The remainder of this path inside `prefix`, or `None` when this path
    /// is not `prefix` or one of its descendants. The remainder is the root
    /// when the paths are equal.
    pub fn strip_prefix(&self, prefix: &ProjectFilePath) -> Option<ProjectFilePath> {
        if prefix.is_root() {
            return Some(self.clone());
        }
        if self == prefix {
            return Some(Self::ROOT);
        }
        let rest = self
            .inner
            .strip_prefix(prefix.inner.as_str())?
            .strip_prefix('/')?;
        Some(Self::from_normalized(rest.to_owned()).expect("suffix of a valid path"))
    }

    pub fn starts_with_path(&self, prefix: &ProjectFilePath) -> bool {
        self.strip_prefix(prefix).is_some()
    }
}

impl Deref for ProjectFilePath {
    type Target = str;

    fn deref(&self) -> &str {
        &self.inner
    }
}

impl AsRef<str> for ProjectFilePath {
    fn as_ref(&self) -> &str {
        &self.inner
    }
}

impl AsRef<Path> for ProjectFilePath {
    fn as_ref(&self) -> &Path {
        Path::new(&self.inner)
    }
}

impl Borrow<str> for ProjectFilePath {
    fn borrow(&self) -> &str {
        &self.inner
    }
}

impl fmt::Display for ProjectFilePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.inner)
    }
}

impl From<ProjectFilePath> for String {
    fn from(path: ProjectFilePath) -> Self {
        path.inner
    }
}

impl From<&ProjectFilePath> for String {
    fn from(path: &ProjectFilePath) -> Self {
        path.inner.clone()
    }
}

impl FromStr for ProjectFilePath {
    type Err = InvalidProjectFilePath;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::new(value)
    }
}

impl TryFrom<&str> for ProjectFilePath {
    type Error = InvalidProjectFilePath;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<String> for ProjectFilePath {
    type Error = InvalidProjectFilePath;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(&value)
    }
}

impl PartialEq<&ProjectFilePath> for ProjectFilePath {
    fn eq(&self, other: &&ProjectFilePath) -> bool {
        self.inner == other.inner
    }
}

impl PartialEq<ProjectFilePath> for &ProjectFilePath {
    fn eq(&self, other: &ProjectFilePath) -> bool {
        self.inner == other.inner
    }
}

impl PartialEq<str> for ProjectFilePath {
    fn eq(&self, other: &str) -> bool {
        self.inner == other
    }
}

impl PartialEq<&str> for ProjectFilePath {
    fn eq(&self, other: &&str) -> bool {
        self.inner == *other
    }
}

impl PartialEq<ProjectFilePath> for str {
    fn eq(&self, other: &ProjectFilePath) -> bool {
        *self == other.inner
    }
}

impl PartialEq<ProjectFilePath> for &str {
    fn eq(&self, other: &ProjectFilePath) -> bool {
        *self == other.inner
    }
}

impl PartialEq<String> for ProjectFilePath {
    fn eq(&self, other: &String) -> bool {
        self.inner == *other
    }
}

impl PartialEq<ProjectFilePath> for String {
    fn eq(&self, other: &ProjectFilePath) -> bool {
        *self == other.inner
    }
}

impl Serialize for ProjectFilePath {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.inner)
    }
}

impl<'de> Deserialize<'de> for ProjectFilePath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::new(&value).map_err(de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid(value: &str) -> ProjectFilePath {
        ProjectFilePath::new(value).unwrap_or_else(|_| panic!("{value:?} should be valid"))
    }

    #[test]
    fn accepts_valid_nested_and_backslash_paths() {
        assert_eq!(
            valid("sections/abstract.tex").as_str(),
            "sections/abstract.tex"
        );
        assert_eq!(
            valid(r"sections\abstract.tex").as_str(),
            "sections/abstract.tex"
        );
        assert_eq!(valid("main.tex").as_str(), "main.tex");
        assert!(valid("").is_root());
        assert_eq!(
            valid("name with spaces.tex").as_str(),
            "name with spaces.tex"
        );
        assert_eq!(valid("com10.txt").as_str(), "com10.txt");
        assert_eq!(valid("auxiliary.tex").as_str(), "auxiliary.tex");
        assert_eq!(valid("concert.tex").as_str(), "concert.tex");
        assert_eq!(ProjectFilePath::validate_component("notes.tex"), Ok(()));
    }

    #[test]
    fn rejects_device_trailing_and_reserved_components() {
        for bad in [
            "CON",
            "con.tex",
            "COM1",
            "com9.txt",
            "LPT1",
            "lpt9.txt",
            "aux",
            "AUX.tex",
            "AUX .tex",
            "con .txt",
            "CON   .tex",
            "com1 .md",
            "lpt9 .tex",
            "nul  .foo.bar",
            "nul",
            "NUL.txt",
            "file.",
            "file ",
            "dir./file.tex",
            "dir /file.tex",
            ".REFRACT.json",
            ".Refract-Cache/x.tex",
            "a/.refract.json",
            ".hidden",
            ".gitignore",
        ] {
            assert!(ProjectFilePath::new(bad).is_err(), "{bad}");
        }
        for bad_component in [
            "CON",
            "con.tex",
            "con .txt",
            "AUX .tex",
            "COM1",
            "com1 .md",
            "lpt9.txt",
            "lpt9 .tex",
            "aux",
            "NUL.txt",
            "nul  .foo.bar",
            "file.",
            "file ",
            ".REFRACT.json",
            ".refract-cache",
            ".hidden",
        ] {
            assert!(
                ProjectFilePath::validate_component(bad_component).is_err(),
                "component {bad_component}"
            );
        }
    }

    #[test]
    fn rejects_traversal_absolute_control_and_forbidden_characters() {
        for bad in [
            "../outside.tex",
            r"..\outside.tex",
            "a/../b.tex",
            "a/./b.tex",
            "./a.tex",
            "/absolute.tex",
            r"C:\outside.tex",
            "a//b.tex",
            "a/",
            "main.tex:stream",
            "a<b.tex",
            "a>b.tex",
            "a\"b.tex",
            "a|b.tex",
            "a?b.tex",
            "a*b.tex",
            "a\u{1}b.tex",
            "a\u{7f}b.tex",
            "a\u{0}b.tex",
        ] {
            assert!(ProjectFilePath::new(bad).is_err(), "{bad:?}");
        }
        for bad_component in ["", ".", "..", "a/b", r"a\b", " name?", "x:"] {
            assert!(
                ProjectFilePath::validate_component(bad_component).is_err(),
                "{bad_component:?}"
            );
        }
    }

    #[test]
    fn rejects_overlong_components_and_excessive_depth() {
        let longest_ok = "a".repeat(MAX_PROJECT_COMPONENT_BYTES);
        assert_eq!(
            ProjectFilePath::new(&longest_ok).unwrap().as_str(),
            longest_ok
        );
        let too_long = "a".repeat(MAX_PROJECT_COMPONENT_BYTES + 1);
        assert!(ProjectFilePath::new(&too_long).is_err());
        assert!(ProjectFilePath::validate_component(&too_long).is_err());
        let thousand_bytes_multibyte = "é".repeat(200);
        assert!(ProjectFilePath::new(&thousand_bytes_multibyte).is_err());
        let deep_ok = vec!["a"; MAX_PROJECT_FILE_DEPTH].join("/");
        assert_eq!(valid(&deep_ok).depth(), MAX_PROJECT_FILE_DEPTH);
        let too_deep = vec!["a"; MAX_PROJECT_FILE_DEPTH + 1].join("/");
        assert!(ProjectFilePath::new(&too_deep).is_err());
    }

    #[test]
    fn decomposes_joins_and_strips_prefixes() {
        let path = valid("sections/drafts/paper.tex");
        assert_eq!(path.components(), ["sections", "drafts", "paper.tex"]);
        assert_eq!(path.name(), "paper.tex");
        assert_eq!(path.parent(), Some(valid("sections/drafts")));
        assert_eq!(path.parent_str(), "sections/drafts");
        assert_eq!(
            path.ancestors(),
            [valid("sections"), valid("sections/drafts")]
        );
        assert_eq!(valid("paper.tex").parent(), Some(ProjectFilePath::ROOT));
        assert_eq!(valid("paper.tex").parent_str(), "");
        assert_eq!(ProjectFilePath::ROOT.parent(), None);
        assert_eq!(ProjectFilePath::ROOT.name(), "");
        assert_eq!(
            valid("sections").join_component("paper.tex"),
            Ok(valid("sections/paper.tex"))
        );
        assert!(valid("sections").join_component("").is_err());
        assert!(valid("sections").join_component("..").is_err());
        assert_eq!(
            valid("sections").join(&valid("drafts/paper.tex")),
            Ok(path.clone())
        );
        assert_eq!(
            path.strip_prefix(&valid("sections")),
            Some(valid("drafts/paper.tex"))
        );
        assert_eq!(path.strip_prefix(&path), Some(ProjectFilePath::ROOT));
        assert_eq!(
            path.strip_prefix(&valid("sections/drafts/paper.tex.bak")),
            None
        );
        assert_eq!(path.strip_prefix(&valid("other")), None);
        assert!(path.starts_with_path(&valid("sections")));
        assert!(!valid("sections-old").starts_with_path(&valid("sections")));
    }

    #[test]
    fn serializes_as_a_string_and_normalizes_legacy_backslashes() {
        let path = valid(r"chapters\notes.tex");
        assert_eq!(
            serde_json::to_string(&path).unwrap(),
            "\"chapters/notes.tex\""
        );
        let legacy: ProjectFilePath = serde_json::from_str("\"chapters\\\\notes.tex\"").unwrap();
        assert_eq!(legacy, path);
        assert!(serde_json::from_str::<ProjectFilePath>("\"../evil.tex\"").is_err());
    }

    #[test]
    fn string_comparisons_and_borrowed_lookups_match_str() {
        use std::collections::{HashMap, HashSet};
        let path = valid("a/b.tex");
        assert_eq!(path, "a/b.tex");
        assert_eq!(path, String::from("a/b.tex"));
        assert_eq!("a/b.tex", path);
        let mut set = HashSet::new();
        set.insert(path.clone());
        assert!(set.contains("a/b.tex"));
        assert!(set.contains(&path));
        let mut map = HashMap::new();
        map.insert(path.clone(), 1);
        assert_eq!(map.get("a/b.tex"), Some(&1));
    }

    #[test]
    fn archive_components_allow_dotfiles_but_not_refract_or_devices() {
        assert!(ProjectFilePath::is_valid_archive_component(".gitignore"));
        assert!(ProjectFilePath::is_valid_archive_component(".DS_Store"));
        assert!(!ProjectFilePath::is_valid_archive_component(
            ".REFRACT.json"
        ));
        assert!(!ProjectFilePath::is_valid_archive_component("CON.dat"));
        assert!(!ProjectFilePath::is_valid_archive_component("file."));
        assert!(ProjectFilePath::is_refract_reserved(".ReFrAcT-settings"));
        assert!(!ProjectFilePath::is_refract_reserved(".gitignore"));
    }
}
