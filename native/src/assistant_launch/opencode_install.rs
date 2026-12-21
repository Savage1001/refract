use super::{CliPaths, discover_opencode_cli, hidden_command};
use crate::http_client::https_builder;
use crate::tex::process::ManagedProcess;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Seek, Write},
    path::Path,
    process::Stdio,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

// Pin the standalone archives from OpenCode's v2 download page.
const RELEASE: &str = "https://opencode.ai/files/bin/2.5.1";
const MAX_ARCHIVE_BYTES: u64 = 192 * 1024 * 1024;

fn release_asset() -> Option<(&'static str, &'static str)> {
    Some(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => (
            "opencode-windows-x64-baseline.zip",
            "7549fd91f1acc23178238ff41863ebfd9f6d749f970cba26344e85271d4fd4f9",
        ),
        ("windows", "aarch64") => (
            "opencode-windows-arm64.zip",
            "a541edc0d6fd12d8ce5c3c768edbbeb92810dc0bb7b56e44b7909a2f3b8f759c",
        ),
        ("macos", "x86_64") => (
            "opencode-darwin-x64-baseline.zip",
            "7229c7d222331360dd647ec8adb158866a53f7ee8918dfecff12e72f1ca4b437",
        ),
        ("macos", "aarch64") => (
            "opencode-darwin-arm64.zip",
            "f24bb17c7176a9064827b5098d953583aed4df89b01432ae99abfe3e6068e5ca",
        ),
        ("linux", "x86_64") if cfg!(target_env = "musl") => (
            "opencode-linux-x64-baseline-musl.tar.gz",
            "f63eb18f629813fa5a79585c054964bbb85d28423a70ca2602d1949b43c16ed2",
        ),
        ("linux", "aarch64") if cfg!(target_env = "musl") => (
            "opencode-linux-arm64-musl.tar.gz",
            "befa94dd732dbb13cfc10c01bb5c84cba25885ee82b4fa8edf656d6958ff96d7",
        ),
        ("linux", "x86_64") => (
            "opencode-linux-x64-baseline.tar.gz",
            "44fb9fb3de611c98ea42a1f5b5fc016952044f69afafd392b86f867b64291def",
        ),
        ("linux", "aarch64") => (
            "opencode-linux-arm64.tar.gz",
            "6afc1b953127381518082622e338aec53d4f11f4840d99c3123e3b8845f23372",
        ),
        _ => return None,
    })
}

pub fn opencode_install_supported() -> bool {
    release_asset().is_some()
}

pub fn install_opencode_cli(cancel: &AtomicBool) -> io::Result<()> {
    if discover_opencode_cli().is_ok() {
        return Ok(());
    }
    let destination = CliPaths::current()
        .default_opencode_path()
        .ok_or_else(|| io::Error::other("Could not locate your home directory"))?;
    install(&destination, cancel)
}

fn install(destination: &Path, cancel: &AtomicBool) -> io::Result<()> {
    let (asset, checksum) = release_asset()
        .ok_or_else(|| io::Error::other("OpenCode installation is unavailable on this platform"))?;
    if destination.try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "Repair or move the existing file at {} and retry.",
                destination.display()
            ),
        ));
    }
    check_cancelled(cancel)?;
    let timeout = Duration::from_secs(10);
    let client = https_builder(timeout, timeout)
        .build()
        .map_err(io::Error::other)?;
    let response = client
        .get(format!("{RELEASE}/{asset}"))
        .send()
        .and_then(|response| response.error_for_status())
        .map_err(io::Error::other)?;
    let mut archive = tempfile::NamedTempFile::new()?;
    download(response, &mut archive, checksum, cancel)?;

    let directory = destination.parent().expect("CLI path has a parent");
    fs::create_dir_all(directory)?;
    let mut executable = tempfile::Builder::new()
        .suffix(if cfg!(windows) { ".exe" } else { "" })
        .tempfile_in(directory)?;
    if asset.ends_with(".zip") {
        archive.rewind()?;
        let mut zip = zip::ZipArchive::new(archive.as_file_mut())?;
        let name = if cfg!(windows) {
            "opencode.exe"
        } else {
            "opencode"
        };
        io::copy(&mut zip.by_name(name)?, &mut executable)?;
    } else {
        let mut tar = std::process::Command::new("/usr/bin/tar");
        tar.env_remove("TAR_OPTIONS")
            .arg("-xOzf")
            .arg(archive.path())
            .arg("opencode")
            .stdin(Stdio::null())
            .stdout(executable.reopen()?)
            .stderr(Stdio::null());
        let status = ManagedProcess::spawn(tar)?.wait_bounded(Duration::from_secs(60), cancel)?;
        if !status.success() {
            return Err(io::Error::other("Could not extract the OpenCode CLI"));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        executable
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o755))?;
    }
    check_cancelled(cancel)?;
    // Close the writable handle before Windows maps the staged executable.
    let executable = executable.into_temp_path();
    let mut version = hidden_command(&executable);
    version
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let status = ManagedProcess::spawn(version)
        .and_then(|mut process| process.wait_bounded(timeout, cancel))
        .map_err(|error| {
            io::Error::other(format!(
                "Could not launch the downloaded OpenCode CLI. {error}"
            ))
        })?;
    if !status.success() {
        return Err(io::Error::other(
            "The downloaded OpenCode CLI failed to start",
        ));
    }
    check_cancelled(cancel)?;
    match executable.persist_noclobber(destination) {
        Ok(_) => Ok(()),
        Err(error)
            if error.error.kind() == io::ErrorKind::AlreadyExists
                && CliPaths::current().executable(destination) =>
        {
            Ok(())
        }
        Err(error) => Err(error.error),
    }
}

fn download(
    source: impl Read,
    mut staged: impl Write,
    checksum: &str,
    cancel: &AtomicBool,
) -> io::Result<()> {
    let mut source = source.take(MAX_ARCHIVE_BYTES + 1);
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        check_cancelled(cancel)?;
        let count = source.read(&mut buffer)?;
        if source.limit() == 0 {
            return Err(io::Error::other("The OpenCode download is too large"));
        }
        if count == 0 {
            break;
        }
        staged.write_all(&buffer[..count])?;
        digest.update(&buffer[..count]);
    }
    if digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
        != checksum
    {
        return Err(io::Error::other(
            "OpenCode download checksum verification failed",
        ));
    }
    Ok(())
}

fn check_cancelled(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "OpenCode installation was cancelled",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_rejects_an_archive_with_the_wrong_checksum() {
        let checksum = Sha256::digest(b"expected")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let cancel = AtomicBool::new(false);
        assert!(download(b"expected".as_slice(), io::sink(), &checksum, &cancel).is_ok());
        assert!(download(b"changed".as_slice(), io::sink(), &checksum, &cancel).is_err());
    }

    #[test]
    #[ignore = "downloads the official OpenCode release"]
    fn installs_official_cli() {
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join(if cfg!(windows) {
            "opencode.exe"
        } else {
            "opencode"
        });
        install(&destination, &AtomicBool::new(false)).unwrap();
        let output = hidden_command(&destination)
            .arg("--version")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "opencode v2.5.1"
        );
    }
}
