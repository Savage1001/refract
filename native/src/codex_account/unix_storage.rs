use super::{
    AccountData,
    key_wrap::{
        KeyFiles, OsKeyBackend, ResolveError, WrappedKeyRef,
        get_or_create_key as resolve_or_create_key, load_existing_key,
    },
};
use crate::{codex_connection::PRIVATE_ACCOUNT_DIRECTORY, project_management::has_one_link};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};
use zeroize::Zeroizing;

// Unix credential storage (RF-034 + RF-046): tokens are encrypted with a
// random AES-256-GCM key using the same `v10` framing as Windows
// `connection.bin`, so tokens never appear in plaintext at rest. The raw key
// is wrapped by the OS credential store — the macOS Keychain on macOS and
// the Linux Secret Service (`org.freedesktop.secrets`) on Linux — when one
// is reachable, leaving only a non-secret wrapped-key reference
// (`connection.keyref`) in the private directory. When no OS store is
// reachable (headless CI, locked session) the key falls back to the RF-034
// separate 0600 key file in the same 0700 private directory, and migrates
// into the OS store on a later run once the wrapped copy verifies. See
// `key_wrap` for the migration state machine.
const CONNECTION: &str = "connection.bin";
const LEGACY_CONNECTION: &str = "connection.json";
const KEY_FILE: &str = "connection.key";
const KEY_REF_FILE: &str = "connection.keyref";
const DATA_HEADER: &[u8] = b"v10";
const KEY_BYTES: usize = 32;
const MAX_BYTES: u64 = 1024 * 1024;
const MAX_ENCRYPTED_BYTES: u64 = MAX_BYTES + (DATA_HEADER.len() + NONCE_LEN + 16) as u64;

pub(super) fn load(profile: &Path) -> io::Result<Option<AccountData>> {
    load_with(profile, &system_backend())
}

fn load_with<B: OsKeyBackend>(profile: &Path, backend: &B) -> io::Result<Option<AccountData>> {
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
    // runs under the same lock as save(). The same applies to key wrapping:
    // while a standalone key file exists, resolving the key may migrate it
    // into the OS store and remove it, so take the lock. A wrapped-only
    // profile (reference present, key file gone) is read lock-free.
    if private_file(&legacy)? || private_file(&directory.join(KEY_FILE))? {
        let _lock = lock_directory(&directory)?;
        return load_locked(&directory, backend);
    }
    if !private_file(&encrypted)? {
        return Ok(None);
    }
    read_encrypted(&directory, backend).map(Some)
}

pub(super) fn save(profile: &Path, data: &AccountData) -> io::Result<()> {
    save_with(profile, data, &system_backend())
}

fn save_with<B: OsKeyBackend>(profile: &Path, data: &AccountData, backend: &B) -> io::Result<()> {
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
        let key = load_key(&directory, backend)?;
        let _ = decrypt_account(current, &key)?;
        key
    } else {
        if let Some(current) = &legacy {
            // Validate the legacy connection before creating any key material.
            let _: AccountData = serde_json::from_slice(current).map_err(|_| unavailable())?;
        }
        get_or_create_key(&directory, backend)?
    };
    let sealed = encrypt_account(data, &key)?;
    replace_file(&directory, &sealed)?;
    if legacy.is_some() {
        remove_legacy(&directory)?;
    }
    Ok(())
}

fn read_encrypted<B: OsKeyBackend>(directory: &Path, backend: &B) -> io::Result<AccountData> {
    let key = load_key(directory, backend)?;
    let bytes = read_optional_file(&directory.join(CONNECTION), MAX_ENCRYPTED_BYTES)?
        .ok_or_else(unavailable)?;
    decrypt_account(&bytes, &key)
}

