use crate::http_client::https_builder;
use serde::Deserialize;
use sha2::{Digest, Sha512};
use std::{
    fs,
    io::{self, Read, Write},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

const MANIFEST_BASE: &str =
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";

#[derive(Deserialize)]
struct Manifest {
    url: String,
    sha512: String,
}

pub(super) fn install(
    destination: &Path,
    cancel: &AtomicBool,
    mut progress: impl FnMut(String),
) -> io::Result<()> {
    let os = match std::env::consts::OS {
        "windows" => "windows",
        "macos" => "darwin",
        "linux" => "linux",
        _ => return Err(io::Error::other("Unsupported Antigravity CLI platform")),
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => return Err(io::Error::other("Unsupported Antigravity CLI architecture")),
    };
    let suffix = if cfg!(all(target_os = "linux", target_env = "musl")) {
        "_musl"
    } else {
        ""
    };
    // The blocking client applies this timeout to each read. Bound how long
    // shutdown can wait for a stalled connection between cancellation checks.
    let timeout = Duration::from_secs(10);
    let client = https_builder(timeout, timeout)
        .redirect(zed_reqwest::redirect::Policy::none())
        .build()
        .map_err(io::Error::other)?;
    check_cancelled(cancel)?;
    let manifest = client
        .get(format!("{MANIFEST_BASE}/{os}_{arch}{suffix}.json"))
        .send()
        .and_then(|response| response.error_for_status())
        .map_err(io::Error::other)?;
    let mut manifest = manifest.take(16 * 1024 + 1);
    let mut manifest_bytes = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        check_cancelled(cancel)?;
        let count = manifest.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        manifest_bytes.extend_from_slice(&buffer[..count]);
    }
    if manifest_bytes.len() > 16 * 1024 {
        return Err(io::Error::other(
            "Antigravity CLI release manifest is too large",
        ));
    }
    let manifest: Manifest = serde_json::from_slice(&manifest_bytes)?;
    let url = url::Url::parse(&manifest.url).map_err(io::Error::other)?;
    if url.scheme() != "https"
        || url.host_str() != Some("storage.googleapis.com")
        || !url
            .path()
            .starts_with("/antigravity-public/antigravity-cli/")
        || manifest.sha512.len() != 128
        || !manifest.sha512.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(io::Error::other("Invalid Antigravity CLI release manifest"));
    }

    let directory = destination.parent().expect("CLI path has a parent");
    fs::create_dir_all(directory)?;
    let mut package = tempfile::NamedTempFile::new_in(directory)?;
    check_cancelled(cancel)?;
    let response = client
        .get(url)
        .send()
        .and_then(|response| response.error_for_status())
        .map_err(io::Error::other)?;
    let total = response.content_length().filter(|&bytes| bytes > 0);
    download(
        response,
        &mut package,
        total,
        &manifest.sha512,
        cancel,
        &mut progress,
    )?;
    check_cancelled(cancel)?;
    progress("Installing Antigravity CLI…".into());

    #[cfg(unix)]
    let package = extract_cli(package.path(), directory, cancel)?;
    check_cancelled(cancel)?;
    match package.persist_noclobber(destination) {
        Ok(_) => Ok(()),
        // Another installer may have finished during the download.
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.error),
    }
}

