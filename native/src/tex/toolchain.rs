use std::{
    env,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    sync::Mutex,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LatexEngine {
    PdfLatex,
    XeLatex,
    LuaLatex,
    BloodTex,
}

impl LatexEngine {
    pub fn name(self) -> &'static str {
        match self {
            Self::PdfLatex => "pdflatex",
            Self::XeLatex => "xelatex",
            Self::LuaLatex => "lualatex",
            Self::BloodTex => "bloodtex",
        }
    }

    pub(super) fn parse(engine: &str) -> io::Result<Self> {
        match engine {
            "" | "pdflatex" => Ok(Self::PdfLatex),
            "xelatex" => Ok(Self::XeLatex),
            "lualatex" => Ok(Self::LuaLatex),
            "bloodtex" => Ok(Self::BloodTex),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Unsupported LaTeX engine in project settings",
            )),
        }
    }
}

#[derive(Clone)]
pub struct TexToolchain {
    bin: PathBuf,
    managed_bloodtex: Option<std::sync::Arc<crate::updates::bloodtex::VerifiedBloodTex>>,
    #[cfg(target_os = "linux")]
    system_biber: Option<PathBuf>,
    /// Linux discovery via `PATH` found a system bin (`/usr/bin` or
    /// `/usr/sbin`), making the `vendor_perl` Biber fallback eligible.
    /// Explicit `from_bin` toolchains are never eligible.
    #[cfg(target_os = "linux")]
    system_toolchain: bool,
}

/// The environment discovery reads, snapshotted so a later change is
/// detected without probing the filesystem again: an explicit
/// `REFRACT_TEX_BIN` always wins, and the platform probe then reads
/// `LOCALAPPDATA` on Windows or `PATH` on Linux.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct DiscoveryKey {
    explicit_bin: Option<OsString>,
    platform_env: Option<OsString>,
}

impl DiscoveryKey {
    fn current() -> Self {
        #[cfg(windows)]
        let platform_env = env::var_os("LOCALAPPDATA");
        #[cfg(target_os = "linux")]
        let platform_env = env::var_os("PATH");
        #[cfg(not(any(windows, target_os = "linux")))]
        let platform_env = None;
        Self {
            explicit_bin: env::var_os("REFRACT_TEX_BIN").filter(|path| !path.is_empty()),
            platform_env,
        }
    }
}

struct CachedToolchain {
    key: DiscoveryKey,
    toolchain: TexToolchain,
}

impl CachedToolchain {
    /// A cached toolchain stays valid only while discovery would still
    /// key off the same environment and the installation still passes
    /// the completeness checks discovery applied (for example while an
    /// installer swaps the managed TeX tree). A valid hit re-checks
    /// only the remembered bin instead of re-running the whole
    /// platform probe (the `PATH` scan on Linux, for instance).
    fn is_valid(&self, key: &DiscoveryKey) -> bool {
        &self.key == key && self.toolchain.is_usable()
    }
}

static TOOLCHAIN_CACHE: Mutex<Option<CachedToolchain>> = Mutex::new(None);

/// Return the cached toolchain when it is still valid for `key`;
/// otherwise clear it before reprobing, so a failed reprobe (for
/// example mid-installer-swap, when the engine is temporarily absent)
/// leaves the cache empty instead of resurrecting the stale entry as
/// soon as its engine file reappears alongside an incomplete install.
fn refresh_discovered(
    cache: &mut Option<CachedToolchain>,
    key: &DiscoveryKey,
    probe: impl FnOnce() -> io::Result<TexToolchain>,
) -> io::Result<TexToolchain> {
    if let Some(cached) = cache.as_ref().filter(|cached| cached.is_valid(key)) {
        return Ok(cached.toolchain.clone());
    }
    *cache = None;
    let toolchain = probe()?;
    *cache = Some(CachedToolchain {
        key: key.clone(),
        toolchain: toolchain.clone(),
    });
    Ok(toolchain)
}

