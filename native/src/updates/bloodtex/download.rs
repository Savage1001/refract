use super::{ACTIVE, CACHE, EXE, Installation, current_version, download_limit, is_link};
use crate::preferences::{Durability, TrailingNewline, save_json};
use crate::updates::{
    Release, UpdateCandidate,
    desktop::{client, copy_verified},
};
use semver::Version;
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::Duration,
};
use tempfile::TempDir;
use zed_reqwest::blocking::Client;

const LATEST: &str = "https://api.github.com/repos/Savage1001/BloodTex/releases/latest";
const DOWNLOAD: &str = "https://github.com/Savage1001/BloodTex/releases/download";
const OFL: &str = "OFL.txt";

// Download both release assets before exposing the install action.
pub fn check(
    profile: &Path,
    cancel: &AtomicBool,
    progress: impl FnMut(u8),
) -> io::Result<Option<PreparedBloodTex>> {
    let client = client(Duration::from_secs(60))?;
    let response = client
        .get(LATEST)
        .header("Accept", "application/vnd.github+json")
        .send()
        .and_then(|response| response.error_for_status())
        .map_err(io::Error::other)?;
    let mut data = Vec::new();
    response.take(1024 * 1024 + 1).read_to_end(&mut data)?;
    if data.len() > 1024 * 1024 {
        return Err(io::Error::other("BloodTex release metadata is too large"));
    }
    let release = serde_json::from_slice(&data)?;
    let Some((exe, license)) = assets(&release, &current_version(profile))? else {
        return Ok(None);
    };

    let cache = profile.join(CACHE);
    fs::create_dir_all(&cache)?;
    let metadata = cache.symlink_metadata()?;
    if !metadata.is_dir() || is_link(&metadata) {
        return Err(io::Error::other("Invalid BloodTex update directory"));
    }
    let stage = tempfile::Builder::new()
        .prefix("release-")
        .tempdir_in(cache)?;
    download(&client, &exe, stage.path(), cancel, progress)?;
    download(&client, &license, stage.path(), cancel, |_| {})?;
    Ok(Some(PreparedBloodTex {
        profile: profile.to_owned(),
        stage,
        exe,
    }))
}

fn assets(
    release: &Release,
    current: &Version,
) -> io::Result<Option<(UpdateCandidate, UpdateCandidate)>> {
    let tag = &release.tag_name;
    let version = Version::parse(tag.strip_prefix('v').unwrap_or(tag)).map_err(io::Error::other)?;
    if release.draft || release.prerelease || !version.pre.is_empty() || version <= *current {
        return Ok(None);
    }
    let asset = |name: &str, limit| {
        let (asset, sha256) = release
            .verified_installer(name)
            .filter(|(asset, _)| asset.size <= limit)
            .ok_or_else(|| {
                io::Error::other(format!("BloodTex {tag} has no verified {name} asset"))
            })?;
        Ok::<_, io::Error>(UpdateCandidate {
            version: version.clone(),
            tag: tag.clone(),
            asset_name: name.to_owned(),
            size: asset.size,
            sha256,
        })
    };
    Ok(Some((
        asset(EXE, download_limit())?,
        asset(OFL, 1024 * 1024)?,
    )))
}

fn download(
    client: &Client,
    asset: &UpdateCandidate,
    directory: &Path,
    cancel: &AtomicBool,
    progress: impl FnMut(u8),
) -> io::Result<()> {
    let response = client
        .get(format!("{DOWNLOAD}/{}/{}", asset.tag, asset.asset_name))
        .send()
        .and_then(|response| response.error_for_status())
        .map_err(io::Error::other)?;
    let mut file = File::create_new(directory.join(&asset.asset_name))?;
    copy_verified(response, &mut file, asset, cancel, progress)?;
    file.sync_all()
}

pub struct PreparedBloodTex {
    profile: PathBuf,
    stage: TempDir,
    exe: UpdateCandidate,
}