fn load_locked<B: OsKeyBackend>(directory: &Path, backend: &B) -> io::Result<Option<AccountData>> {
    let encrypted = read_optional_file(&directory.join(CONNECTION), MAX_ENCRYPTED_BYTES)?;
    let legacy = read_optional_file(&directory.join(LEGACY_CONNECTION), MAX_BYTES)?;
    match (encrypted, legacy) {
        (None, None) => Ok(None),
        (Some(bytes), legacy) => {
            let key = load_key(directory, backend)?;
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
            let key = get_or_create_key(directory, backend)?;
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

fn get_or_create_key<B: OsKeyBackend>(directory: &Path, backend: &B) -> io::Result<LessSafeKey> {
    let mut files = UnixKeyFiles { directory };
    let key = resolve_or_create_key(&mut files, backend).map_err(map_resolve_error)?;
    make_key(&key)
}

fn load_key<B: OsKeyBackend>(directory: &Path, backend: &B) -> io::Result<LessSafeKey> {
    let mut files = UnixKeyFiles { directory };
    let key = load_existing_key(&mut files, backend).map_err(map_resolve_error)?;
    make_key(&key)
}

fn map_resolve_error(error: ResolveError) -> io::Error {
    match error {
        ResolveError::Unavailable => unavailable(),
        ResolveError::Io(error) => error,
    }
}

/// The Unix `KeyFiles` implementation over the guarded private-directory
/// files. Every read goes through `read_optional_file` (regular file, 0600,
/// single link, `O_NOFOLLOW`) and every write is staged, synced, renamed
/// into place, and directory-synced, mirroring the existing connection
/// writes.
struct UnixKeyFiles<'a> {
    directory: &'a Path,
}

impl KeyFiles for UnixKeyFiles<'_> {
    fn file_key(&mut self) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        let bytes = match read_optional_file(&self.directory.join(KEY_FILE), KEY_BYTES as u64)? {
            Some(bytes) => bytes,
            None => return Ok(None),
        };
        if bytes.len() != KEY_BYTES {
            return Err(unavailable());
        }
        Ok(Some(bytes))
    }

    fn wrapped_ref(&mut self) -> io::Result<Option<WrappedKeyRef>> {
        let Some(bytes) = read_optional_file(&self.directory.join(KEY_REF_FILE), 256)? else {
            return Ok(None);
        };
        let text = std::str::from_utf8(&bytes).map_err(|_| unavailable())?;
        WrappedKeyRef::parse(text).map(Some).ok_or_else(unavailable)
    }

    fn write_file_key(&mut self, key: &[u8]) -> io::Result<()> {
        let path = self.directory.join(KEY_FILE);
        let mut staged = tempfile::NamedTempFile::new_in(self.directory)?;
        staged.write_all(key)?;
        staged.as_file().sync_all()?;
        match staged.persist_noclobber(&path) {
            Ok(_) => {}
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                // A key file raced in before ours (callers hold the
                // directory lock, so this is defensive only): fail rather
                // than overwrite it; a retry loads the raced-in key.
                return Err(error.error);
            }
            Err(error) => return Err(error.error),
        }
        sync_directory(self.directory)
    }

    fn write_wrapped_ref(&mut self, wrapped_ref: &WrappedKeyRef) -> io::Result<()> {
        let mut staged = tempfile::NamedTempFile::new_in(self.directory)?;
        staged.write_all(wrapped_ref.render().as_bytes())?;
        staged.write_all(b"\n")?;
        staged.as_file().sync_all()?;
        staged
            .persist(self.directory.join(KEY_REF_FILE))
            .map_err(|error| error.error)?;
        sync_directory(self.directory)
    }

    fn remove_file_key(&mut self) -> io::Result<()> {
        wipe_key_file(self.directory)?;
        // No structured logging surface exists yet (RF-039 may add one);
        // this one-time transition is the discoverable log line. It fires
        // only after the wrapped copy verified and the file was removed.
        eprintln!(
            "Codex account encryption key wrapped with the OS credential store; \
             removed the separate key file."
        );
        Ok(())
    }
}

