//! Secure at-rest storage for the Google Drive refresh token.
//!
//! The token is isolated from the Codex account store: on Windows it is a
//! DPAPI-protected `profile/drive/token.bin`; on macOS it is a Keychain
//! generic password under the `app.refract.desktop.drive` service; on Linux
//! it is a Secret Service item. A non-secret `profile/drive/token.lock`
//! serializes refresh and disconnect across threads and processes.
//!
//! The OS credential facilities are the only storage backends. When one is
//! unreachable (headless Linux, locked Keychain/collection) the operation
//! fails with a fixed message instead of writing the refresh token in
//! plaintext.

#[cfg(any(target_os = "macos", target_os = "linux", test))]
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

pub(super) const DIRECTORY: &str = "drive";
pub(super) const LOCK_FILE: &str = "token.lock";
pub(super) const MAX_SECRET: u64 = 64 * 1024;
#[cfg(any(target_os = "macos", target_os = "linux", test))]
const MARKER_FILE: &str = "credential-store";

pub(super) fn load(profile: &Path) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if !has_marker(profile)? {
        return Ok(None);
    }
    platform::load(profile)
}

pub(super) fn save(profile: &Path, secret: &[u8]) -> io::Result<()> {
    if secret.len() as u64 > MAX_SECRET {
        return Err(unavailable());
    }
    // Create the marker first so an interruption after storing a credential
    // cannot leave an unreachable OS entry. It contains no credential data.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    create_marker(profile)?;
    platform::save(profile, secret)
}

