use super::AccountData;
use crate::{codex_connection::PRIVATE_ACCOUNT_DIRECTORY, project_management::has_one_link};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};
use zeroize::Zeroizing;

// Unix fallback (RF-034): tokens are encrypted with a random AES-256-GCM key
// using the same `v10` framing as Windows `connection.bin`, and the raw key
// lives in a separate 0600 file inside the same 0700 private directory. This
// removes plaintext tokens from `connection.json` at rest (backups, sync, or a
// leaked token file alone no longer expose them), but a same-user attacker who
// can read the whole private directory can read both files. Follow-up: wrap
// the key with the OS keychain (macOS Keychain / Linux Secret Service) the way
// Windows wraps its key with DPAPI.
const CONNECTION: &str = "connection.bin";
const LEGACY_CONNECTION: &str = "connection.json";
const KEY_FILE: &str = "connection.key";
const DATA_HEADER: &[u8] = b"v10";
const KEY_BYTES: usize = 32;
const MAX_BYTES: u64 = 1024 * 1024;
const MAX_ENCRYPTED_BYTES: u64 = MAX_BYTES + (DATA_HEADER.len() + NONCE_LEN + 16) as u64;

pub(super) fn load(profile: &Path) -> io::Result<Option<AccountData>> {
    let account = profile.join("codex-account");
    if !account_directory(&account)? {
        return Ok(None);
    }
    let directory = account.join(PRIVATE_ACCOUNT_DIRECTORY);
    if !private_directory(&directory)? {
        return Ok(None);
    }
    let encrypted = directory.join(CONNECTION);
    let legacy = directory.join(LEGACY_CONNECTION);
    // Check for legacy storage first: a concurrent migration removes the
    // legacy file only after the encrypted copy is durable, so if it is gone
    // the encrypted copy is authoritative and can be read without the lock.
    // Migrating (or finishing an interrupted migration) mutates files, so it
    // runs under the same lock as save().
    if private_file(&legacy)? {
        let _lock = lock_directory(&directory)?;
        return load_locked(&directory);
    }
    if !private_file(&encrypted)? {
        return Ok(None);
    }
    read_encrypted(&directory).map(Some)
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
    let _lock = lock_directory(&directory)?;
    // Preserve an existing connection that cannot be authenticated and decoded,
    // whether it is the encrypted file or a not-yet-migrated legacy one.
    let encrypted = read_optional_file(&directory.join(CONNECTION), MAX_ENCRYPTED_BYTES)?;
    let legacy = read_optional_file(&directory.join(LEGACY_CONNECTION), MAX_BYTES)?;
    let key = if let Some(current) = &encrypted {
        let key = load_key(&directory)?;
        let _ = decrypt_account(current, &key)?;
        key
    } else {
        if let Some(current) = &legacy {
            // Validate the legacy connection before creating any key material.
            let _: AccountData = serde_json::from_slice(current).map_err(|_| unavailable())?;
        }
        get_or_create_key(&directory)?
    };
    let sealed = encrypt_account(data, &key)?;
    replace_file(&directory, &sealed)?;
    if legacy.is_some() {
        remove_legacy(&directory)?;
    }
    Ok(())
}

fn read_encrypted(directory: &Path) -> io::Result<AccountData> {
    let key = load_key(directory)?;
    let bytes = read_optional_file(&directory.join(CONNECTION), MAX_ENCRYPTED_BYTES)?
        .ok_or_else(unavailable)?;
    decrypt_account(&bytes, &key)
}

fn load_locked(directory: &Path) -> io::Result<Option<AccountData>> {
    let encrypted = read_optional_file(&directory.join(CONNECTION), MAX_ENCRYPTED_BYTES)?;
    let legacy = read_optional_file(&directory.join(LEGACY_CONNECTION), MAX_BYTES)?;
    match (encrypted, legacy) {
        (None, None) => Ok(None),
        (Some(bytes), legacy) => {
            let key = load_key(directory)?;
            let data = decrypt_account(&bytes, &key)?;
            if legacy.is_some() {
                // The encrypted copy is authoritative. Make its directory
                // entry durable before finishing the migration, in case the
                // previous attempt stopped between renaming it into place
                // and syncing the directory.
                sync_directory(directory)?;
                remove_legacy(directory)?;
            }
            Ok(Some(data))
        }
        (None, Some(bytes)) => {
            let data: AccountData = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
            let key = get_or_create_key(directory)?;
            let sealed = encrypt_account(&data, &key)?;
            replace_file(directory, &sealed)?;
            remove_legacy(directory)?;
            Ok(Some(data))
        }
    }
}

fn lock_directory(directory: &Path) -> io::Result<File> {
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
    Ok(lock)
}

