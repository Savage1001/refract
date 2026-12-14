//! A previous bibliography is a speculative input to an edit. Keep the
//! evidence in memory so a build directory cannot supply its own proof.
use super::{
    AUX_SCAN_LIMIT, LatexEngine, TexToolchain,
    build_cache::{Dependency, bibliography_inputs},
    build_file,
};
use std::{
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
        let inputs = bibliography_inputs(
            dir,
            output,
            &toolchain.executable(engine.name()),
            self == Self::Biber,
        )
        .ok()?;
        let mut hash = blake3::Hasher::new();
        hash.update(inputs.request.as_bytes());
        let tool = match self {
            Self::Biber => "biber",
            Self::Bibtex => "bibtex",
        };
        let executable = Dependency::tool(&toolchain.executable(tool), cancel).ok()?;
        serde_json::to_writer(&mut hash, &executable).ok()?;
        // Bound the extra reads regardless of how many data sources the
        // document requests. Any uncertainty just runs the usual tool.
        let mut budget = 32 * 1024 * 1024;
        for path in inputs.files {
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