pub(super) fn delete(profile: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        if !has_marker(profile)? {
            return Ok(());
        }
        platform::delete(profile)?;
        std::fs::remove_file(profile.join(DIRECTORY).join(MARKER_FILE))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    platform::delete(profile)
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn has_marker(profile: &Path) -> io::Result<bool> {
    let directory = profile.join(DIRECTORY);
    match directory.symlink_metadata() {
        Ok(info) if info.is_dir() && !is_link(&info) => {}
        Ok(_) => return Err(unavailable()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    match directory.join(MARKER_FILE).symlink_metadata() {
        Ok(info) if info.is_file() && !is_link(&info) => Ok(true),
        Ok(_) => Err(unavailable()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn create_marker(profile: &Path) -> io::Result<()> {
    let directory = ensure_directory(profile)?;
    let path = directory.join(MARKER_FILE);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(file) => file.sync_all(),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && has_marker(profile)? => {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Take the per-profile renewal/disconnect lock. Dropping the returned file
/// releases it.
pub(super) fn lock(profile: &Path) -> io::Result<File> {
    let directory = ensure_directory(profile)?;
    let path = directory.join(LOCK_FILE);
    match path.symlink_metadata() {
        Ok(info) if info.is_file() && !is_link(&info) => {}
        Ok(_) => return Err(unavailable()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    if !crate::project_management::has_one_link(&file)? {
        return Err(unavailable());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata()?.permissions().mode() & 0o077 != 0 {
            return Err(unavailable());
        }
    }
    file.lock()?;
    Ok(file)
}

fn ensure_directory(profile: &Path) -> io::Result<PathBuf> {
    let directory = profile.join(DIRECTORY);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        match builder.create(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let info = directory.symlink_metadata()?;
        if !info.is_dir() || is_link(&info) || info.permissions().mode() & 0o077 != 0 {
            return Err(unavailable());
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(&directory)?;
        let info = directory.symlink_metadata()?;
        if !info.is_dir() || is_link(&info) {
            return Err(unavailable());
        }
    }
    Ok(directory)
}

#[cfg(windows)]
fn is_link(info: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    info.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
        != 0
}

#[cfg(not(windows))]
fn is_link(info: &std::fs::Metadata) -> bool {
    info.file_type().is_symlink()
}

/// Stable per-profile identity for OS credential entries. It is a digest, so
/// the profile path itself never appears in a Keychain/Secret Service label.
#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn profile_id(profile: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"refract-google-drive-v1");
    hasher.update(profile.as_os_str().as_encoded_bytes());
    hasher
        .finalize()
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn unavailable() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Secure storage is unavailable for Google Drive.",
    )
}

#[cfg(windows)]
mod platform {
    use super::{DIRECTORY, MAX_SECRET, ensure_directory, is_link, unavailable};
    use std::{
        fs::{self, File, OpenOptions},
        io::{self, Read, Write},
        path::Path,
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
    };
    use zeroize::Zeroizing;

    const TOKEN_FILE: &str = "token.bin";
    const DATA_HEADER: &[u8] = b"DPAPI";
    const MAX_PROTECTED: u64 = MAX_SECRET + DATA_HEADER.len() as u64 + 1024;

    pub(super) fn load(profile: &Path) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        let directory = profile.join(DIRECTORY);
        match directory.symlink_metadata() {
            Ok(info) if info.is_dir() && !is_link(&info) => {}
            Ok(_) => return Err(unavailable()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let Some(bytes) = read_optional(&directory.join(TOKEN_FILE), MAX_PROTECTED)? else {
            return Ok(None);
        };
        let protected = bytes.strip_prefix(DATA_HEADER).ok_or_else(unavailable)?;
        dpapi(protected, false).map(Some)
    }

    pub(super) fn save(profile: &Path, secret: &[u8]) -> io::Result<()> {
        let directory = ensure_directory(profile)?;
        let path = directory.join(TOKEN_FILE);
        match path.symlink_metadata() {
            Ok(info) if info.is_file() && !is_link(&info) => {}
            Ok(_) => return Err(unavailable()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let protected = dpapi(secret, true)?;
        let mut bytes = DATA_HEADER.to_vec();
        bytes.extend_from_slice(&protected);
        let mut staged = tempfile::NamedTempFile::new_in(&directory)?;
        staged.write_all(&bytes)?;
        staged.as_file().sync_all()?;
        staged.persist(path).map_err(|error| error.error)?;
        Ok(())
    }

    pub(super) fn delete(profile: &Path) -> io::Result<()> {
        let directory = profile.join(DIRECTORY);
        match directory.symlink_metadata() {
            Ok(info) if info.is_dir() && !is_link(&info) => {}
            Ok(_) => return Err(unavailable()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
        let path = directory.join(TOKEN_FILE);
        match path.symlink_metadata() {
            Ok(info) if info.is_file() && !is_link(&info) => {}
            Ok(_) => return Err(unavailable()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
        let mut file = OpenOptions::new().write(true).open(&path)?;
        if !crate::project_management::has_one_link(&file)? {
            return Err(unavailable());
        }
        let len = file.metadata()?.len();
        if len > MAX_PROTECTED {
            return Err(unavailable());
        }
        file.write_all(&vec![0_u8; len as usize])?;
        file.sync_all()?;
        drop(file);
        fs::remove_file(path)
    }

    fn read_optional(path: &Path, limit: u64) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        match path.symlink_metadata() {
            Ok(info) if info.is_file() && !is_link(&info) && info.len() <= limit => {}
            Ok(_) => return Err(unavailable()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let file = File::open(path)?;
        if !crate::project_management::has_one_link(&file)? {
            return Err(unavailable());
        }
        let mut bytes = Zeroizing::new(Vec::new());
        file.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(unavailable());
        }
        Ok(Some(bytes))
    }

    fn dpapi(bytes: &[u8], encrypt: bool) -> io::Result<Zeroizing<Vec<u8>>> {
        let mut input = Zeroizing::new(bytes.to_vec());
        let input = CRYPT_INTEGER_BLOB {
            cbData: input.len().try_into().map_err(|_| unavailable())?,
            pbData: input.as_mut_ptr(),
        };
        let mut output = CRYPT_INTEGER_BLOB::default();
        // DPAPI accepts only this buffer and is explicitly forbidden from
        // showing UI.
        let success = unsafe {
            if encrypt {
                CryptProtectData(
                    &input,
                    ptr::null(),
                    ptr::null(),
                    ptr::null(),
                    ptr::null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            } else {
                CryptUnprotectData(
                    &input,
                    ptr::null_mut(),
                    ptr::null(),
                    ptr::null(),
                    ptr::null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            }
        };
        if success == 0 || output.pbData.is_null() {
            return Err(unavailable());
        }
        // DPAPI owns this allocation until LocalFree. Erase it before
        // releasing it.
        let decoded = unsafe {
            let buffer = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
            let decoded = Zeroizing::new(buffer.to_vec());
            buffer.fill(0);
            LocalFree(output.pbData.cast());
            decoded
        };
        Ok(decoded)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{MAX_SECRET, profile_id, unavailable};
    use objc2_core_foundation::{
        CFData, CFDictionary, CFRetained, CFString, CFType, kCFBooleanTrue,
    };
    use objc2_security::{
        SecItemAdd, SecItemCopyMatching, SecItemDelete, SecItemUpdate, errSecItemNotFound,
        errSecSuccess, kSecAttrAccount, kSecAttrService, kSecClass, kSecClassGenericPassword,
        kSecReturnData, kSecValueData,
    };
    use std::{io, path::Path, ptr};
    use zeroize::Zeroizing;

    /// Distinct from the Codex account service (`app.refract.desktop`).
    const SERVICE: &str = "app.refract.desktop.drive";

    pub(super) fn load(profile: &Path) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        let account = CFString::from_str(&profile_id(profile));
        let service = CFString::from_str(SERVICE);
        // SAFETY: Reading immutable constants exported by Core Foundation and
        // the Security framework.
        let (true_value, class_key, service_key, account_key, return_key, generic) = unsafe {
            (
                kCFBooleanTrue,
                kSecClass,
                kSecAttrService,
                kSecAttrAccount,
                kSecReturnData,
                kSecClassGenericPassword,
            )
        };
        let true_value = true_value.ok_or_else(unavailable)?;
        let query = CFDictionary::<CFString, CFType>::from_slices(
            &[class_key, service_key, account_key, return_key],
            &[generic, &service, &account, true_value],
        );
        let mut result = ptr::null();
        // SAFETY: The query maps Security attribute keys to CF values, and
        // `result` is a valid out-pointer.
        let status = unsafe { SecItemCopyMatching(query.as_opaque(), &mut result) };
        if status == errSecItemNotFound {
            return Ok(None);
        }
        if status != errSecSuccess {
            return Err(unavailable());
        }
        let result = ptr::NonNull::new(result.cast_mut()).ok_or_else(unavailable)?;
        // SAFETY: SecItemCopyMatching follows the Create rule, so we own this
        // reference. With only kSecReturnData requested the result is CFData.
        let result = unsafe { CFRetained::from_raw(result) }
            .downcast::<CFData>()
            .map_err(|_| unavailable())?;
        if result.len() as u64 > MAX_SECRET {
            return Err(unavailable());
        }
        Ok(Some(Zeroizing::new(result.to_vec())))
    }

    pub(super) fn save(profile: &Path, secret: &[u8]) -> io::Result<()> {
        let account = CFString::from_str(&profile_id(profile));
        let service = CFString::from_str(SERVICE);
        let password = CFData::from_bytes(secret);
        // SAFETY: Reading immutable constants exported by the Security
        // framework.
        let (class_key, service_key, account_key, data_key, generic) = unsafe {
            (
                kSecClass,
                kSecAttrService,
                kSecAttrAccount,
                kSecValueData,
                kSecClassGenericPassword,
            )
        };
        let query = CFDictionary::<CFString, CFType>::from_slices(
            &[class_key, service_key, account_key],
            &[generic, &service, &account],
        );
        let attributes = CFDictionary::<CFString, CFType>::from_slices(&[data_key], &[&password]);
        // SAFETY: Both dictionaries map Security attribute keys to CF values
        // of the expected types.
        let mut status = unsafe { SecItemUpdate(query.as_opaque(), attributes.as_opaque()) };
        if status == errSecItemNotFound {
            let attributes = CFDictionary::<CFString, CFType>::from_slices(
                &[class_key, service_key, account_key, data_key],
                &[generic, &service, &account, &password],
            );
            // SAFETY: The dictionary maps Security attribute keys to CF
            // values, and a null result pointer asks Security not to return
            // the new item.
            status = unsafe { SecItemAdd(attributes.as_opaque(), ptr::null_mut()) };
        }
        if status == errSecSuccess {
            Ok(())
        } else {
            Err(unavailable())
        }
    }

    pub(super) fn delete(profile: &Path) -> io::Result<()> {
        let account = CFString::from_str(&profile_id(profile));
        let service = CFString::from_str(SERVICE);
        // SAFETY: Reading immutable constants exported by the Security
        // framework.
        let (class_key, service_key, account_key, generic) = unsafe {
            (
                kSecClass,
                kSecAttrService,
                kSecAttrAccount,
                kSecClassGenericPassword,
            )
        };
        let query = CFDictionary::<CFString, CFType>::from_slices(
            &[class_key, service_key, account_key],
            &[generic, &service, &account],
        );
        // SAFETY: The query maps Security attribute keys to CF values.
        let status = unsafe { SecItemDelete(query.as_opaque()) };
        if status == errSecSuccess || status == errSecItemNotFound {
            Ok(())
        } else {
            Err(unavailable())
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{MAX_SECRET, profile_id, unavailable};
    use secret_service::{EncryptionType, blocking::SecretService};
    use std::{collections::HashMap, io, path::Path};
    use zeroize::Zeroizing;

    const ATTRIBUTE: &str = "refract-drive-account";
    const LABEL: &str = "Refract Google Drive token";

    fn connect() -> io::Result<SecretService<'static>> {
        SecretService::connect(EncryptionType::Dh).map_err(|_| unavailable())
    }

    pub(super) fn load(profile: &Path) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        let service = connect()?;
        let id = profile_id(profile);
        let attributes = HashMap::from([(ATTRIBUTE, id.as_str())]);
        let found = service
            .search_items(attributes)
            .map_err(|_| unavailable())?;
        let Some(item) = found.unlocked.first().or(found.locked.first()) else {
            return Ok(None);
        };
        // Locked items prompt through the desktop unlock agent when one is
        // running; without a session this errors and becomes unavailable.
        item.unlock().map_err(|_| unavailable())?;
        let secret = item.get_secret().map_err(|_| unavailable())?;
        if secret.len() as u64 > MAX_SECRET {
            return Err(unavailable());
        }
        Ok(Some(Zeroizing::new(secret)))
    }

    pub(super) fn save(profile: &Path, secret: &[u8]) -> io::Result<()> {
        let service = connect()?;
        // Only the default collection: `get_any_collection` may fall back to
        // session-scoped storage that does not outlive this bus session.
        let collection = service
            .get_default_collection()
            .map_err(|_| unavailable())?;
        if collection.is_locked().map_err(|_| unavailable())? {
            collection.unlock().map_err(|_| unavailable())?;
        }
        let id = profile_id(profile);
        let attributes = HashMap::from([(ATTRIBUTE, id.as_str())]);
        collection
            .create_item(LABEL, attributes, secret, true, "application/octet-stream")
            .map_err(|_| unavailable())?;
        Ok(())
    }

    pub(super) fn delete(profile: &Path) -> io::Result<()> {
        let service = connect()?;
        let id = profile_id(profile);
        let attributes = HashMap::from([(ATTRIBUTE, id.as_str())]);
        let found = service
            .search_items(attributes)
            .map_err(|_| unavailable())?;
        for item in found.unlocked.iter().chain(found.locked.iter()) {
            if item.is_locked().map_err(|_| unavailable())? {
                item.unlock().map_err(|_| unavailable())?;
            }
            item.delete().map_err(|_| unavailable())?;
        }
        Ok(())
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod platform {
    use super::unavailable;
    use std::{io, path::Path};
    use zeroize::Zeroizing;

    pub(super) fn load(_: &Path) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        Err(unavailable())
    }

    pub(super) fn save(_: &Path, _: &[u8]) -> io::Result<()> {
        Err(unavailable())
    }

    pub(super) fn delete(_: &Path) -> io::Result<()> {
        Err(unavailable())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_identity_is_stable_per_profile() {
        let first = profile_id(Path::new("profiles/one"));
        assert_eq!(first, profile_id(Path::new("profiles/one")));
        assert_ne!(first, profile_id(Path::new("profiles/two")));
        assert_eq!(first.len(), 32);
        assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    #[test]
    fn marker_is_profile_local_and_contains_no_secret() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        assert!(!has_marker(first.path()).unwrap());
        create_marker(first.path()).unwrap();
        create_marker(first.path()).unwrap();
        assert!(has_marker(first.path()).unwrap());
        assert!(!has_marker(second.path()).unwrap());
        assert!(
            std::fs::read(first.path().join(DIRECTORY).join(MARKER_FILE))
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn untouched_profile_does_not_require_a_credential_store() {
        let profile = tempfile::tempdir().unwrap();
        assert!(load(profile.path()).unwrap().is_none());
        delete(profile.path()).unwrap();
        assert!(!profile.path().join(DIRECTORY).exists());
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_token_file_round_trips_without_plaintext_and_stays_out_of_codex() {
        use std::fs;
        let profile = tempfile::tempdir().unwrap();
        let secret: &[u8] = b"fixture-refresh-token";
        assert!(load(profile.path()).unwrap().is_none());
        save(profile.path(), secret).unwrap();
        let path = profile.path().join(DIRECTORY).join("token.bin");
        let raw = fs::read(&path).unwrap();
        assert!(raw.starts_with(b"DPAPI"));
        assert!(!raw.windows(secret.len()).any(|window| window == secret));
        assert!(!profile.path().join("codex-account").exists());
        assert_eq!(&*load(profile.path()).unwrap().unwrap(), secret);
        delete(profile.path()).unwrap();
        assert!(load(profile.path()).unwrap().is_none());
        assert!(!path.exists());
    }

    #[cfg(windows)]
    #[test]
    fn corrupt_token_file_is_an_error_not_a_silent_disconnect() {
        use std::fs;
        let profile = tempfile::tempdir().unwrap();
        save(profile.path(), b"fixture").unwrap();
        let path = profile.path().join(DIRECTORY).join("token.bin");
        fs::write(&path, b"not-dpapi").unwrap();
        assert!(load(profile.path()).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn disconnect_only_removes_the_selected_profile() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        save(first.path(), b"first").unwrap();
        save(second.path(), b"second").unwrap();
        crate::drive::auth::disconnect(first.path()).unwrap();
        assert!(load(first.path()).unwrap().is_none());
        assert_eq!(
            &*load(second.path()).unwrap().unwrap(),
            b"second".as_slice()
        );
    }

    #[cfg(unix)]
    #[test]
    fn lock_creates_owner_only_storage_and_releases_on_drop() {
        use std::os::unix::fs::PermissionsExt;
        let profile = tempfile::tempdir().unwrap();
        let guard = lock(profile.path()).unwrap();
        let directory = profile.path().join(DIRECTORY);
        let path = directory.join(LOCK_FILE);
        assert_eq!(
            directory.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        drop(guard);
        // A second lock after the first drops must succeed.
        drop(lock(profile.path()).unwrap());
    }
}
