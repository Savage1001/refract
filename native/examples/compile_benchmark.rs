//! Time the same compile and PDF snapshot that the editor requests.
//! Each sample starts with a new temporary project. File edits and project
//! creation are outside the timer. See native/README.md for the command.
use refract_native::{
    Project, ProjectSetting, create_project,
    tex::{LatexEngine, TexToolchain, compile_project_with_preview},
    update_project_setting,
};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

fn image_extension(path: &Path) -> Option<&str> {
    path.extension()?.to_str().filter(|ext| {
        ["jpg", "jpeg", "png"]
            .iter()
            .any(|kind| ext.eq_ignore_ascii_case(kind))
    })
}

struct Workload {
    book: bool,
    prose: bool,
    edit: &'static str,
    databases: usize,
}

const PARAGRAPH: &str = "The measurements for a single observation were recorded on paper. \
    Measurements and standard errors were computed after completing all observations \
    at this site. The report below includes the range and average over all observations. ";

fn sample_entry(publisher: &str) -> String {
    format!(
        "@book{{sample,author={{A. Writer}},title={{Sample}},year={{2025}},publisher={{{publisher}}}}}\n"
    )
}

fn paper(
    dir: &Path,
    case: &str,
    parts: usize,
    figures: &[PathBuf],
    workload: &Workload,
) -> io::Result<()> {
    fs::create_dir(dir.join("sections"))?;
    let class = if workload.book { "book" } else { "article" };
    let bibliography = matches!(case, "bibtex" | "biber");
    let mut source =
        format!("\\documentclass{{{class}}}\n\\usepackage{{amsmath,amssymb,graphicx}}\n");
    if case == "biber" {
        source.push_str("\\usepackage[backend=biber]{biblatex}\n\\addbibresource{refs.bib}\n");
    }
    let mut databases = String::from("refs");
    for volume in 2..=workload.databases {
        // Bare database names exercise the same recursive search as
        // references stored alongside each chapter in a large project.
        let name = format!("volume{volume}");
        let folder = dir.join(&name);
        fs::create_dir(&folder)?;
        fs::write(
            folder.join(format!("{name}.bib")),
            format!(
                "@book{{{name},author={{A. Writer}},title={{Volume{volume}}},year={{2026}},publisher={{Press}}}}\n"
            ),
        )?;
        if case == "biber" {
            source.push_str(&format!("\\addbibresource{{{name}.bib}}\n"));
        } else {
            databases.push_str(&format!(",{name}"));
        }
    }
    if case != "article" {
        source.push_str("\\usepackage{hyperref}\n");
    }
    source.push_str("\\begin{document}\n\\input{sections/intro}\n");
    if case == "article" && workload.prose {
        // Keep these paragraphs in the root, with no references or contents list.
        let group = format!(
            "\\par\\[ \\sum_{{i=1}}^n i^2 \\]\n{}\n",
            PARAGRAPH.repeat(8)
        );
        for _ in 0..parts {
            source.push_str(&group);
        }
    } else if case != "article" {
        source.push_str(&format!(
            "See Section~\\ref{{part:{parts}}}.\n\\tableofcontents\n"
        ));
        for part in 1..=parts {
            let heading = if workload.book {
                r"\chapter"
            } else {
                r"\clearpage\section"
            };
            let mut text = format!(
                "{heading}{{Results {part}}}\\label{{part:{part}}}\n\
                 \\[ S_{{{part}}} = \\sum_{{i=1}}^{{{part}}} i^2 \\]\n"
            );
            if let Some(image) = figures.get(part - 1) {
                let name = format!("figure{part}.{}", image_extension(image).unwrap());
                fs::copy(image, dir.join(&name))?;
                text.push_str(&format!(
                    "\\includegraphics[width=\\linewidth,height=0.5\\textheight,keepaspectratio]{{{name}}}\n"
                ));
            }
            if workload.prose {
                text.push_str(&PARAGRAPH.repeat(if part <= figures.len() { 2 } else { 8 }));
                text.push('\n');
            }
            if workload.book {
                if part == 1 && bibliography {
                    text.push_str("See~\\cite{sample}.\n");
                }
                fs::write(dir.join(format!("part{part}.tex")), text)?;
                source.push_str(&format!("\\include{{part{part}}}\n"));
            } else {
                fs::write(dir.join(format!("sections/part{part}.tex")), text)?;
                source.push_str(&format!("\\input{{sections/part{part}}}\n"));
            }
        }
    }
    if bibliography {
        let mut database = sample_entry("Press");
        if workload.edit == "citation" {
            database.push_str("@book{second,author={B. Writer},title={Second},year={2026},publisher={Press}}\n\
                               @book{third,author={C. Writer},title={Three},year={2024},publisher={Press}}\n");
        }
        fs::write(dir.join("refs.bib"), database)?;
        if !workload.book {
            source.push_str("See~\\cite{sample}.\n");
        }
        for volume in 2..=workload.databases {
            source.push_str(&format!("\\nocite{{volume{volume}}}\n"));
        }
        if case == "bibtex" {
            source.push_str(&format!(
                "\\bibliographystyle{{plain}}\\bibliography{{{databases}}}\n"
            ));
        } else {
            source.push_str("\\printbibliography\n");
        }
    }
    // Keep the marker near the end of each pass, inside the bounded log.
    source.push_str("\\typeout{\\revision}\n\\end{document}\n");
    fs::write(dir.join("main.tex"), source)
}

