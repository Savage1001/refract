use super::synctex::SourcePosition;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiagnosticLevel {
    Error,
    Warning,
}

/// File extensions that make a diagnostic prefix read as a TeX source path.
const TEX_EXTENSIONS: &[&str] = &[
    "aux", "bbl", "bib", "cls", "dtx", "ins", "ltx", "sty", "tex", "toc",
];

pub fn diagnostic_source(line: &str) -> Option<SourcePosition> {
    let prefixed = line.starts_with("./") || line.starts_with(".\\");
    let local = line
        .strip_prefix("./")
        .or_else(|| line.strip_prefix(".\\"))
        .unwrap_or(line);
    let mut parts = local.splitn(3, ':');
    let raw_file = parts.next()?.trim();
    let number = parts.next()?.trim().parse().ok()?;
    if number == 0 || parts.next()?.trim().is_empty() {
        return None;
    }
    if !plausible_source_file(raw_file, prefixed) {
        return None;
    }
    let path = crate::ProjectFilePath::new(raw_file).ok()?;
    if path.is_root() {
        return None;
    }
    Some(SourcePosition {
        file: path.to_string(),
        line: number,
    })
}

/// A diagnostic prefix is a project-relative path, never prose. Whitespace is
/// only plausible in a path the log marked with `./` or one ending in a known
/// TeX extension, so `Package foo:12:` does not become a source link.
fn plausible_source_file(raw: &str, prefixed: bool) -> bool {
    if raw.is_empty() {
        return false;
    }
    !(raw.chars().any(char::is_whitespace) && !prefixed && !has_tex_extension(raw))
}

fn has_tex_extension(raw: &str) -> bool {
    let file = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    file.rsplit_once('.').is_some_and(|(_, extension)| {
        TEX_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
    })
}

pub fn diagnostic_level(line: &str) -> Option<DiagnosticLevel> {
    let lower = line.to_ascii_lowercase();
    if line.starts_with('!') {
        return Some(DiagnosticLevel::Error);
    }
    if is_warning_line(&lower) {
        return Some(DiagnosticLevel::Warning);
    }
    if is_error_line(&lower) || diagnostic_source(line).is_some() {
        return Some(DiagnosticLevel::Error);
    }
    None
}

/// Explicit TeX/LaTeX/BibTeX/Biber warnings. These win over the generic
/// `file:line:` source rule and over the word "error" inside their text.
fn is_warning_line(lower: &str) -> bool {
    lower.contains("overfull \\hbox")
        || lower.contains("underfull \\hbox")
        || lower.contains("warn -")
        || lower.contains("warning--")
        || lower.match_indices("warning:").any(|(index, _)| {
            lower[index + "warning:".len()..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace)
        })
}

/// Actual diagnostic prefixes, not every occurrence of the word "error".
fn is_error_line(lower: &str) -> bool {
    let line = lower.trim_start();
    if line.starts_with('!')
        || line.starts_with("error:")
        || line.starts_with("error - ")
        || line.starts_with("fatal error")
        || line.starts_with("latex error:")
        || line.starts_with("emergency stop")
    {
        return true;
    }
    if (line.starts_with("package ") || line.starts_with("class "))
        && let Some((label, _)) = line.split_once(':')
        && label.trim_end().ends_with(" error")
    {
        return true;
    }
    lower.split(':').skip(1).any(|segment| {
        let segment = segment.trim_start();
        segment == "error" || segment.starts_with("error:") || segment.starts_with("error - ")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_tex_errors_and_warnings_and_limits_source_links_to_project_paths() {
        let line = ".\\chapters\\résumé.tex:24: Undefined control sequence.";
        assert_eq!(diagnostic_level(line), Some(DiagnosticLevel::Error));
        assert_eq!(
            diagnostic_source(line),
            Some(SourcePosition {
                file: "chapters/résumé.tex".into(),
                line: 24
            })
        );
        assert!(diagnostic_source("./../outside.tex:12: Invalid input").is_none());
        assert!(diagnostic_source("./sections/.internal.tex:1: Error").is_none());
        assert_eq!(
            diagnostic_level("! LaTeX Error: File not found."),
            Some(DiagnosticLevel::Error)
        );
        assert_eq!(
            diagnostic_level("driver: error"),
            Some(DiagnosticLevel::Error)
        );
        assert_eq!(
            diagnostic_level("Package foo Warning: Re-run."),
            Some(DiagnosticLevel::Warning)
        );
        assert_eq!(diagnostic_level("Output written on main.pdf."), None);
    }

    #[test]
    fn classifies_warnings_before_file_line_errors() {
        let line = "./main.tex:12: Package hyperref Warning: Token not allowed";
        assert_eq!(diagnostic_level(line), Some(DiagnosticLevel::Warning));
        assert_eq!(
            diagnostic_source(line),
            Some(SourcePosition {
                file: "main.tex".into(),
                line: 12
            })
        );
        assert_eq!(
            diagnostic_level("./main.tex:12: LaTeX Warning: Reference undefined."),
            Some(DiagnosticLevel::Warning)
        );
        assert_eq!(
            diagnostic_level("LaTeX Warning: Label 'sec:error' multiply defined."),
            Some(DiagnosticLevel::Warning)
        );
        assert_eq!(
            diagnostic_level("Package foo Warning: error recovery active"),
            Some(DiagnosticLevel::Warning)
        );
        assert_eq!(
            diagnostic_level(r"Overfull \hbox (12.0pt too wide) in paragraph at lines 3--4"),
            Some(DiagnosticLevel::Warning)
        );
        assert_eq!(
            diagnostic_level("WARN - Biber could not find an entry."),
            Some(DiagnosticLevel::Warning)
        );
    }

    #[test]
    fn parses_bare_relative_sources_and_rejects_non_paths() {
        let line = "chapters/intro.tex:42: Undefined control sequence.";
        assert_eq!(diagnostic_level(line), Some(DiagnosticLevel::Error));
        assert_eq!(
            diagnostic_source(line),
            Some(SourcePosition {
                file: "chapters/intro.tex".into(),
                line: 42
            })
        );
        assert_eq!(
            diagnostic_source("main.tex:7: Missing $ inserted."),
            Some(SourcePosition {
                file: "main.tex".into(),
                line: 7
            })
        );
        assert!(diagnostic_source(r"C:\temp\main.tex:10: Error").is_none());
        assert!(diagnostic_source("./../outside.tex:12: Error").is_none());
        assert!(diagnostic_source("Package foo:12: Re-run.").is_none());
    }
}