impl TexToolchain {
    pub fn discover() -> io::Result<Self> {
        let key = DiscoveryKey::current();
        // Hold the lock across the probe so concurrent compiles share a
        // single filesystem probe instead of racing to populate the cache.
        let mut cache = match TOOLCHAIN_CACHE.lock() {
            Ok(cache) => cache,
            Err(poisoned) => poisoned.into_inner(),
        };
        refresh_discovered(&mut cache, &key, Self::discover_uncached)
    }

    /// The standalone BloodTex compiler needs no installed TeX distribution.
    /// Other engines still use the normal platform discovery.
    pub fn for_engine(engine: LatexEngine) -> io::Result<Self> {
        if engine == LatexEngine::BloodTex {
            if !cfg!(all(windows, target_arch = "x86_64")) {
                return Err(io::Error::other("BloodTex requires Windows x64"));
            }
            if let Some((_, executable)) = crate::profile_path::Profile::discover()
                .and_then(|profile| crate::updates::bloodtex::managed(profile.dir()))
            {
                let bin = executable.path.parent().ok_or_else(missing_toolchain)?;
                let mut toolchain = Self::from_bin(bin.to_owned())?;
                toolchain.managed_bloodtex = Some(executable);
                return Ok(toolchain);
            }
            let app = env::current_exe()?;
            let bin = app.parent().ok_or_else(missing_toolchain)?;
            #[cfg(debug_assertions)]
            if !bin.join("bloodtex-refract.exe").exists() {
                return Self::from_bin(
                    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../resources/bloodtex"),
                );
            }
            Self::from_bin(bin.to_owned())
        } else {
            Self::discover()
        }
    }

    pub(super) fn bloodtex(
        &self,
    ) -> io::Result<std::sync::Arc<crate::updates::bloodtex::VerifiedBloodTex>> {
        match &self.managed_bloodtex {
            Some(executable) => Ok(executable.clone()),
            None => crate::updates::bloodtex::bundled(&self.bin),
        }
    }

    /// Forget the toolchain remembered by [`Self::discover`]. Settings or
    /// installer code that updates TeX in-process can call this so the
    /// next discovery reprobes the filesystem instead of reusing the
    /// previously found bin directory. Audited callers: none today —
    /// no code in the app process changes `REFRACT_TEX_BIN` (or the
    /// platform probe variables), and managed TeX setup runs in the
    /// separate installer binary, after which the app starts fresh.
    /// The hook is kept for future in-process callers; until then the
    /// discovery-key and completeness checks in `discover` cover
    /// environment and on-disk changes.
    pub fn invalidate_cache() {
        let mut cache = match TOOLCHAIN_CACHE.lock() {
            Ok(cache) => cache,
            Err(poisoned) => poisoned.into_inner(),
        };
        *cache = None;
    }

    fn discover_uncached() -> io::Result<Self> {
        if let Some(explicit) = env::var_os("REFRACT_TEX_BIN").filter(|path| !path.is_empty()) {
            return Self::from_bin(PathBuf::from(explicit));
        }
        let bin = platform_toolchain().ok_or_else(missing_toolchain)?;
        #[cfg(target_os = "linux")]
        let system_toolchain = bin == Path::new("/usr/bin") || bin == Path::new("/usr/sbin");
        Ok(Self {
            managed_bloodtex: None,
            #[cfg(target_os = "linux")]
            system_biber: system_toolchain
                .then(|| PathBuf::from("/usr/bin/vendor_perl/biber"))
                .filter(|biber| biber.is_file() && !bin.join("biber").is_file()),
            #[cfg(target_os = "linux")]
            system_toolchain,
            bin,
        })
    }

    /// Whether this bin still satisfies the checks discovery applied
    /// when it found the toolchain, so a cache hit cannot pin a
    /// half-removed installation: all required TinyTeX tools on
    /// Windows, the managed tree's tools on macOS, and an executable
    /// `pdflatex` on Linux. Explicit `from_bin` toolchains that never
    /// satisfied these checks simply miss and are reprobed, exactly as
    /// `discover_uncached` would return them again.
    fn is_usable(&self) -> bool {
        #[cfg(windows)]
        let usable = complete(&self.bin);
        #[cfg(target_os = "macos")]
        let usable = if self.bin
            == Path::new("/Library/Refract/dependencies/TinyTeX/bin/universal-darwin")
        {
            complete(&self.bin)
        } else {
            tex_executable(&self.bin, "pdflatex").is_file()
        };
        #[cfg(target_os = "linux")]
        let usable = {
            use rustix::fs::{Access, access};
            let engine = tex_executable(&self.bin, "pdflatex");
            engine.is_file() && access(engine, Access::EXEC_OK).is_ok()
        };
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        let usable = tex_executable(&self.bin, "pdflatex").is_file();
        usable
    }

