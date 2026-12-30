use crate::{METADATA_LIMIT, project_management::is_link, read_local_file};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(feature = "windows-updater")]
mod download;
#[cfg(feature = "windows-updater")]
pub use download::{PreparedBloodTex, check};

pub const SUPPORTED: bool = cfg!(all(windows, target_arch = "x86_64"));
pub const BUNDLED_VERSION: &str = "0.0.11";
const BUNDLED_SHA256: &str = "cec579da7083b4340a12461706c31f7d6e97aebf5f54b144f9a811df66b90018";
const EXE: &str = "bloodtex-refract.exe";
const CACHE: &str = "bloodtex";
const ACTIVE: &str = "bloodtex-active.json";

#[derive(Deserialize, Serialize)]
struct Installation {
    version: String,
    directory: String,
    sha256: String,
}

fn bundled_version() -> Version {
    Version::parse(BUNDLED_VERSION).expect("bundled BloodTex version follows semver")
}

pub fn current_version(profile: &Path) -> Version {
    managed(profile).map_or_else(bundled_version, |(version, _)| version)
}

pub(crate) fn managed(profile: &Path) -> Option<(Version, Arc<VerifiedBloodTex>)> {
    let record: Installation = serde_json::from_slice(
        &read_local_file(profile, &profile.join(ACTIVE), METADATA_LIMIT).ok()?,
    )
    .ok()?;
    let version = Version::parse(&record.version).ok()?;
    let suffix = record.directory.strip_prefix("release-")?;
    if !version.pre.is_empty()
        || version <= bundled_version()
        || suffix.is_empty()
        || !suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return None;
    }

    let cache = profile.join(CACHE);
    let directory = cache.join(&record.directory);
    for path in [&cache, &directory] {
        let metadata = fs::symlink_metadata(path).ok()?;
        if !metadata.is_dir() || is_link(&metadata) {
            return None;
        }
    }
    let executable = VerifiedBloodTex::open(&directory.join(EXE), &record.sha256).ok()?;
    Some((version, executable))
}

pub(crate) fn bundled(bin: &Path) -> io::Result<Arc<VerifiedBloodTex>> {
    let executable = bin.join(EXE);
    VerifiedBloodTex::open(&executable, BUNDLED_SHA256).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "Expected the BloodTex v{BUNDLED_VERSION} editor executable at {} ({error})",
                executable.display()
            ),
        )
    })
}

pub(crate) struct VerifiedBloodTex {
    pub(crate) path: PathBuf,
    #[cfg(windows)]
    sha256: String,
    // Deny writes and deletes while a compile or the verification cache holds this.
    #[cfg(windows)]
    _file: File,
}

impl VerifiedBloodTex {
    fn open(path: &Path, sha256: &str) -> io::Result<Arc<Self>> {
        let rejected = || io::Error::other("BloodTex executable failed verification");
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_file() || is_link(&metadata) {
            return Err(rejected());
        }
        let path = path.canonicalize()?;

        #[cfg(windows)]
        static VERIFIED: std::sync::Mutex<Option<Arc<VerifiedBloodTex>>> =
            std::sync::Mutex::new(None);
        #[cfg(windows)]
        let mut cache = VERIFIED.lock().unwrap_or_else(|error| error.into_inner());
        #[cfg(windows)]
        if let Some(hit) = cache
            .as_ref()
            .filter(|hit| hit.path == path && hit.sha256 == sha256)
        {
            return Ok(hit.clone());
        }

        let _file = Self::verified_file(&path, sha256)?;
        let verified = Arc::new(Self {
            path,
            #[cfg(windows)]
            sha256: sha256.to_owned(),
            #[cfg(windows)]
            _file,
        });
        #[cfg(windows)]
        {
            *cache = Some(verified.clone());
        }
        Ok(verified)
    }
    fn verified_file(path: &Path, sha256: &str) -> io::Result<File> {
        #[cfg(windows)]
        use std::os::windows::fs::OpenOptionsExt;
        #[cfg(windows)]
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        let rejected = || io::Error::other("BloodTex executable failed verification");
        let mut options = File::options();
        options.read(true);
        #[cfg(windows)]
        options
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        let mut file = options.open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || is_link(&metadata) || metadata.len() > download_limit() {
            return Err(rejected());
        }
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
        }
        let actual = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        if !actual.eq_ignore_ascii_case(sha256) {
            return Err(rejected());
        }
        Ok(file)
    }
}

const fn download_limit() -> u64 {
    128 * 1024 * 1024
}
