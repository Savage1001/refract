//! Time the same compile and PDF snapshot that the editor requests.
//! Each sample starts with a new temporary project. File edits and project
//! creation are outside the timer. See native/README.md for the command.
use refract_native::{
    ProjectSetting, create_project,
    tex::{LatexEngine, TexToolchain, compile_project_with_preview},
    update_project_setting,
};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::Instant,
};

fn image_extension(path: &Path) -> Option<&str> {
    path.extension()?.to_str().filter(|ext| {
        ["jpg", "jpeg", "png"]
            .iter()
            .any(|kind| ext.eq_ignore_ascii_case(kind))
    })
}

fn paper(dir: &Path, case: &str, parts: usize, figures: &[PathBuf]) -> io::Result<()> {
    fs::create_dir(dir.join("sections"))?;
    let mut source =
        String::from("\\documentclass{article}\n\\usepackage{amsmath,amssymb,graphicx}\n");
    if case == "biber" {
        source.push_str("\\usepackage[backend=biber]{biblatex}\n\\addbibresource{refs.bib}\n");
    }
    if case != "article" {
        source.push_str("\\usepackage{hyperref}\n");
    }
    source.push_str("\\begin{document}\n\\input{sections/intro}\n");
    if case != "article" {
        source.push_str(&format!(
            "See Section~\\ref{{part:{parts}}}.\n\\tableofcontents\n"
        ));
        for part in 1..=parts {
            let mut text = format!(
                "\\clearpage\\section{{Results {part}}}\\label{{part:{part}}}\n\
                 \\[ S_{{{part}}} = \\sum_{{i=1}}^{{{part}}} i^2 \\]\n"
            );
            if let Some(image) = figures.get(part - 1) {
                let name = format!("figure{part}.{}", image_extension(image).unwrap());
                fs::copy(image, dir.join(&name))?;
                text.push_str(&format!(
                    "\\includegraphics[width=\\linewidth,height=0.5\\textheight,keepaspectratio]{{{name}}}\n"
                ));
            }
            fs::write(dir.join(format!("sections/part{part}.tex")), text)?;
            source.push_str(&format!("\\input{{sections/part{part}}}\n"));
        }
    }
    if matches!(case, "bibtex" | "biber") {
        fs::write(
            dir.join("refs.bib"),
            "@book{sample,author={A. Writer},title={Sample},year={2025},publisher={Press}}\n",
        )?;
        source.push_str("See~\\cite{sample}.\n");
        source.push_str(if case == "bibtex" {
            "\\bibliographystyle{plain}\\bibliography{refs}\n"
        } else {
            "\\printbibliography\n"
        });
    }
    // Keep the marker near the end of each pass, inside the bounded log.
    source.push_str("\\typeout{\\revision}\n\\end{document}\n");
    fs::write(dir.join("main.tex"), source)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let samples = args.next().unwrap_or_else(|| "3".into()).parse::<usize>()?;
    let engine = match args.next().as_deref().unwrap_or("pdflatex") {
        "pdflatex" => LatexEngine::PdfLatex,
        "xelatex" => LatexEngine::XeLatex,
        "lualatex" => LatexEngine::LuaLatex,
        _ => return Err("expected pdflatex, xelatex or lualatex".into()),
    };
    let cases = ["article", "references", "bibtex", "biber"];
    let case_filter = args.next();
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
    println!("engine,case,sections,figures,sample,request,ms,cached,passes,pdf_bytes");
    for sample in 1..=samples {
        for case in cases {
            if case_filter.as_ref().is_some_and(|filter| filter != case) {
                continue;
            }
            let temp = tempfile::tempdir()?;
            let projects = temp.path();
            let project = create_project(projects, "Benchmark")?;
            let project =
                update_project_setting(projects, &project, ProjectSetting::Engine(engine))?;
            let dir = projects.join(&project.id);
            paper(&dir, case, parts, &figures)?;
            let mut previous = None;
            for (request, revision, force) in [
                ("first", "One", false),
                ("edit", "Two", false),
                ("compile", "Three", true),
                ("unchanged", "Three", false),
            ] {
                let marker = format!("Revision {revision}");
                if request != "unchanged" {
                    fs::write(
                        dir.join("sections/intro.tex"),
                        format!("\\def\\revision{{{marker}}}\n\\revision.\n"),
                    )?;
                }
                let start = Instant::now();
                let (result, preview) =
                    compile_project_with_preview(projects, &project, &toolchain, &cancel, force)?;
                let elapsed = start.elapsed().as_secs_f64() * 1000.;
                assert_eq!(result.exit_code, Some(0), "{}", result.log);
                assert!(result.log.contains(&marker), "{}", result.log);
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
                let sections = if case == "article" { 0 } else { parts };
                println!(
                    "{},{case},{sections},{},{sample},{request},{elapsed:.2},{},{passes},{bytes}",
                    engine.name(),
                    figures.len(),
                    result.cached
                );
            }
        }
    }
    Ok(())
}