    pub fn from_bin(bin: PathBuf) -> io::Result<Self> {
        if !bin.is_absolute() {
            return Err(missing_toolchain());
        }
        Ok(Self {
            managed_bloodtex: None,
            bin,
            #[cfg(target_os = "linux")]
            system_biber: None,
            #[cfg(target_os = "linux")]
            system_toolchain: false,
        })
    }

    pub fn bin(&self) -> &Path {
        &self.bin
    }

    pub fn sync_executable(&self) -> PathBuf {
        self.executable("synctex")
    }

    pub(crate) fn executable(&self, name: &str) -> PathBuf {
        #[cfg(target_os = "linux")]
        if name == "biber" {
            // A native biber in the bin always wins, including one
            // installed after discovery cached the vendor fallback.
            let native = self.bin.join("biber");
            if native.is_file() {
                return native;
            }
            if let Some(biber) = &self.system_biber
                && biber.is_file()
            {
                return biber.clone();
            }
            // Resolve the vendor_perl fallback at request time, not
            // only at discovery: caching the discovered toolchain must
            // not freeze the absence of a Biber installed while Refract
            // is open. Only system discoveries are eligible; explicit
            // from_bin toolchains keep their original native-only
            // resolution.
            if self.system_toolchain {
                let vendor = PathBuf::from("/usr/bin/vendor_perl/biber");
                if vendor.is_file() {
                    return vendor;
                }
            }
        }
        tex_executable(&self.bin, name)
    }
}

fn tex_executable(bin: &Path, name: &str) -> PathBuf {
    if cfg!(windows) {
        bin.join(format!("{name}.exe"))
    } else {
        bin.join(name)
    }
}

#[cfg(any(windows, target_os = "macos"))]
fn complete(bin: &Path) -> bool {
    [
        "pdflatex",
        "xelatex",
        "lualatex",
        "kpsewhich",
        "synctex",
        "bibtex",
        "biber",
    ]
    .iter()
    .all(|tool| tex_executable(bin, tool).is_file())
}

#[cfg(windows)]
fn platform_toolchain() -> Option<PathBuf> {
    let bin = PathBuf::from(env::var_os("LOCALAPPDATA")?)
        .join("Refract/dependencies/TinyTeX/bin/windows");
    (bin.is_absolute() && complete(&bin)).then_some(bin)
}

#[cfg(target_os = "macos")]
fn platform_toolchain() -> Option<PathBuf> {
    let managed = PathBuf::from("/Library/Refract/dependencies/TinyTeX/bin/universal-darwin");
    if complete(&managed) {
        return Some(managed);
    }
    let system = PathBuf::from("/Library/TeX/texbin");
    tex_executable(&system, "pdflatex")
        .is_file()
        .then_some(system)
}

