//! A previous bibliography is a speculative input to an edit. Keep the
//! evidence in memory so a build directory cannot supply its own proof.
use super::{
    AUX_SCAN_LIMIT, LatexEngine, TexToolchain,
    build_cache::{bibliography_dependencies, read_bounded_text},
    build_file,
};
use crate::file_hash::file_stamp;
use std::{
    collections::BTreeSet,
    io::Read,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Backend {
    Bibtex,
    Biber,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Bibliography {
    pub(super) backend: Backend,
    inputs: blake3::Hash,
    bbl: blake3::Hash,
}

impl Backend {
    // Capture the request *before* running the tool. Subsequent LaTeX
    // passes can rewrite the control file with a different citation set.
    pub(super) fn inputs(
        self,
        dir: &Path,
        output: &Path,
        toolchain: &TexToolchain,
        engine: LatexEngine,
        cancel: &AtomicBool,
    ) -> Option<blake3::Hash> {
        let mut hash = blake3::Hasher::new();
        let tool = match self {
            Self::Biber => {
                let bcf =
                    read_bounded_text(&output.join("main.bcf"), AUX_SCAN_LIMIT as u64).ok()?;
                hash.update(bcf.as_bytes());
                "biber"
            }
            Self::Bibtex => {
                let aux =
                    read_bounded_text(&output.join("main.aux"), AUX_SCAN_LIMIT as u64).ok()?;
                // BibTeX consumes these records in order. LaTeX adds
                // \bibcite and page labels after reading the new .bbl.
                // bibliography_dependencies rejects included aux files.
                for line in aux.lines().filter(|line| {
                    [r"\citation", r"\bibdata", r"\bibstyle"]
                        .iter()
                        .any(|command| line.trim_start().starts_with(command))
                }) {
                    hash.update(line.as_bytes()).update(b"\n");
                }
                "bibtex"
            }
        };
        let executable = toolchain.executable(tool).canonicalize().ok()?;
        let stamp = file_stamp(&build_file(&executable).ok()?).ok()?;
        serde_json::to_writer(&mut hash, &(executable, stamp)).ok()?;

        let mut paths = BTreeSet::new();
        bibliography_dependencies(
            dir,
            output,
            &toolchain.executable(engine.name()),
            self == Self::Biber,
            &mut paths,
        )
        .ok()?;
        // Bound the extra reads regardless of how many data sources the
        // document requests. Any uncertainty just runs the usual tool.
        let mut budget = 32 * 1024 * 1024;
        for path in paths {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let resolved = path.canonicalize().ok()?;
            serde_json::to_writer(&mut hash, &resolved).ok()?;
            hash.update(digest(&resolved, &mut budget)?.as_bytes());
        }
        Some(hash.finalize())
    }
}

impl Bibliography {
    pub(super) fn capture(output: &Path, backend: Backend, inputs: blake3::Hash) -> Option<Self> {
        let bbl = digest(&output.join("main.bbl"), &mut (AUX_SCAN_LIMIT as u64))?;
        Some(Self {
            backend,
            inputs,
            bbl,
        })
    }

    pub(super) fn matches(
        self,
        dir: &Path,
        output: &Path,
        toolchain: &TexToolchain,
        engine: LatexEngine,
        cancel: &AtomicBool,
    ) -> bool {
        self.backend
            .inputs(dir, output, toolchain, engine, cancel)
            .and_then(|inputs| Self::capture(output, self.backend, inputs))
            == Some(self)
    }
}

fn digest(path: &Path, budget: &mut u64) -> Option<blake3::Hash> {
    let file = build_file(path).ok()?;
    let size = file.metadata().ok()?.len();
    *budget = budget.checked_sub(size)?;
    let mut hash = blake3::Hasher::new();
    let count = std::io::copy(&mut file.take(size + 1), &mut hash).ok()?;
    (count == size).then(|| hash.finalize())
}