/// Remove the standalone key file, then overwrite its (now unlinked) inode
/// with zeros through the still-open fd. Unlike `remove_legacy`, the order
/// matters here: a zeroed-but-present key file would later be mistaken for
/// the authoritative key.
fn wipe_key_file(directory: &Path) -> io::Result<()> {
    let path = directory.join(KEY_FILE);
    if !private_file(&path)? {
        return Err(unavailable());
    }
    // O_NOFOLLOW keeps a path swapped after validation from redirecting the
    // wipe to another file.
    let mut file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)?;
    let info = file.metadata()?;
    if !info.is_file() || info.permissions().mode() & 0o077 != 0 || !has_one_link(&file)? {
        return Err(unavailable());
    }
    let len = file.metadata()?.len();
    if len != KEY_BYTES as u64 {
        return Err(unavailable());
    }
    // Unlink before zeroing, while the validated fd is still open: a crash
    // in between then leaves either the intact file or no file, never a
    // zeroed key file beside the wrapped copy (which the next load could
    // mistake for the authoritative key and re-wrap over the good entry).
    fs::remove_file(path)?;
    file.write_all(&vec![0_u8; len as usize])?;
    file.sync_all()?;
    drop(file);
    sync_directory(directory)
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

/// The OS credential backend used by `load`/`save`. Its name is the active
/// backend discoverable in code (and persisted in `connection.keyref`):
/// `macos-keychain` on macOS, `linux-secret-service` on Linux, and
/// `key-file` on any other Unix, where only the RF-034 file fallback exists.
fn system_backend() -> SystemBackend {
    SystemBackend
}

struct SystemBackend;

#[cfg(target_os = "macos")]
impl OsKeyBackend for SystemBackend {
    fn backend_name(&self) -> &'static str {
        "macos-keychain"
    }

    fn load(
        &self,
        id: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, super::key_wrap::BackendUnavailable> {
        macos_keychain::load(id)
    }

    fn store(&self, id: &str, key: &[u8]) -> Result<(), super::key_wrap::BackendUnavailable> {
        macos_keychain::store(id, key)
    }
}

