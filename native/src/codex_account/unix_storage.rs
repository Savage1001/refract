use super::AccountData;
use crate::{codex_connection::PRIVATE_ACCOUNT_DIRECTORY, project_management::has_one_link};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};
use zeroize::Zeroizing;

const CONNECTION: &str = "connection.json";
const MAX_BYTES: u64 = 1024 * 1024;

pub(super) fn load(profile: &Path) -> io::Result<Option<AccountData>> {
    let account = profile.join("codex-account");
    if !account_directory(&account)? {
        return Ok(None);
    }
    let directory = account.join(PRIVATE_ACCOUNT_DIRECTORY);
    if !private_directory(&directory)? {
        return Ok(None);
    }
    let path = directory.join(CONNECTION);
    if !private_file(&path)? {
        return Ok(None);
    }
    let file = File::open(path)?;
    if !has_one_link(&file)? {
        return Err(unavailable());
    }
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(unavailable());
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| unavailable())
}

pub(super) fn save(profile: &Path, data: &AccountData) -> io::Result<()> {
    let account = profile.join("codex-account");
    if !account_directory(&account)? {
        return Err(unavailable());
    }
    let directory = account.join(PRIVATE_ACCOUNT_DIRECTORY);
    match DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    if !private_directory(&directory)? {
        return Err(unavailable());
    }
    let lock_path = directory.join("connection.lock");
    private_file(&lock_path)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path)?;
    if !has_one_link(&lock)? {
        return Err(unavailable());
    }
    lock.lock()?;
    // Preserve an existing connection if it cannot be read.
    load(profile)?;
    let bytes = Zeroizing::new(serde_json::to_vec(data).map_err(|_| unavailable())?);
    if bytes.len() as u64 > MAX_BYTES {
        return Err(unavailable());
    }
    let mut staged = tempfile::NamedTempFile::new_in(&directory)?;
    staged.write_all(&bytes)?;
    staged.as_file().sync_all()?;
    staged
        .persist(directory.join(CONNECTION))
        .map_err(|error| error.error)?;
    Ok(())
}

fn account_directory(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(info) if info.is_dir() && info.permissions().mode() & 0o022 == 0 => Ok(true),
        Ok(_) => Err(unavailable()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn private_directory(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(info) if info.is_dir() && info.permissions().mode() & 0o077 == 0 => Ok(true),
        Ok(_) => Err(unavailable()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn private_file(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(info) if info.is_file() && info.permissions().mode() & 0o077 == 0 => Ok(true),
        Ok(_) => Err(unavailable()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn unavailable() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Private profile storage is unavailable for ChatGPT sign-in.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_account_data_privately_and_rejects_exposed_or_corrupt_files() {
        let profile = tempfile::tempdir().unwrap();
        let account = profile.path().join("codex-account");
        fs::create_dir(&account).unwrap();
        let data = AccountData {
            host_id: "fixture-host".into(),
            registration: None,
            session: None,
        };
        assert!(load(profile.path()).unwrap().is_none());
        save(profile.path(), &data).unwrap();
        let file = account.join(PRIVATE_ACCOUNT_DIRECTORY).join(CONNECTION);
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(load(profile.path()).unwrap().unwrap().host_id, data.host_id);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(profile.path()).is_err());
        assert!(save(profile.path(), &data).is_err());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&file, b"corrupt").unwrap();
        assert!(save(profile.path(), &data).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"corrupt");
    }
}