fn get_or_create_key(directory: &Path) -> io::Result<LessSafeKey> {
    let path = directory.join(KEY_FILE);
    if private_file(&path)? {
        return load_key(directory);
    }
    let mut raw = Zeroizing::new([0_u8; KEY_BYTES]);
    getrandom::fill(raw.as_mut()).map_err(|_| unavailable())?;
    let mut staged = tempfile::NamedTempFile::new_in(directory)?;
    staged.write_all(&raw[..])?;
    staged.as_file().sync_all()?;
    match staged.persist_noclobber(&path) {
        Ok(_) => {}
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            return load_key(directory);
        }
        Err(error) => return Err(error.error),
    }
    sync_directory(directory)?;
    make_key(&raw[..])
}

fn load_key(directory: &Path) -> io::Result<LessSafeKey> {
    let bytes =
        read_optional_file(&directory.join(KEY_FILE), KEY_BYTES as u64)?.ok_or_else(unavailable)?;
    if bytes.len() != KEY_BYTES {
        return Err(unavailable());
    }
    make_key(&bytes)
}

fn make_key(bytes: &[u8]) -> io::Result<LessSafeKey> {
    UnboundKey::new(&AES_256_GCM, bytes)
        .map(LessSafeKey::new)
        .map_err(|_| unavailable())
}

fn encrypt_account(data: &AccountData, key: &LessSafeKey) -> io::Result<Vec<u8>> {
    let mut nonce = [0_u8; NONCE_LEN];
    getrandom::fill(&mut nonce).map_err(|_| unavailable())?;
    let mut bytes = Zeroizing::new(serde_json::to_vec(data).map_err(|_| unavailable())?);
    if bytes.len() as u64 > MAX_BYTES {
        return Err(unavailable());
    }
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::empty(),
        &mut *bytes,
    )
    .map_err(|_| unavailable())?;
    let mut result = DATA_HEADER.to_vec();
    result.extend_from_slice(&nonce);
    result.extend_from_slice(&bytes);
    Ok(result)
}

fn decrypt_account(bytes: &[u8], key: &LessSafeKey) -> io::Result<AccountData> {
    if !bytes.starts_with(DATA_HEADER)
        || bytes.len() < DATA_HEADER.len() + NONCE_LEN + AES_256_GCM.tag_len()
    {
        return Err(unavailable());
    }
    let split = DATA_HEADER.len() + NONCE_LEN;
    let nonce = Nonce::try_assume_unique_for_key(&bytes[DATA_HEADER.len()..split])
        .map_err(|_| unavailable())?;
    let mut sealed = Zeroizing::new(bytes[split..].to_vec());
    let decoded = key
        .open_in_place(nonce, Aad::empty(), &mut sealed)
        .map_err(|_| unavailable())?;
    serde_json::from_slice(decoded).map_err(|_| unavailable())
}

fn read_optional_file(path: &Path, limit: u64) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
    if !private_file(path)? {
        return Ok(None);
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let info = file.metadata()?;
    if !info.is_file() || info.permissions().mode() & 0o077 != 0 || !has_one_link(&file)? {
        return Err(unavailable());
    }
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(limit + 1).read_to_end(&mut *bytes)?;
    if bytes.len() as u64 > limit {
        return Err(unavailable());
    }
    Ok(Some(bytes))
}

fn replace_file(directory: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut staged = tempfile::NamedTempFile::new_in(directory)?;
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    staged
        .persist(directory.join(CONNECTION))
        .map_err(|error| error.error)?;
    // Make the directory entry durable before callers wipe any legacy file.
    sync_directory(directory)
}

fn sync_directory(directory: &Path) -> io::Result<()> {
    File::open(directory)?.sync_all()
}