// Model typing again while the preceding autosave is being typeset. Wait
// for actual page or chapter output so this exercises a partially written
// build on both fast and slow machines. Exclude it from the edit timer.
fn interrupt_edit(
    projects: &Path,
    project: &Project,
    toolchain: &TexToolchain,
    book: bool,
) -> io::Result<()> {
    let dir = projects.join(&project.id);
    let mut intro = String::from("\\def\\revision{Typing more}\n\\revision.");
    if book {
        // Wait until TeX has replaced a real chapter's labels, even if the
        // contents list alone fills the first few pages of the book.
        intro.push_str(r"\renewcommand{\thechapter}{Draft\arabic{chapter}}");
    }
    fs::write(dir.join("sections/intro.tex"), intro)?;
    let chapter = dir.join(".refract-build/part1.aux");
    let maps = ["main.synctex(busy)", "main.synctex.gz(busy)"]
        .map(|name| dir.join(".refract-build").join(name));
    let cancel = AtomicBool::new(false);
    let (result, _) = thread::scope(|scope| {
        let (done, finished) = mpsc::channel::<()>();
        let flag = &cancel;
        let interrupt = scope.spawn(move || {
            while let Err(RecvTimeoutError::Timeout) =
                finished.recv_timeout(Duration::from_millis(2))
            {
                let started = if book {
                    fs::read_to_string(&chapter).is_ok_and(|text| text.contains("Draft1"))
                } else {
                    maps.iter()
                        .any(|path| path.metadata().is_ok_and(|m| m.len() > 0))
                };
                if started {
                    let requested = Instant::now();
                    flag.store(true, Ordering::Relaxed);
                    return Some(requested);
                }
            }
            None
        });
        let build = compile_project_with_preview(projects, project, toolchain, &cancel, false);
        drop(done);
        if let Some(requested) = interrupt.join().unwrap() {
            eprintln!(
                "Cancellation took {:.2} ms",
                requested.elapsed().as_secs_f64() * 1000.
            );
        }
        build
    })?;
    if !result.cancelled || result.pdf.is_some() {
        return Err(io::Error::other(
            "Build finished without an interruption. Try more sections or --prose.",
        ));
    }
    Ok(())
}

