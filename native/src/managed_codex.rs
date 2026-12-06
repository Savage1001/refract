use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

pub const UNSUPPORTED_PLATFORM: &str =
    "ChatGPT account mode requires Windows, Linux, or macOS on x64 or ARM64.";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeProgress {
    Downloading(u8),
    Installing,
}

#[derive(Clone, Copy)]
struct ReleaseAsset {
    architecture: &'static str,
    target: &'static str,
    extension: &'static str,
    files: &'static [&'static str],
    bytes: u64,
    sha256: &'static str,
}

/// Pinned managed Codex app-server runtime version. This is the server
/// version; the `clientInfo.version` Refract reports to it is the separate
/// `assistant_protocol::CODEX_CLIENT_VERSION` constant.
pub(crate) const VERSION: &str = "0.170.0";
const X64: ReleaseAsset = ReleaseAsset {
    architecture: "x64",
    target: "x86_64-pc-windows-msvc",
    extension: "tar.zst",
    files: WINDOWS_FILES,
    bytes: 127_199_313,
    sha256: "a409c0bf32e35ba0b0902d235048957503a534153ba3b0a9e5caaef53ad574e0",
};
const ARM64: ReleaseAsset = ReleaseAsset {
    architecture: "arm64",
    target: "aarch64-pc-windows-msvc",
    extension: "tar.zst",
    files: WINDOWS_FILES,
    bytes: 118_098_720,
    sha256: "b17d1377a84a1a5b695da414ecb843b6c1951d6b1523e1dd3c07d15077ec61f2",
};

const LINUX_X64: ReleaseAsset = ReleaseAsset {
    architecture: "x64",
    target: "x86_64-unknown-linux-musl",
    extension: "tar.gz",
    files: LINUX_FILES,
    bytes: 149_501_407,
    sha256: "ddbc8d1dde4fe25f515b5e3f2a2e5cdacc811af3728277aba8ef0c42fd4f21c1",
};

const LINUX_ARM64: ReleaseAsset = ReleaseAsset {
    architecture: "arm64",
    target: "aarch64-unknown-linux-musl",
    extension: "tar.gz",
    files: LINUX_FILES,
    bytes: 151_642_886,
    sha256: "19d8f3755806c0c466ae3cd342637d285ec42fdc7b72ecda6de1b33d9fc5fd18",
};

const MAC_X64: ReleaseAsset = ReleaseAsset {
    architecture: "x64",
    target: "x86_64-apple-darwin",
    extension: "tar.gz",
    files: MACOS_FILES,
    bytes: 151_313_159,
    sha256: "902b7e507795dce2924fc9a056b8bd37443fdbfbab072a2c0cae109b6994be6a",
};

const MAC_ARM64: ReleaseAsset = ReleaseAsset {
    architecture: "arm64",
    target: "aarch64-apple-darwin",
    extension: "tar.gz",
    files: MACOS_FILES,
    bytes: 139_243_476,
    sha256: "eb264af34296b0f42308c2bf8eaa6c5c2c8c7231aa861e9f4703ecfa897d8f3c",
};

fn platform_asset() -> Option<ReleaseAsset> {
    if cfg!(all(windows, target_arch = "x86_64")) {
        Some(X64)
    } else if cfg!(all(windows, target_arch = "aarch64")) {
        Some(ARM64)
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some(LINUX_X64)
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some(LINUX_ARM64)
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some(MAC_X64)
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some(MAC_ARM64)
    } else {
        None
    }
}

pub fn executable(account: &Path) -> Option<PathBuf> {
    let asset = platform_asset()?;
    executable_in(account, asset)
}

pub fn install(
    account: &Path,
    cancel: &AtomicBool,
    progress: impl FnMut(RuntimeProgress),
) -> io::Result<PathBuf> {
    let asset = platform_asset()
        .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, UNSUPPORTED_PLATFORM))?;
    #[cfg(all(
        any(windows, target_os = "linux", target_os = "macos"),
        feature = "codex-account"
    ))]
    {
        setup::install(account, asset, cancel, progress)
    }
    #[cfg(not(all(
        any(windows, target_os = "linux", target_os = "macos"),
        feature = "codex-account"
    )))]
    {
        let _ = (account, asset, cancel, progress);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            UNSUPPORTED_PLATFORM,
        ))
    }
}