#[cfg(target_os = "linux")]
fn platform_toolchain() -> Option<PathBuf> {
    use rustix::fs::{Access, access};

    env::split_paths(&env::var_os("PATH")?).find(|bin| {
        let engine = tex_executable(bin, "pdflatex");
        bin.is_absolute() && engine.is_file() && access(engine, Access::EXEC_OK).is_ok()
    })
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn platform_toolchain() -> Option<PathBuf> {
    None
}

fn missing_toolchain() -> io::Error {
    let message = if cfg!(target_os = "linux") {
        "Install TeX Live and SyncTeX so pdflatex is on PATH, or set REFRACT_TEX_BIN to the absolute bin directory of a separately installed TeX distribution, then restart Refract."
    } else {
        "Run the Refract installer with internet access to set up TeX, or set REFRACT_TEX_BIN to the absolute bin directory of an existing TeX distribution, then restart Refract."
    };
    io::Error::new(io::ErrorKind::NotFound, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn key(explicit_bin: Option<&str>, platform_env: Option<&str>) -> DiscoveryKey {
        DiscoveryKey {
            explicit_bin: explicit_bin.map(OsString::from),
            platform_env: platform_env.map(OsString::from),
        }
    }

    fn toolchain_with_engine(dir: &Path) -> TexToolchain {
        fs::create_dir_all(dir).unwrap();
        // Create every tool the platform completeness check looks for,
        // so the fixture is a usable installation on all platforms.
        let tools = [
            "pdflatex",
            "xelatex",
            "lualatex",
            "kpsewhich",
            "synctex",
            "bibtex",
            "biber",
        ];
        for tool in tools {
            fs::write(tex_executable(dir, tool), b"engine").unwrap();
        }
        // The Linux completeness check requires an executable engine.
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            for tool in tools {
                fs::set_permissions(tex_executable(dir, tool), fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
        }
        TexToolchain::from_bin(dir.to_path_buf()).unwrap()
    }

    #[test]
    fn changing_the_discovery_environment_invalidates_the_cached_toolchain() {
        let dir = tempfile::tempdir().unwrap();
        let toolchain = toolchain_with_engine(dir.path());
        let cached = CachedToolchain {
            key: key(Some("/opt/tex-a/bin"), None),
            toolchain,
        };
        assert!(cached.is_valid(&key(Some("/opt/tex-a/bin"), None)));
        // A different explicit bin (settings or the environment) must
        // not keep returning the previously discovered toolchain.
        assert!(!cached.is_valid(&key(Some("/opt/tex-b/bin"), None)));
        assert!(!cached.is_valid(&key(None, None)));
        // Nor may the platform probe inputs move underneath the cache.
        assert!(!cached.is_valid(&key(Some("/opt/tex-a/bin"), Some("/other"))));
    }

    #[test]
    fn a_disappearing_engine_invalidates_the_cached_toolchain() {
        let dir = tempfile::tempdir().unwrap();
        let toolchain = toolchain_with_engine(dir.path());
        let cached = CachedToolchain {
            key: key(None, None),
            toolchain,
        };
        assert!(cached.is_valid(&key(None, None)));
        fs::remove_file(tex_executable(dir.path(), "pdflatex")).unwrap();
        assert!(!cached.is_valid(&key(None, None)));
    }

    #[test]
    fn a_failed_reprobe_leaves_the_cache_empty() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let toolchain = toolchain_with_engine(&bin);
        let key = key(None, None);
        let mut cache = Some(CachedToolchain {
            key: key.clone(),
            toolchain,
        });
        // The engine vanishes (mid-installer-swap) and the reprobe
        // fails: the stale entry must not survive to be resurrected
        // when the engine file reappears.
        fs::remove_file(tex_executable(&bin, "pdflatex")).unwrap();
        let failed = refresh_discovered(&mut cache, &key, || {
            Err(io::Error::new(io::ErrorKind::NotFound, "installing"))
        });
        assert!(failed.is_err());
        assert!(cache.is_none());

        // A successful reprobe caches again and is then served without
        // probing.
        let toolchain = toolchain_with_engine(&bin);
        let probed = refresh_discovered(&mut cache, &key, || Ok(toolchain.clone())).unwrap();
        assert_eq!(probed.bin(), bin.as_path());
        let served = refresh_discovered(&mut cache, &key, || {
            panic!("a valid cached toolchain must not reprobe")
        })
        .unwrap();
        assert_eq!(served.bin(), bin.as_path());
    }

    #[test]
    fn invalidate_cache_forgets_the_discovered_toolchain() {
        let dir = tempfile::tempdir().unwrap();
        let toolchain = toolchain_with_engine(dir.path());
        *TOOLCHAIN_CACHE.lock().unwrap() = Some(CachedToolchain {
            key: key(None, None),
            toolchain,
        });
        TexToolchain::invalidate_cache();
        assert!(TOOLCHAIN_CACHE.lock().unwrap().is_none());
    }
}