fn remove_legacy(directory: &Path) -> io::Result<()> {
    let path = directory.join(LEGACY_CONNECTION);
    if !private_file(&path)? {
        return Err(unavailable());
    }
    // Overwrite the plaintext before unlinking it. O_NOFOLLOW keeps a path
    // swapped after validation from redirecting the wipe to another file.
    let mut file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)?;
    let info = file.metadata()?;
    if !info.is_file() || info.permissions().mode() & 0o077 != 0 || !has_one_link(&file)? {
        return Err(unavailable());
    }
    let len = file.metadata()?.len();
    if len > MAX_BYTES {
        return Err(unavailable());
    }
    file.write_all(&vec![0_u8; len as usize])?;
    file.sync_all()?;
    drop(file);
    fs::remove_file(path)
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
    use crate::codex_account::{Registration, Session};

    fn fixture() -> AccountData {
        let registration = Registration {
            client_id: "fixture-client".into(),
            subject: "fixture-subject".into(),
            email: None,
        };
        AccountData {
            host_id: "urn:uuid:00000000-0000-4000-8000-000000000000".into(),
            registration: Some(registration.clone()),
            session: Some(Session {
                registration,
                access_token: "fixture-access".into(),
                refresh_token: "fixture-refresh".into(),
                expires_at: 123_456_789,
            }),
        }
    }

    fn contains(bytes: &[u8], needle: &[u8]) -> bool {
        bytes.windows(needle.len()).any(|window| window == needle)
    }

    #[test]
    fn stores_account_data_encrypted_privately_and_rejects_exposed_or_corrupt_files() {
        let profile = tempfile::tempdir().unwrap();
        let account = profile.path().join("codex-account");
        fs::create_dir(&account).unwrap();
        fs::set_permissions(&account, fs::Permissions::from_mode(0o700)).unwrap();
        let data = fixture();
        assert!(load(profile.path()).unwrap().is_none());
        save(profile.path(), &data).unwrap();
        let directory = account.join(PRIVATE_ACCOUNT_DIRECTORY);
        let file = directory.join(CONNECTION);
        let key = directory.join(KEY_FILE);
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(key.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!directory.join(LEGACY_CONNECTION).exists());
        let stored = fs::read(&file).unwrap();
        assert!(stored.starts_with(DATA_HEADER));
        assert!(!contains(&stored, b"fixture-access"));
        assert!(!contains(&stored, b"fixture-refresh"));
        let loaded = load(profile.path()).unwrap().unwrap();
        assert_eq!(loaded.session.unwrap().refresh_token, "fixture-refresh");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(profile.path()).is_err());
        assert!(save(profile.path(), &data).is_err());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&file, b"corrupt").unwrap();
        assert!(save(profile.path(), &data).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"corrupt");
    }

    #[test]
    fn migrates_legacy_plaintext_connection_and_removes_it() {
        let profile = tempfile::tempdir().unwrap();
        let account = profile.path().join("codex-account");
        fs::create_dir(&account).unwrap();
        fs::set_permissions(&account, fs::Permissions::from_mode(0o700)).unwrap();
        let directory = account.join(PRIVATE_ACCOUNT_DIRECTORY);
        DirBuilder::new().mode(0o700).create(&directory).unwrap();
        let legacy = directory.join(LEGACY_CONNECTION);
        // A corrupt legacy connection is preserved, never overwritten.
        fs::write(&legacy, b"corrupt").unwrap();
        fs::set_permissions(&legacy, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load(profile.path()).is_err());
        assert!(save(profile.path(), &fixture()).is_err());
        assert_eq!(fs::read(&legacy).unwrap(), b"corrupt");
        // A valid legacy connection migrates on load and is removed.
        fs::write(&legacy, serde_json::to_vec(&fixture()).unwrap()).unwrap();
        fs::set_permissions(&legacy, fs::Permissions::from_mode(0o600)).unwrap();
        let loaded = load(profile.path()).unwrap().unwrap();
        assert_eq!(loaded.session.unwrap().access_token, "fixture-access");
        assert!(!legacy.exists());
        let stored = fs::read(directory.join(CONNECTION)).unwrap();
        assert!(stored.starts_with(DATA_HEADER));
        assert!(!contains(&stored, b"fixture-access"));
        assert!(!contains(&stored, b"fixture-refresh"));
        let loaded = load(profile.path()).unwrap().unwrap();
        assert_eq!(loaded.session.unwrap().refresh_token, "fixture-refresh");
    }
    #[test]
    fn migrates_a_legacy_connection_at_the_plaintext_size_limit() {
        let profile = tempfile::tempdir().unwrap();
        let account = profile.path().join("codex-account");
        DirBuilder::new().mode(0o700).create(&account).unwrap();
        let directory = account.join(PRIVATE_ACCOUNT_DIRECTORY);
        DirBuilder::new().mode(0o700).create(&directory).unwrap();
        let legacy = directory.join(LEGACY_CONNECTION);
        let mut data = fixture();
        let remaining = MAX_BYTES as usize - serde_json::to_vec(&data).unwrap().len();
        data.host_id.push_str(&"a".repeat(remaining));
        let bytes = serde_json::to_vec(&data).unwrap();
        assert_eq!(bytes.len() as u64, MAX_BYTES);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&legacy)
            .unwrap()
            .write_all(&bytes)
            .unwrap();
        assert_eq!(load(profile.path()).unwrap().unwrap().host_id, data.host_id);
        assert!(!legacy.exists());
        assert_eq!(load(profile.path()).unwrap().unwrap().host_id, data.host_id);
    }
}