fn download(
    mut source: impl Read,
    mut staged: impl Write,
    total: Option<u64>,
    checksum: &str,
    cancel: &AtomicBool,
    progress: &mut impl FnMut(String),
) -> io::Result<()> {
    let mut digest = Sha512::new();
    let mut received = 0;
    let mut last_report = None;
    let mut buffer = [0; 64 * 1024];
    loop {
        check_cancelled(cancel)?;
        let count = source.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        received += count as u64;
        if received > 512 * 1024 * 1024 {
            return Err(io::Error::other("Antigravity CLI download is too large"));
        }
        let bytes = &buffer[..count];
        staged.write_all(bytes)?;
        digest.update(bytes);
        let amount = total.map_or(received / (1024 * 1024), |total| {
            (received * 100 / total).min(100)
        });
        if last_report != Some(amount) {
            last_report = Some(amount);
            let unit = if total.is_some() { "%" } else { " MiB" };
            progress(format!("Downloading Antigravity CLI… {amount}{unit}"));
        }
    }
    if !digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
        .eq_ignore_ascii_case(checksum)
    {
        return Err(io::Error::other(
            "Antigravity CLI checksum verification failed",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn extract_cli(
    archive: &Path,
    directory: &Path,
    cancel: &AtomicBool,
) -> io::Result<tempfile::NamedTempFile> {
    use std::{os::unix::fs::PermissionsExt, process::Command};

    let mut tar = Command::new("/usr/bin/tar");
    tar.env_remove("TAR_OPTIONS")
        .arg("-xOzf")
        .arg(archive)
        .arg("antigravity");
    let executable = run_extractor(tar, directory, Duration::from_secs(60), cancel)?;
    executable
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o755))?;
    Ok(executable)
}

#[cfg(unix)]
fn run_extractor(
    mut command: std::process::Command,
    directory: &Path,
    timeout: Duration,
    cancel: &AtomicBool,
) -> io::Result<tempfile::NamedTempFile> {
    use crate::tex::process::ManagedProcess;
    use std::process::Stdio;

    let executable = tempfile::NamedTempFile::new_in(directory)?;
    command
        .stdin(Stdio::null())
        .stdout(executable.reopen()?)
        .stderr(Stdio::null());
    let status = ManagedProcess::spawn(command)?.wait_bounded(timeout, cancel)?;
    if !status.success() || executable.as_file().metadata()?.len() == 0 {
        return Err(io::Error::other("Could not extract the Antigravity CLI"));
    }
    Ok(executable)
}

fn check_cancelled(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Acquire) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Antigravity installation was cancelled",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_download_progress_and_checks_the_payload() {
        let payload = b"Antigravity";
        let checksum = Sha512::digest(payload)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let cancel = AtomicBool::new(false);
        let mut staged = Vec::new();
        let mut events = Vec::new();
        download(
            &payload[..],
            &mut staged,
            Some(payload.len() as u64),
            &checksum,
            &cancel,
            &mut |message| events.push(message),
        )
        .unwrap();
        assert_eq!(staged, payload);
        assert_eq!(events, ["Downloading Antigravity CLI… 100%"]);
        assert!(
            download(
                &b"bad payload"[..],
                io::sink(),
                None,
                &checksum,
                &cancel,
                &mut |_| {}
            )
            .is_err()
        );
    }

    #[test]
    fn check_cancelled_returns_interrupted() {
        let error = check_cancelled(&AtomicBool::new(true)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(check_cancelled(&AtomicBool::new(false)).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn run_extractor_bounds_hung_command_and_honors_cancel() {
        use std::process::Command;

        let directory = tempfile::tempdir().unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30"]);
        let error = run_extractor(
            command,
            directory.path(),
            Duration::from_millis(100),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);

        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30"]);
        let error = run_extractor(
            command,
            directory.path(),
            Duration::from_secs(10),
            &AtomicBool::new(true),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    #[ignore = "downloads the official CLI to a temporary directory"]
    fn installs_official_cli() {
        let directory = tempfile::tempdir().unwrap();
        let name = if cfg!(windows) { "agy.exe" } else { "agy" };
        let destination = directory.path().join(name);
        let mut events = Vec::new();
        install(&destination, &AtomicBool::new(false), |message| {
            events.push(message)
        })
        .unwrap();
        assert!(
            events
                .iter()
                .any(|message| message.starts_with("Downloading"))
        );
        assert_eq!(events.last().unwrap(), "Installing Antigravity CLI…");
        let output = super::super::hidden_command(&destination)
            .arg("--version")
            .output()
            .unwrap();
        assert!(output.status.success());
    }
}