use crate::project_management::is_link;
use std::{fs::File, io::Read};

const WINDOWS_FILES: &[&str] = &[
    "bin/codex-app-server.exe",
    "bin/codex-code-mode-host.exe",
    "bin/codex-exec-server.exe",
    "codex-path/rg.exe",
    "codex-resources/codex-command-runner.exe",
    "codex-resources/codex-windows-sandbox-setup.exe",
];

const MACOS_FILES: &[&str] = &[
    "bin/codex-app-server",
    "bin/codex-code-mode-host",
    "bin/codex-exec-server",
    "codex-path/rg",
];

const LINUX_FILES: &[&str] = &[
    "bin/codex-app-server",
    "bin/codex-code-mode-host",
    "bin/codex-exec-server",
    "codex-path/rg",
    "codex-resources/bwrap",
];

fn runtime_directory(account: &Path, asset: ReleaseAsset) -> PathBuf {
    account
        .join("runtime")
        .join(format!("{VERSION}-{}", asset.architecture))
}

fn executable_in(account: &Path, asset: ReleaseAsset) -> Option<PathBuf> {
    let revision = runtime_directory(account, asset);
    for root in [account, &account.join("runtime"), &revision] {
        if !directory(root) {
            return None;
        }
    }
    let marker = revision.join("active");
    if !regular_file(&marker) {
        return None;
    }
    let mut name = String::new();
    File::open(marker)
        .ok()?
        .take(129)
        .read_to_string(&mut name)
        .ok()?;
    let suffix = name.strip_prefix("setup-")?;
    if name.len() > 128
        || suffix.is_empty()
        || !suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return None;
    }
    let setup = revision.join(name);
    let package = setup.join("package");
    (directory(&setup) && complete(&package, asset)).then(|| package.join(asset.files[0]))
}

fn complete(package: &Path, asset: ReleaseAsset) -> bool {
    directory(package)
        && ["bin", "codex-path", "codex-resources"]
            .into_iter()
            .all(|folder| directory(&package.join(folder)))
        && asset
            .files
            .iter()
            .all(|file| regular_file(&package.join(file)))
}

fn directory(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir() && !is_link(&metadata))
}

fn regular_file(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.is_file() && !is_link(&metadata) && metadata.len() > 0)
}

#[cfg(all(
    any(windows, target_os = "linux", target_os = "macos"),
    feature = "codex-account"
))]
mod setup;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn reuses_complete_existing_runtime_layouts_and_rejects_invalid_markers() {
        let profile = tempfile::tempdir().unwrap();
        let account = profile.path().join("codex-account");
        for asset in [X64, ARM64, LINUX_X64, LINUX_ARM64, MAC_X64, MAC_ARM64] {
            assert!(
                !asset.target.is_empty()
                    && asset.bytes > 1_000_000
                    && asset.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
                    && asset.sha256.len() == 64
            );
            let revision = runtime_directory(&account, asset);
            let package = revision.join("setup-ExistingABC").join("package");
            fs::create_dir_all(package.join("codex-resources")).unwrap();
            for tool in asset.files {
                let path = package.join(tool);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, b"synthetic executable").unwrap();
            }
            let executable = package.join(asset.files[0]);
            let marker = revision.join("active");
            fs::write(&marker, "setup-ExistingABC").unwrap();
            assert_eq!(executable_in(&account, asset), Some(executable.clone()));
            fs::write(&marker, "setup-ExistingABC/../setup-foreign").unwrap();
            assert!(executable_in(&account, asset).is_none());
            fs::write(&marker, "setup-ExistingABC").unwrap();
            fs::remove_file(package.join(asset.files[3])).unwrap();
            assert!(executable_in(&account, asset).is_none());
        }
    }
}
