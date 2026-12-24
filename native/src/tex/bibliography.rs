//! A previous bibliography is a speculative input to an edit. Keep the
//! evidence in memory so a build directory cannot supply its own proof.
use super::{
    AUX_SCAN_LIMIT, LatexEngine, TexToolchain,
    build_cache::{Dependency, bibliography_inputs},
    build_file, check_preview_cancel, invalid,
    workers::verify_files,
};
use std::{
    io::{self, Read},
    path::Path,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Backend {
    Bibtex,
    Biber,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Bibliography {
    pub(super) backend: Backend,
    pub(super) inputs: InputHashes,
    bbl: blake3::Hash,
}

// A data-only edit leaves a usable request for the tool, but requires a
// fresh .bbl. Bind all resolved paths and the style to the request itself.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct InputHashes {
    control: blake3::Hash,
    data: blake3::Hash,
}

pub(super) fn database(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bib"))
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
        bibtex: Option<String>,
        cancel: &AtomicBool,
    ) -> Option<(InputHashes, String)> {
        let inputs = bibliography_inputs(
            dir,
            output,
            &toolchain.executable(engine.name()),
            self == Self::Biber,
            bibtex,
            cancel,
        )
        .ok()?;
        let mut hash = blake3::Hasher::new();
        let mut data = blake3::Hasher::new();
        hash.update(&(inputs.request.len() as u64).to_le_bytes());
        hash.update(inputs.request.as_bytes());
        let tool = match self {
            Self::Biber => "biber",
            Self::Bibtex => "bibtex",
        };
        let executable = Dependency::tool(&toolchain.executable(tool), cancel).ok()?;
        serde_json::to_writer(&mut hash, &executable).ok()?;
        // Bound the extra reads regardless of how many data sources the
        // document requests. Any uncertainty just runs the usual tool.
        let budget = AtomicU64::new(32 * 1024 * 1024);
        let paths: Vec<_> = inputs.files.into_iter().collect();
        let values = verify_files(&paths, |path| {
            check_preview_cancel(cancel)?;
            let resolved = path.canonicalize()?;
            let value = digest(&resolved, &budget)?;
            Ok((resolved, value))
        })
        .ok()?;
        // Preserve the request's sorted path order even when different
        // workers finish the files out of order.
        for (resolved, value) in values {
            serde_json::to_writer(&mut hash, &resolved).ok()?;
            if database(&resolved) {
                data.update(value.as_bytes());
            } else {
                hash.update(value.as_bytes());
            }
        }
        Some((
            InputHashes {
                control: hash.finalize(),
                data: data.finalize(),
            },
            inputs.request,
        ))
    }
}

impl Bibliography {
    pub(super) fn biber_output_changed(self, updated: Self) -> bool {
        self.backend == Backend::Biber && self.bbl != updated.bbl
    }

    pub(super) fn capture(output: &Path, backend: Backend, inputs: InputHashes) -> Option<Self> {
        let bbl = digest(
            &output.join("main.bbl"),
            &AtomicU64::new(AUX_SCAN_LIMIT as u64),
        )
        .ok()?;
        Some(Self {
            backend,
            inputs,
            bbl,
        })
    }

    pub(super) fn validated_inputs(
        self,
        dir: &Path,
        output: &Path,
        toolchain: &TexToolchain,
        engine: LatexEngine,
        bibtex: Option<String>,
        cancel: &AtomicBool,
    ) -> Option<(InputHashes, String)> {
        let (inputs, request) = self
            .backend
            .inputs(dir, output, toolchain, engine, bibtex, cancel)?;
        if inputs.control != self.inputs.control
            || Self::capture(output, self.backend, inputs)?.bbl != self.bbl
        {
            return None;
        }
        Some((inputs, request))
    }

    // Read only on a failed speculative build, before the clean retry
    // discards the bibliography. The failed pass could have replaced it.
    pub(super) fn verified_output(self, output: &Path) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        build_file(&output.join("main.bbl"))
            .ok()?
            .take(AUX_SCAN_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() <= AUX_SCAN_LIMIT && blake3::hash(&bytes) == self.bbl).then_some(bytes)
    }

    pub(super) fn matches(
        self,
        dir: &Path,
        output: &Path,
        toolchain: &TexToolchain,
        engine: LatexEngine,
        bibtex: Option<String>,
        cancel: &AtomicBool,
    ) -> bool {
        self.validated_inputs(dir, output, toolchain, engine, bibtex, cancel)
            .is_some_and(|(inputs, _)| inputs == self.inputs)
    }
}

fn digest(path: &Path, budget: &AtomicU64) -> io::Result<blake3::Hash> {
    let file = build_file(path)?;
    let size = file.metadata()?.len();
    budget
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
            left.checked_sub(size)
        })
        .map_err(|_| invalid("Too much bibliography data to verify"))?;
    let mut hash = blake3::Hasher::new();
    if io::copy(&mut file.take(size + 1), &mut hash)? != size {
        return Err(invalid("A bibliography input changed during verification"));
    }
    Ok(hash.finalize())
}