// Include two consecutive typos to expose any extra work on repeated errors.
// Report those waits separately from the successful correction in the CSV.
fn invalid_edits(projects: &Path, project: &Project, toolchain: &TexToolchain) -> io::Result<()> {
    let intro = projects.join(&project.id).join("sections/intro.tex");
    for (attempt, typo) in [r"\refractTyp", r"\refractTypo"].into_iter().enumerate() {
        fs::write(&intro, typo)?;
        let start = Instant::now();
        let (result, preview) = compile_project_with_preview(
            projects,
            project,
            toolchain,
            &AtomicBool::new(false),
            false,
        )?;
        let elapsed = start.elapsed().as_secs_f64() * 1000.;
        if result.exit_code.is_none_or(|code| code == 0)
            || !result.log.contains("Undefined control sequence")
            || result.pdf.is_some()
            || preview.is_some()
        {
            return Err(io::Error::other("Expected a failed edit without a preview"));
        }
        eprintln!("Invalid edit {} took {elapsed:.2} ms", attempt + 1);
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1).peekable();
    let mut workload = Workload {
        book: false,
        prose: false,
        edit: "text",
        databases: 1,
    };
    while let Some(flag) = args.next_if(|arg| arg.starts_with("--")) {
        match flag.as_str() {
            "--book" => workload.book = true,
            "--prose" => workload.prose = true,
            "--edit=heading" => workload.edit = "heading",
            "--edit=citation" => workload.edit = "citation",
            "--edit=database" => workload.edit = "database",
            "--edit=interrupted" => workload.edit = "interrupted",
            "--edit=corrected" => workload.edit = "corrected",
            _ if flag.starts_with("--databases=") => {
                workload.databases = flag["--databases=".len()..].parse()?;
                if workload.databases == 0 {
                    return Err("expected a positive database count".into());
                }
            }
            _ => return Err(format!("unknown benchmark option {flag}").into()),
        }
    }
    let samples = args.next().unwrap_or_else(|| "3".into()).parse::<usize>()?;
    let engine = match args.next().as_deref().unwrap_or("pdflatex") {
        "pdflatex" => LatexEngine::PdfLatex,
        "xelatex" => LatexEngine::XeLatex,
        "lualatex" => LatexEngine::LuaLatex,
        _ => return Err("expected pdflatex, xelatex or lualatex".into()),
    };
    let cases = ["article", "references", "bibtex", "biber"];
    let case_filter = args.next();
    let multi_section = workload.book || workload.edit != "text";
    if multi_section && case_filter.as_deref() == Some("article") {
        return Err("use a multi-section case for this workload".into());
    }
    if (workload.databases > 1 || matches!(workload.edit, "citation" | "database"))
        && !matches!(case_filter.as_deref(), Some("bibtex" | "biber"))
    {
        return Err("bibliography options require the bibtex or biber case".into());
    }
    let parts = args
        .next()
        .unwrap_or_else(|| "12".into())
        .parse::<usize>()?;
    let mut figures = Vec::new();
    if let Some(folder) = args.next() {
        for entry in fs::read_dir(folder)? {
            let path = entry?.path();
            if image_extension(&path).is_some() && path.is_file() {
                figures.push(path);
            }
        }
        figures.sort_unstable();
        if figures.is_empty() || figures.len() > parts || case_filter.as_deref() == Some("article")
        {
            return Err("use a multi-section case with at least as many sections as images".into());
        }
    }
    if samples == 0
        || parts == 0
        || case_filter
            .as_ref()
            .is_some_and(|s| !cases.contains(&s.as_str()))
    {
        return Err("use positive counts and article, references, bibtex or biber".into());
    }
    if args.next().is_some() {
        return Err("expected [samples] [engine] [case] [sections] [image directory]".into());
    }
    let toolchain = TexToolchain::discover()?;
    let cancel = AtomicBool::new(false);
    println!(
        "engine,case,book,prose,edit,sections,figures,sample,request,ms,cached,passes,pdf_bytes,databases"
    );
    for sample in 1..=samples {
        for case in cases {
            if case_filter.as_ref().is_some_and(|filter| filter != case)
                || (case == "article" && (multi_section || !figures.is_empty()))
            {
                continue;
            }
            let temp = tempfile::tempdir()?;
            let projects = temp.path();
            let project = create_project(projects, "Benchmark")?;
            let project =
                update_project_setting(projects, &project, ProjectSetting::Engine(engine))?;
            let dir = projects.join(&project.id);
            paper(&dir, case, parts, &figures, &workload)?;
            let mut previous = None;
            for (request, revision, force) in [
                ("first", "One", false),
                ("edit", "Two", false),
                ("compile", "Three", true),
                ("unchanged", "Three", false),
            ] {
                if matches!(request, "edit" | "compile") {
                    match workload.edit {
                        "interrupted" => {
                            interrupt_edit(projects, &project, &toolchain, workload.book)?
                        }
                        "corrected" => invalid_edits(projects, &project, &toolchain)?,
                        _ => {}
                    }
                }
                let database_edit = workload.edit == "database" && request != "first";
                let marker = if database_edit {
                    "Revision One".to_owned()
                } else {
                    format!("Revision {revision}")
                };
                let publisher = format!("Press{revision}");
                if database_edit && request != "unchanged" {
                    fs::write(dir.join("refs.bib"), sample_entry(&publisher))?;
                } else if request != "unchanged" {
                    let addition = match (workload.edit, revision) {
                        ("heading", _) => format!("\\section{{{marker}}}\\label{{updated}}"),
                        ("citation", "Two") => r"\cite{second}".into(),
                        ("citation", "Three") => r"\cite{second,third}".into(),
                        _ => String::new(),
                    };
                    fs::write(
                        dir.join("sections/intro.tex"),
                        format!("\\def\\revision{{{marker}}}\n\\revision.\n{addition}"),
                    )?;
                }
                let start = Instant::now();
                let (result, preview) =
                    compile_project_with_preview(projects, &project, &toolchain, &cancel, force)?;
                let elapsed = start.elapsed().as_secs_f64() * 1000.;
                assert_eq!(result.exit_code, Some(0), "{}", result.log);
                assert!(result.log.contains(&marker), "{}", result.log);
                if database_edit {
                    let output = dir.join(".refract-build/main.bbl");
                    assert!(fs::read_to_string(output)?.contains(&publisher));
                }
                if workload.databases > 1 {
                    let bbl = fs::read_to_string(dir.join(".refract-build/main.bbl"))?;
                    for volume in 2..=workload.databases {
                        assert!(bbl.contains(&format!("{{volume{volume}}}")));
                    }
                }
                assert!(!result.cached || request == "unchanged");
                let preview = preview.ok_or("missing preview")??;
                if let Some(old) = &previous
                    && (request != "unchanged" || result.cached)
                {
                    assert_eq!(preview.same_content(old), result.cached);
                }
                previous = Some(preview);
                let passes = if result.cached {
                    0
                } else {
                    result.log.matches(&marker).count()
                };
                let bytes = fs::metadata(result.pdf.ok_or("missing PDF")?)?.len();
                let sections = if case == "article" && !workload.prose {
                    0
                } else {
                    parts
                };
                println!(
                    "{},{case},{},{},{},{sections},{},{sample},{request},{elapsed:.2},{},{passes},{bytes},{}",
                    engine.name(),
                    workload.book,
                    workload.prose,
                    workload.edit,
                    figures.len(),
                    result.cached,
                    if matches!(case, "bibtex" | "biber") {
                        workload.databases
                    } else {
                        0
                    }
                );
            }
        }
    }
    Ok(())
}