impl PreparedBloodTex {
    pub fn version(&self) -> &Version {
        &self.exe.version
    }

    pub fn install(self) -> io::Result<Version> {
        let current = current_version(&self.profile);
        if self.exe.version <= current {
            return Ok(current);
        }
        // Check the staged executable again before making it visible to compiles.
        let _file =
            super::VerifiedBloodTex::verified_file(&self.stage.path().join(EXE), &self.exe.sha256)?;
        let directory = self
            .stage
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| io::Error::other("Invalid BloodTex release directory"))?;
        save_json(
            &self.profile.join(ACTIVE),
            &Installation {
                version: self.exe.version.to_string(),
                directory: directory.to_owned(),
                sha256: self.exe.sha256,
            },
            Durability::Sync,
            TrailingNewline::Yes,
        )?;
        let _ = self.stage.keep();
        Ok(self.exe.version)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::updates::bloodtex::{BUNDLED_SHA256, bundled_version};
    #[cfg(all(windows, target_arch = "x86_64"))]
    use crate::updates::bloodtex::{bundled, managed};

    #[test]
    fn selects_only_new_stable_releases_with_verified_editor_assets() {
        let mut version = bundled_version();
        version.patch += 1;
        let mut release = serde_json::json!({
            "tag_name": format!("v{version}"),
            "prerelease": false,
            "draft": false,
            "assets": [
                {"name": EXE, "size": 42, "digest": format!("sha256:{BUNDLED_SHA256}")},
                {"name": OFL, "size": 42, "digest": format!("sha256:{BUNDLED_SHA256}")},
            ],
        });
        let select = |release: &serde_json::Value, current: &Version| {
            assets(&serde_json::from_value(release.clone()).unwrap(), current)
        };
        let (exe, _) = select(&release, &bundled_version()).unwrap().unwrap();
        assert_eq!(&exe.version, &version);
        assert!(select(&release, &version).unwrap().is_none());
        release["prerelease"] = true.into();
        assert!(select(&release, &bundled_version()).unwrap().is_none());
        release["prerelease"] = false.into();
        release["assets"][0]["name"] = "bloodtex.exe".into();
        assert!(select(&release, &bundled_version()).is_err());
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn activation_switches_the_compiler_in_process_and_rejects_a_damaged_update() {
        let profile = tempfile::tempdir().unwrap();
        let bundled_bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../resources/bloodtex");
        let previous = bundled(&bundled_bin).unwrap();
        let stage = |version, bytes: &[u8]| {
            let cache = profile.path().join(CACHE);
            fs::create_dir_all(&cache).unwrap();
            let stage = tempfile::Builder::new()
                .prefix("release-")
                .tempdir_in(cache)
                .unwrap();
            fs::write(stage.path().join(EXE), bytes).unwrap();
            PreparedBloodTex {
                profile: profile.path().to_owned(),
                stage,
                exe: UpdateCandidate {
                    tag: format!("v{version}"),
                    version,
                    asset_name: EXE.into(),
                    size: bytes.len() as u64,
                    sha256: BUNDLED_SHA256.into(),
                },
            }
        };
        let mut version = bundled_version();
        version.patch += 1;
        let exe = fs::read(&previous.path).unwrap();
        let prepared = stage(version.clone(), &exe);
        let expected = prepared.stage.path().join(EXE).canonicalize().unwrap();
        assert!(managed(profile.path()).is_none());
        assert_eq!(prepared.install().unwrap(), version);
        let (active, executable) = managed(profile.path()).unwrap();
        assert_eq!(active, version);
        assert_eq!(executable.path, expected);
        assert_ne!(executable.path, previous.path);
        assert!(previous.path.is_file());
        let mut damaged_version = version.clone();
        damaged_version.patch += 1;
        assert!(stage(damaged_version, b"damaged").install().is_err());
        assert_eq!(current_version(profile.path()), version);
        bundled(&bundled_bin).unwrap(); // Release the cached profile executable for cleanup.
    }
}