#[cfg(target_os = "linux")]
impl OsKeyBackend for SystemBackend {
    fn backend_name(&self) -> &'static str {
        "linux-secret-service"
    }

    fn load(
        &self,
        id: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, super::key_wrap::BackendUnavailable> {
        linux_secret_service::load(id)
    }

    fn store(&self, id: &str, key: &[u8]) -> Result<(), super::key_wrap::BackendUnavailable> {
        linux_secret_service::store(id, key)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl OsKeyBackend for SystemBackend {
    fn backend_name(&self) -> &'static str {
        "key-file"
    }

    fn load(
        &self,
        _id: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, super::key_wrap::BackendUnavailable> {
        Err(super::key_wrap::BackendUnavailable)
    }

    fn store(&self, _id: &str, _key: &[u8]) -> Result<(), super::key_wrap::BackendUnavailable> {
        Err(super::key_wrap::BackendUnavailable)
    }
}

/// macOS Keychain via the Security framework (`SecItem` generic passwords),
/// following the same pattern as Zed's `gpui_apple` keychain code: queries
/// are `CFDictionary<CFString, CFType>` mapping Security attribute keys to
/// values, updates fall back to adds on `errSecItemNotFound`, and every
/// non-success status is treated as "backend unavailable" so callers fall
/// back to the key file instead of breaking sign-in.
#[cfg(target_os = "macos")]
mod macos_keychain {
    use super::super::key_wrap::BackendUnavailable;
    use objc2_core_foundation::{
        CFData, CFDictionary, CFRetained, CFString, CFType, kCFBooleanTrue,
    };
    use objc2_security::{
        SecItemAdd, SecItemCopyMatching, SecItemUpdate, errSecItemNotFound, errSecSuccess,
        kSecAttrAccount, kSecAttrService, kSecClass, kSecClassGenericPassword, kSecReturnData,
        kSecValueData,
    };
    use std::ptr;
    use zeroize::Zeroizing;

    /// Bundle identifier also used by the packaged macOS app.
    const SERVICE: &str = "app.refract.desktop";

    pub(super) fn load(id: &str) -> Result<Option<Zeroizing<Vec<u8>>>, BackendUnavailable> {
        let service = CFString::from_str(SERVICE);
        let account = CFString::from_str(id);
        // SAFETY: Reading immutable constants exported by Core Foundation and
        // the Security framework.
        let (true_value, class_key, service_key, account_key, return_data_key, generic_password) = unsafe {
            (
                kCFBooleanTrue,
                kSecClass,
                kSecAttrService,
                kSecAttrAccount,
                kSecReturnData,
                kSecClassGenericPassword,
            )
        };
        let true_value = true_value.ok_or(BackendUnavailable)?;
        let query = CFDictionary::<CFString, CFType>::from_slices(
            &[class_key, service_key, account_key, return_data_key],
            &[generic_password, &service, &account, true_value],
        );
        let mut result = ptr::null();
        // SAFETY: The query maps Security attribute keys to CF values, and
        // `result` is a valid out-pointer.
        let status = unsafe { SecItemCopyMatching(query.as_opaque(), &mut result) };
        if status == errSecItemNotFound {
            return Ok(None);
        }
        if status != errSecSuccess {
            return Err(BackendUnavailable);
        }
        let result = ptr::NonNull::new(result.cast_mut()).ok_or(BackendUnavailable)?;
        // SAFETY: SecItemCopyMatching follows the Create rule, so we own
        // this reference. With only kSecReturnData requested the result is
        // the item's CFData.
        let result = unsafe { CFRetained::from_raw(result) }
            .downcast::<CFData>()
            .map_err(|_| BackendUnavailable)?;
        Ok(Some(Zeroizing::new(result.to_vec())))
    }

    pub(super) fn store(id: &str, key: &[u8]) -> Result<(), BackendUnavailable> {
        let service = CFString::from_str(SERVICE);
        let account = CFString::from_str(id);
        let password = CFData::from_bytes(key);
        // SAFETY: Reading immutable constants exported by the Security
        // framework.
        let (class_key, service_key, account_key, data_key, generic_password) = unsafe {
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
            &[generic_password, &service, &account],
        );
        let attributes = CFDictionary::<CFString, CFType>::from_slices(&[data_key], &[&password]);
        // SAFETY: Both dictionaries map Security attribute keys to CF
        // values of the expected types.
        let mut status = unsafe { SecItemUpdate(query.as_opaque(), attributes.as_opaque()) };
        if status == errSecItemNotFound {
            let attributes = CFDictionary::<CFString, CFType>::from_slices(
                &[class_key, service_key, account_key, data_key],
                &[generic_password, &service, &account, &password],
            );
            // SAFETY: The dictionary maps Security attribute keys to CF
            // values, and a null result pointer asks Security not to
            // return the new item.
            status = unsafe { SecItemAdd(attributes.as_opaque(), ptr::null_mut()) };
        }
        if status == errSecSuccess {
            Ok(())
        } else {
            Err(BackendUnavailable)
        }
    }
}

/// Linux Secret Service (`org.freedesktop.secrets`, as implemented by
/// GNOME Keyring / KWallet) via the `secret-service` crate's blocking API.
/// `EncryptionType::Dh` negotiates an encrypted session so the key is never
/// plaintext on even the local session bus. Any failure — no session bus in
/// headless CI, no service, locked collection without an unlock agent — is
/// "backend unavailable" and callers fall back to the key file.
#[cfg(target_os = "linux")]
mod linux_secret_service {
    use super::super::key_wrap::BackendUnavailable;
    use secret_service::{EncryptionType, blocking::SecretService};
    use std::collections::HashMap;
    use zeroize::Zeroizing;

    const KEY_ID_ATTRIBUTE: &str = "refract-account-key-id";
    const LABEL: &str = "Refract Codex account key";

    fn connect() -> Result<SecretService<'static>, BackendUnavailable> {
        SecretService::connect(EncryptionType::Dh).map_err(|_| BackendUnavailable)
    }

    pub(super) fn load(id: &str) -> Result<Option<Zeroizing<Vec<u8>>>, BackendUnavailable> {
        let service = connect()?;
        let attributes = HashMap::from([(KEY_ID_ATTRIBUTE, id)]);
        let found = service
            .search_items(attributes)
            .map_err(|_| BackendUnavailable)?;
        let Some(item) = found.unlocked.first().or(found.locked.first()) else {
            return Ok(None);
        };
        // Locked items prompt through the desktop unlock agent when one is
        // running; without a session this errors and becomes Unavailable.
        item.unlock().map_err(|_| BackendUnavailable)?;
        let secret = item.get_secret().map_err(|_| BackendUnavailable)?;
        Ok(Some(Zeroizing::new(secret)))
    }

    pub(super) fn store(id: &str, key: &[u8]) -> Result<(), BackendUnavailable> {
        let service = connect()?;
        // Only the default collection: `get_any_collection` may fall back
        // to session-scoped storage that does not outlive this bus session.
        // A missing default maps to unavailable -> RF-034 file fallback.
        let collection = service
            .get_default_collection()
            .map_err(|_| BackendUnavailable)?;
        if collection.is_locked().map_err(|_| BackendUnavailable)? {
            collection.unlock().map_err(|_| BackendUnavailable)?;
        }
        let attributes = HashMap::from([(KEY_ID_ATTRIBUTE, id)]);
        collection
            .create_item(LABEL, attributes, key, true, "application/octet-stream")
            .map_err(|_| BackendUnavailable)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex_account::{Registration, Session, key_wrap::tests::FakeBackend};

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
        assert!(
            load_with(profile.path(), &FakeBackend::unavailable())
                .unwrap()
                .is_none()
        );
        save_with(profile.path(), &data, &FakeBackend::unavailable()).unwrap();
        let directory = account.join(PRIVATE_ACCOUNT_DIRECTORY);
        let file = directory.join(CONNECTION);
        let key = directory.join(KEY_FILE);
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(key.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!directory.join(KEY_REF_FILE).exists());
        assert!(!directory.join(LEGACY_CONNECTION).exists());
        let stored = fs::read(&file).unwrap();
        assert!(stored.starts_with(DATA_HEADER));
        assert!(!contains(&stored, b"fixture-access"));
        assert!(!contains(&stored, b"fixture-refresh"));
        let loaded = load_with(profile.path(), &FakeBackend::unavailable())
            .unwrap()
            .unwrap();
        assert_eq!(loaded.session.unwrap().refresh_token, "fixture-refresh");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_with(profile.path(), &FakeBackend::unavailable()).is_err());
        assert!(save_with(profile.path(), &data, &FakeBackend::unavailable()).is_err());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&file, b"corrupt").unwrap();
        assert!(save_with(profile.path(), &data, &FakeBackend::unavailable()).is_err());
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
        assert!(load_with(profile.path(), &FakeBackend::unavailable()).is_err());
        assert!(save_with(profile.path(), &fixture(), &FakeBackend::unavailable()).is_err());
        assert_eq!(fs::read(&legacy).unwrap(), b"corrupt");
        // A valid legacy connection migrates on load and is removed.
        fs::write(&legacy, serde_json::to_vec(&fixture()).unwrap()).unwrap();
        fs::set_permissions(&legacy, fs::Permissions::from_mode(0o600)).unwrap();
        let loaded = load_with(profile.path(), &FakeBackend::unavailable())
            .unwrap()
            .unwrap();
        assert_eq!(loaded.session.unwrap().access_token, "fixture-access");
        assert!(!legacy.exists());
        let stored = fs::read(directory.join(CONNECTION)).unwrap();
        assert!(stored.starts_with(DATA_HEADER));
        assert!(!contains(&stored, b"fixture-access"));
        assert!(!contains(&stored, b"fixture-refresh"));
        let loaded = load_with(profile.path(), &FakeBackend::unavailable())
            .unwrap()
            .unwrap();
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
        assert_eq!(
            load_with(profile.path(), &FakeBackend::unavailable())
                .unwrap()
                .unwrap()
                .host_id,
            data.host_id
        );
        assert!(!legacy.exists());
        assert_eq!(
            load_with(profile.path(), &FakeBackend::unavailable())
                .unwrap()
                .unwrap()
                .host_id,
            data.host_id
        );
    }

    fn profile_with_account() -> (tempfile::TempDir, std::path::PathBuf) {
        let profile = tempfile::tempdir().unwrap();
        let account = profile.path().join("codex-account");
        fs::create_dir(&account).unwrap();
        fs::set_permissions(&account, fs::Permissions::from_mode(0o700)).unwrap();
        let directory = account.join(PRIVATE_ACCOUNT_DIRECTORY);
        (profile, directory)
    }

    #[test]
    fn migrates_a_key_file_store_to_the_wrapped_store_idempotently() {
        let (profile, directory) = profile_with_account();
        // RF-034 state: separate key file, no reference.
        save_with(profile.path(), &fixture(), &FakeBackend::unavailable()).unwrap();
        assert!(directory.join(KEY_FILE).exists());
        assert!(!directory.join(KEY_REF_FILE).exists());

        // The next load with a reachable backend migrates the key.
        let backend = FakeBackend::available();
        let loaded = load_with(profile.path(), &backend).unwrap().unwrap();
        assert_eq!(loaded.session.unwrap().refresh_token, "fixture-refresh");
        assert!(
            !directory.join(KEY_FILE).exists(),
            "file gone only after verify"
        );
        let key_ref_path = directory.join(KEY_REF_FILE);
        assert_eq!(
            key_ref_path.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        let reference = fs::read_to_string(&key_ref_path).unwrap();
        let parsed = WrappedKeyRef::parse(&reference).expect("persisted reference");
        assert_eq!(parsed.backend, "fake-os-store");
        assert_eq!(
            backend.entry(&parsed.id).expect("wrapped key").len(),
            KEY_BYTES
        );
        let stored = fs::read(directory.join(CONNECTION)).unwrap();
        assert!(!contains(&stored, b"fixture-access"));
        assert!(!contains(&stored, b"fixture-refresh"));
        assert!(!contains(reference.as_bytes(), b"fixture-access"));

        // Re-running migration is a no-op, and saves keep working wrapped.
        let loaded = load_with(profile.path(), &backend).unwrap().unwrap();
        assert_eq!(loaded.session.unwrap().access_token, "fixture-access");
        assert_eq!(fs::read_to_string(&key_ref_path).unwrap(), reference);
        let mut updated = fixture();
        updated.host_id = "urn:uuid:00000000-0000-4000-8000-000000000001".into();
        save_with(profile.path(), &updated, &backend).unwrap();
        assert!(!directory.join(KEY_FILE).exists());
        assert_eq!(
            load_with(profile.path(), &backend)
                .unwrap()
                .unwrap()
                .host_id,
            updated.host_id
        );
    }

    #[test]
    fn creates_a_wrapped_store_directly_when_the_backend_is_available() {
        let (profile, directory) = profile_with_account();
        let backend = FakeBackend::available();
        save_with(profile.path(), &fixture(), &backend).unwrap();
        assert!(!directory.join(KEY_FILE).exists());
        assert!(directory.join(KEY_REF_FILE).exists());
        let stored = fs::read(directory.join(CONNECTION)).unwrap();
        assert!(stored.starts_with(DATA_HEADER));
        assert!(!contains(&stored, b"fixture-access"));
        assert!(!contains(&stored, b"fixture-refresh"));
        let loaded = load_with(profile.path(), &backend).unwrap().unwrap();
        assert_eq!(loaded.session.unwrap().refresh_token, "fixture-refresh");
    }

    #[test]
    fn keeps_the_key_file_when_wrapped_verification_fails() {
        let (profile, directory) = profile_with_account();
        save_with(profile.path(), &fixture(), &FakeBackend::unavailable()).unwrap();
        // A backend that corrupts the stored key must not lose the file
        // copy, and sign-in keeps working from it.
        let loaded = load_with(profile.path(), &FakeBackend::corrupting())
            .unwrap()
            .unwrap();
        assert_eq!(loaded.session.unwrap().access_token, "fixture-access");
        assert!(directory.join(KEY_FILE).exists());
        assert!(!directory.join(KEY_REF_FILE).exists());
    }

    #[test]
    fn fallback_round_trips_without_plaintext_when_no_backend_is_reachable() {
        let (profile, directory) = profile_with_account();
        // Headless/locked: backend always unavailable.
        save_with(profile.path(), &fixture(), &FakeBackend::unavailable()).unwrap();
        assert!(directory.join(KEY_FILE).exists());
        assert!(!directory.join(KEY_REF_FILE).exists());
        for name in [CONNECTION, KEY_FILE] {
            let bytes = fs::read(directory.join(name)).unwrap();
            assert!(!contains(&bytes, b"fixture-access"), "{name} holds a token");
            assert!(
                !contains(&bytes, b"fixture-refresh"),
                "{name} holds a token"
            );
        }
        let loaded = load_with(profile.path(), &FakeBackend::unavailable())
            .unwrap()
            .unwrap();
        assert_eq!(loaded.session.unwrap().refresh_token, "fixture-refresh");
    }

    #[test]
    fn refuses_to_overwrite_an_undecryptable_wrapped_connection() {
        let (profile, directory) = profile_with_account();
        let backend = FakeBackend::available();
        save_with(profile.path(), &fixture(), &backend).unwrap();
        assert!(!directory.join(KEY_FILE).exists());
        let file = directory.join(CONNECTION);
        fs::write(&file, b"corrupt").unwrap();
        assert!(load_with(profile.path(), &backend).is_err());
        assert!(save_with(profile.path(), &fixture(), &backend).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"corrupt");
        assert!(
            !directory.join(KEY_FILE).exists(),
            "refusal must not mint a replacement key file"
        );
    }

    #[test]
    fn a_zeroed_key_file_residue_never_overwrites_the_wrapped_key() {
        let (profile, directory) = profile_with_account();
        let backend = FakeBackend::available();
        save_with(profile.path(), &fixture(), &backend).unwrap();
        assert!(!directory.join(KEY_FILE).exists());
        // Simulate the residue an interrupted wipe could leave: a present,
        // zero-filled key file next to the verified wrapped copy.
        let residue = directory.join(KEY_FILE);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&residue)
            .unwrap()
            .write_all(&[0_u8; KEY_BYTES])
            .unwrap();
        let loaded = load_with(profile.path(), &backend).unwrap().unwrap();
        assert_eq!(loaded.session.unwrap().refresh_token, "fixture-refresh");
        assert!(!residue.exists(), "residue removed, wrapped key kept");
        let loaded = load_with(profile.path(), &backend).unwrap().unwrap();
        assert_eq!(loaded.session.unwrap().access_token, "fixture-access");
    }

    #[test]
    fn wrapped_only_store_errors_instead_of_falling_back_to_a_new_key() {
        let (profile, directory) = profile_with_account();
        let backend = FakeBackend::available();
        save_with(profile.path(), &fixture(), &backend).unwrap();
        // Wrapped-only + unreachable backend: no copy to fall back to, and
        // minting a new key would orphan the encrypted connection.
        assert!(load_with(profile.path(), &FakeBackend::unavailable()).is_err());
        assert!(save_with(profile.path(), &fixture(), &FakeBackend::unavailable()).is_err());
        assert!(!directory.join(KEY_FILE).exists());
        let loaded = load_with(profile.path(), &backend).unwrap().unwrap();
        assert_eq!(loaded.session.unwrap().refresh_token, "fixture-refresh");
    }
}
