//! OS credential-store wrapping for the Unix Codex account encryption key
//! (RF-046).
//!
//! The account tokens stay AES-256-GCM encrypted at rest. This module owns
//! only the *key* lifecycle: resolving the 32-byte key from either the legacy
//! separate key file (RF-034 fallback, owner-only 0600), from an OS backend
//! (macOS Keychain / Linux Secret Service), or creating a fresh one, and
//! migrating a file-held key into the OS backend. Migration is the safety
//! critical part and is therefore backend/file-store agnostic so it can be
//! proven on Windows CI with in-memory fakes:
//!
//! * a key file is removed only after the wrapped copy has been stored and
//!   re-loaded byte-for-byte equal (re-save + re-load verification);
//! * re-running migration on an already wrapped key is a no-op;
//! * if the OS backend is unavailable (headless CI, locked session) and a
//!   key file exists, the file key is used exactly as RF-034 behaved —
//!   sign-in never breaks and tokens are never written in plaintext;
//! * if the key exists only in the OS backend, an unavailable backend or a
//!   missing entry is an error rather than silently minting a new key that
//!   would orphan the encrypted connection.
//!
//! The on-disk reference (`connection.keyref` on Unix) contains no key
//! material: it names the backend and the random per-profile id under which
//! the backend stores the key.

use std::io;
use zeroize::Zeroizing;

pub(super) const KEY_BYTES: usize = 32;

/// The OS credential store is not reachable right now (no session bus,
/// locked keychain/collection, user cancelled a prompt, ...). Callers with a
/// fallback key file degrade to it; callers with no other copy fail instead
/// of minting a replacement key.
#[derive(Debug)]
pub(super) struct BackendUnavailable;

pub(super) trait OsKeyBackend {
    /// Stable, discoverable backend name persisted in the wrapped-key
    /// reference, e.g. `macos-keychain` or `linux-secret-service`.
    fn backend_name(&self) -> &'static str;
    /// Load the key stored under `id`. `Ok(None)` means the backend answered
    /// and holds no entry for `id`.
    fn load(&self, id: &str) -> Result<Option<Zeroizing<Vec<u8>>>, BackendUnavailable>;
    /// Create or replace the key stored under `id`.
    fn store(&self, id: &str, key: &[u8]) -> Result<(), BackendUnavailable>;
}

/// File-side key material for one private profile directory. Implemented on
/// Unix over the guarded 0600 files; faked in memory by tests.
pub(super) trait KeyFiles {
    fn file_key(&mut self) -> io::Result<Option<Zeroizing<Vec<u8>>>>;
    fn wrapped_ref(&mut self) -> io::Result<Option<WrappedKeyRef>>;
    fn write_file_key(&mut self, key: &[u8]) -> io::Result<()>;
    fn write_wrapped_ref(&mut self, wrapped_ref: &WrappedKeyRef) -> io::Result<()>;
    /// Overwrite the standalone key file with zeros, then unlink it. Must
    /// only be called after the wrapped copy verified (see module docs).
    fn remove_file_key(&mut self) -> io::Result<()>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WrappedKeyRef {
    pub(super) backend: String,
    pub(super) id: String,
}

impl WrappedKeyRef {
    pub(super) fn new(backend: &str, id: String) -> Self {
        Self {
            backend: backend.to_owned(),
            id,
        }
    }

    pub(super) fn render(&self) -> String {
        format!("{}:{}", self.backend, self.id)
    }

    pub(super) fn parse(text: &str) -> Option<Self> {
        let (backend, id) = text.trim().split_once(':')?;
        if backend.is_empty()
            || id.is_empty()
            || backend
                .bytes()
                .any(|byte| byte.is_ascii_whitespace() || byte == 0)
            || id
                .bytes()
                .any(|byte| byte.is_ascii_whitespace() || byte == 0)
        {
            return None;
        }
        Some(Self {
            backend: backend.to_owned(),
            id: id.to_owned(),
        })
    }
}

#[derive(Debug)]
pub(super) enum ResolveError {
    /// No usable key exists, or the only copy is behind an unavailable
    /// backend. Never resolved by minting a new key over an existing
    /// encrypted connection.
    Unavailable,
    // Read by the Unix storage mapping; unread on Windows, where only the
    // orchestrator tests compile this module.
    #[allow(dead_code)]
    Io(io::Error),
}

impl From<io::Error> for ResolveError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

fn verified_store<B: OsKeyBackend + ?Sized>(backend: &B, id: &str, key: &[u8]) -> bool {
    backend.store(id, key).is_ok()
        && matches!(backend.load(id), Ok(Some(loaded)) if loaded.as_slice() == key)
}

/// Store `key` under `id`, verify by re-loading, persist the wrapped-key
/// reference, and only then remove the standalone key file. Any failure
/// leaves the file (and any previous reference) untouched so the caller can
/// keep using the file key exactly as before migration was attempted.
fn migrate<F: KeyFiles + ?Sized, B: OsKeyBackend + ?Sized>(
    files: &mut F,
    backend: &B,
    id: &str,
    key: &[u8],
) -> Result<bool, ResolveError> {
    if !verified_store(backend, id, key) {
        return Ok(false);
    }
    let wrapped_ref = WrappedKeyRef::new(backend.backend_name(), id.to_owned());
    if files.write_wrapped_ref(&wrapped_ref).is_err() {
        return Ok(false);
    }
    Ok(files.remove_file_key().is_ok())
}

/// A generated key is 32 random bytes, so an all-zero file can only be the
/// residue of an interrupted wipe (or external tampering), never a key this
/// code minted.
fn is_zeroed_key(key: &[u8]) -> bool {
    !key.is_empty() && key.iter().all(|byte| *byte == 0)
}

fn fresh_id() -> Result<String, ResolveError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| ResolveError::Unavailable)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Resolve the key for an existing encrypted connection (or a legacy
/// plaintext connection about to be encrypted): wrapped copy when usable,
/// file copy otherwise, migrating the file copy opportunistically. Returns
/// `Unavailable` when no usable copy exists — callers must not mint a new
/// key in that state, because it would orphan the existing ciphertext.
pub(super) fn load_existing_key<F: KeyFiles + ?Sized, B: OsKeyBackend + ?Sized>(
    files: &mut F,
    backend: &B,
) -> Result<Zeroizing<Vec<u8>>, ResolveError> {
    let file_key = files.file_key()?;
    let wrapped_ref = files.wrapped_ref()?;
    match wrapped_ref {
        Some(wrapped_ref) if wrapped_ref.backend == backend.backend_name() => {
            match backend.load(&wrapped_ref.id) {
                Ok(Some(wrapped))
                    if wrapped.len() == KEY_BYTES && file_key.as_deref() == Some(&*wrapped) =>
                {
                    // Both copies present and equal: finish an interrupted
                    // migration. Removal is best-effort; if it fails the
                    // equal file copy is harmless and the next run retries.
                    let _ = files.remove_file_key();
                    Ok(wrapped)
                }
                Ok(Some(wrapped)) if wrapped.len() == KEY_BYTES => match &file_key {
                    // The wrapped entry holds a different key. While the
                    // file copy exists it is authoritative for this
                    // connection: re-wrap it (overwriting the stray entry),
                    // then use the file key either way — unless the file is
                    // all zeros, the residue of an interrupted wipe, which
                    // must never overwrite the verified wrapped copy.
                    Some(file_key) if is_zeroed_key(file_key) => {
                        let _ = files.remove_file_key();
                        Ok(wrapped)
                    }
                    Some(file_key) => {
                        let _ = migrate(files, backend, &wrapped_ref.id, file_key);
                        Ok(file_key.clone())
                    }
                    None => Ok(wrapped),
                },
                // Missing entry, garbled length, or unavailable backend.
                Ok(_) | Err(BackendUnavailable) => match &file_key {
                    Some(file_key) if is_zeroed_key(file_key) => {
                        let _ = files.remove_file_key();
                        Err(ResolveError::Unavailable)
                    }
                    Some(file_key) => {
                        // Heal a missing/garbled entry from the file copy;
                        // tolerant fallback while the backend is down. The
                        // file is removed only if healing verifies.
                        let _ = migrate(files, backend, &wrapped_ref.id, file_key);
                        Ok(file_key.clone())
                    }
                    None => Err(ResolveError::Unavailable),
                },
            }
        }
        Some(_foreign_backend) => match &file_key {
            Some(file_key) if is_zeroed_key(file_key) => {
                let _ = files.remove_file_key();
                Err(ResolveError::Unavailable)
            }
            // The wrapped copy lives in another OS's store (e.g. a profile
            // directory moved between macOS and Linux): unusable here, but
            // the file copy can be migrated into this backend.
            Some(file_key) => {
                let id = fresh_id()?;
                let _ = migrate(files, backend, &id, file_key);
                Ok(file_key.clone())
            }
            None => Err(ResolveError::Unavailable),
        },
        None => match &file_key {
            Some(file_key) if is_zeroed_key(file_key) => {
                let _ = files.remove_file_key();
                Err(ResolveError::Unavailable)
            }
            Some(file_key) => {
                // RF-034 state: try to wrap the existing file key; on any
                // backend failure keep using the file exactly as before.
                let id = fresh_id()?;
                let _ = migrate(files, backend, &id, file_key);
                Ok(file_key.clone())
            }
            None => Err(ResolveError::Unavailable),
        },
    }
}

/// Resolve the existing key if there is one, otherwise create a new key:
/// wrapped in the OS backend when it verifies, in the separate owner-only
/// key file when it does not. Never replaces an existing wrapped-only key.
pub(super) fn get_or_create_key<F: KeyFiles + ?Sized, B: OsKeyBackend + ?Sized>(
    files: &mut F,
    backend: &B,
) -> Result<Zeroizing<Vec<u8>>, ResolveError> {
    if files.file_key()?.is_some() || files.wrapped_ref()?.is_some() {
        return load_existing_key(files, backend);
    }
    let mut raw = Zeroizing::new(vec![0_u8; KEY_BYTES]);
    getrandom::fill(raw.as_mut()).map_err(|_| ResolveError::Unavailable)?;
    let id = fresh_id()?;
    if verified_store(backend, &id, &raw[..]) {
        let wrapped_ref = WrappedKeyRef::new(backend.backend_name(), id);
        if files.write_wrapped_ref(&wrapped_ref).is_ok() {
            return Ok(raw);
        }
        // The reference could not be persisted: fall through and keep the
        // key in the file store instead of stranding it in the backend.
    }
    files.write_file_key(&raw[..])?;
    Ok(raw)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{collections::HashMap, sync::Mutex};

    /// In-memory backend. `stores` is what a real OS store would hold; the
    /// `corrupts` backend flips a byte on store so the re-load verification
    /// in `verified_store` must fail.
    #[derive(Default)]
    pub(crate) struct FakeBackend {
        stores: Mutex<HashMap<String, Vec<u8>>>,
        mode: FakeMode,
    }

    #[derive(Clone, Copy, Default)]
    enum FakeMode {
        #[default]
        Available,
        Unavailable,
        Corrupts,
    }

    impl FakeBackend {
        pub(crate) fn available() -> Self {
            Self::default()
        }

        pub(crate) fn unavailable() -> Self {
            Self {
                mode: FakeMode::Unavailable,
                ..Self::default()
            }
        }

        pub(crate) fn corrupting() -> Self {
            Self {
                mode: FakeMode::Corrupts,
                ..Self::default()
            }
        }

        pub(crate) fn entry(&self, id: &str) -> Option<Vec<u8>> {
            self.stores.lock().unwrap().get(id).cloned()
        }

        pub(crate) fn seed(&self, id: &str, key: &[u8]) {
            self.stores
                .lock()
                .unwrap()
                .insert(id.to_owned(), key.to_vec());
        }
    }

    impl OsKeyBackend for FakeBackend {
        fn backend_name(&self) -> &'static str {
            "fake-os-store"
        }

        fn load(&self, id: &str) -> Result<Option<Zeroizing<Vec<u8>>>, BackendUnavailable> {
            match self.mode {
                FakeMode::Unavailable => Err(BackendUnavailable),
                _ => Ok(self
                    .stores
                    .lock()
                    .unwrap()
                    .get(id)
                    .map(|key| Zeroizing::new(key.clone()))),
            }
        }

        fn store(&self, id: &str, key: &[u8]) -> Result<(), BackendUnavailable> {
            match self.mode {
                FakeMode::Unavailable => Err(BackendUnavailable),
                FakeMode::Available => {
                    self.stores
                        .lock()
                        .unwrap()
                        .insert(id.to_owned(), key.to_vec());
                    Ok(())
                }
                FakeMode::Corrupts => {
                    let mut corrupted = key.to_vec();
                    corrupted[0] ^= 0xff;
                    self.stores.lock().unwrap().insert(id.to_owned(), corrupted);
                    Ok(())
                }
            }
        }
    }

    #[derive(Default)]
    pub(crate) struct FakeFiles {
        pub(crate) file_key: Option<Zeroizing<Vec<u8>>>,
        pub(crate) wrapped_ref: Option<WrappedKeyRef>,
        pub(crate) remove_calls: usize,
    }

    impl FakeFiles {
        pub(crate) fn with_file_key(key: [u8; KEY_BYTES]) -> Self {
            Self {
                file_key: Some(Zeroizing::new(key.to_vec())),
                ..Self::default()
            }
        }
    }

    impl KeyFiles for FakeFiles {
        fn file_key(&mut self) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
            Ok(self.file_key.clone())
        }

        fn wrapped_ref(&mut self) -> io::Result<Option<WrappedKeyRef>> {
            Ok(self.wrapped_ref.clone())
        }

        fn write_file_key(&mut self, key: &[u8]) -> io::Result<()> {
            self.file_key = Some(Zeroizing::new(key.to_vec()));
            Ok(())
        }

        fn write_wrapped_ref(&mut self, wrapped_ref: &WrappedKeyRef) -> io::Result<()> {
            self.wrapped_ref = Some(wrapped_ref.clone());
            Ok(())
        }

        fn remove_file_key(&mut self) -> io::Result<()> {
            self.remove_calls += 1;
            self.file_key = None;
            Ok(())
        }
    }

    fn key(byte: u8) -> [u8; KEY_BYTES] {
        [byte; KEY_BYTES]
    }

    #[test]
    fn wrapped_ref_round_trips_and_rejects_garbage() {
        let wrapped_ref = WrappedKeyRef::new("macos-keychain", "abc123".into());
        assert_eq!(
            WrappedKeyRef::parse(&wrapped_ref.render()),
            Some(wrapped_ref)
        );
        assert!(WrappedKeyRef::parse("macos-keychain:abc123\n").is_some());
        for garbage in ["", "nocolon", ":id", "backend:", "backend:has space", "b:"] {
            assert_eq!(WrappedKeyRef::parse(garbage), None, "{garbage:?}");
        }
    }

    #[test]
    fn migrates_file_key_to_wrapped_store_and_removes_file_only_after_verify() {
        let backend = FakeBackend::available();
        let mut files = FakeFiles::with_file_key(key(7));
        let resolved = load_existing_key(&mut files, &backend).unwrap();
        assert_eq!(&*resolved, &key(7));
        assert!(
            files.file_key.is_none(),
            "verified wrap must remove the file"
        );
        assert_eq!(files.remove_calls, 1);
        let wrapped_ref = files.wrapped_ref.clone().expect("reference persisted");
        assert_eq!(wrapped_ref.backend, "fake-os-store");
        assert_eq!(backend.entry(&wrapped_ref.id).unwrap(), key(7));

        // Re-running migration is a no-op: same key, no second removal.
        let resolved = load_existing_key(&mut files, &backend).unwrap();
        assert_eq!(&*resolved, &key(7));
        assert_eq!(files.remove_calls, 1);
        assert_eq!(files.wrapped_ref, Some(wrapped_ref));
    }

    #[test]
    fn unavailable_backend_falls_back_to_the_file_key_without_wrapping() {
        let backend = FakeBackend::unavailable();
        let mut files = FakeFiles::with_file_key(key(9));
        let resolved = load_existing_key(&mut files, &backend).unwrap();
        assert_eq!(&*resolved, &key(9));
        assert!(
            files.file_key.is_some(),
            "fallback must keep the RF-034 file"
        );
        assert!(files.wrapped_ref.is_none());
        assert_eq!(files.remove_calls, 0);
    }

    #[test]
    fn failed_verification_keeps_the_file_key_and_writes_no_reference() {
        let backend = FakeBackend::corrupting();
        let mut files = FakeFiles::with_file_key(key(11));
        let resolved = load_existing_key(&mut files, &backend).unwrap();
        assert_eq!(&*resolved, &key(11), "sign-in must not break on a bad wrap");
        assert!(files.file_key.is_some(), "file removed only after verify");
        assert!(files.wrapped_ref.is_none());
        assert_eq!(files.remove_calls, 0);
    }

    #[test]
    fn equal_file_and_wrapped_copies_complete_an_interrupted_migration() {
        let backend = FakeBackend::available();
        backend.seed("id-1", &key(13));
        let mut files = FakeFiles::with_file_key(key(13));
        files.wrapped_ref = Some(WrappedKeyRef::new("fake-os-store", "id-1".into()));
        let resolved = load_existing_key(&mut files, &backend).unwrap();
        assert_eq!(&*resolved, &key(13));
        assert!(files.file_key.is_none());
        assert_eq!(files.remove_calls, 1);
    }

    #[test]
    fn mismatched_wrapped_entry_is_overwritten_from_the_authoritative_file() {
        let backend = FakeBackend::available();
        backend.seed("id-1", &key(99));
        let mut files = FakeFiles::with_file_key(key(17));
        files.wrapped_ref = Some(WrappedKeyRef::new("fake-os-store", "id-1".into()));
        let resolved = load_existing_key(&mut files, &backend).unwrap();
        assert_eq!(&*resolved, &key(17));
        assert!(files.file_key.is_none());
        assert_eq!(backend.entry("id-1").unwrap(), key(17));
    }

    #[test]
    fn zeroed_file_key_never_overwrites_the_verified_wrapped_entry() {
        // Regression (sol-loop S1): an interrupted wipe can leave an
        // all-zero key file beside the verified wrapped copy. Re-wrapping
        // it would orphan the ciphertext, so the wrapped key wins.
        let backend = FakeBackend::available();
        backend.seed("id-1", &key(29));
        let mut files = FakeFiles::with_file_key(key(0));
        files.wrapped_ref = Some(WrappedKeyRef::new("fake-os-store", "id-1".into()));
        let resolved = load_existing_key(&mut files, &backend).unwrap();
        assert_eq!(&*resolved, &key(29));
        assert!(files.file_key.is_none(), "zeroed residue must be removed");
        assert_eq!(backend.entry("id-1").unwrap(), key(29));
    }

    #[test]
    fn zeroed_file_key_is_never_migrated_in_fallback_branches() {
        // Missing entry with matching backend ref.
        let backend = FakeBackend::available();
        let mut files = FakeFiles::with_file_key(key(0));
        files.wrapped_ref = Some(WrappedKeyRef::new("fake-os-store", "id-1".into()));
        assert!(matches!(
            load_existing_key(&mut files, &backend),
            Err(ResolveError::Unavailable)
        ));
        assert!(files.file_key.is_none(), "zeroed residue must be removed");
        assert!(backend.entry("id-1").is_none());

        // Wrong-length entry with matching backend ref.
        let backend = FakeBackend::available();
        backend.seed("id-1", b"short");
        let mut files = FakeFiles::with_file_key(key(0));
        files.wrapped_ref = Some(WrappedKeyRef::new("fake-os-store", "id-1".into()));
        assert!(matches!(
            load_existing_key(&mut files, &backend),
            Err(ResolveError::Unavailable)
        ));
        assert!(files.file_key.is_none(), "zeroed residue must be removed");
        assert_eq!(backend.entry("id-1").as_deref(), Some(&b"short"[..]));

        // Unavailable backend.
        let backend = FakeBackend::unavailable();
        let mut files = FakeFiles::with_file_key(key(0));
        files.wrapped_ref = Some(WrappedKeyRef::new("fake-os-store", "id-1".into()));
        assert!(matches!(
            load_existing_key(&mut files, &backend),
            Err(ResolveError::Unavailable)
        ));
        assert!(files.file_key.is_none(), "zeroed residue must be removed");

        // Foreign backend reference.
        let backend = FakeBackend::available();
        let mut files = FakeFiles::with_file_key(key(0));
        files.wrapped_ref = Some(WrappedKeyRef::new("macos-keychain", "elsewhere".into()));
        assert!(matches!(
            load_existing_key(&mut files, &backend),
            Err(ResolveError::Unavailable)
        ));
        assert!(files.file_key.is_none(), "zeroed residue must be removed");
        assert_eq!(
            files.wrapped_ref.as_ref().map(|r| r.backend.as_str()),
            Some("macos-keychain")
        );

        // No wrapped reference (RF-034 file-only state).
        let backend = FakeBackend::available();
        let mut files = FakeFiles::with_file_key(key(0));
        assert!(matches!(
            load_existing_key(&mut files, &backend),
            Err(ResolveError::Unavailable)
        ));
        assert!(files.file_key.is_none(), "zeroed residue must be removed");
        assert!(files.wrapped_ref.is_none());
    }

    #[test]
    fn wrapped_only_key_never_falls_back_to_a_fresh_key() {
        let mut files = FakeFiles {
            wrapped_ref: Some(WrappedKeyRef::new("fake-os-store", "gone".into())),
            ..FakeFiles::default()
        };
        // Backend reachable but entry deleted.
        assert!(matches!(
            load_existing_key(&mut files, &FakeBackend::available()),
            Err(ResolveError::Unavailable)
        ));
        assert!(matches!(
            get_or_create_key(&mut files, &FakeBackend::available()),
            Err(ResolveError::Unavailable)
        ));
        // Backend unreachable.
        assert!(matches!(
            load_existing_key(&mut files, &FakeBackend::unavailable()),
            Err(ResolveError::Unavailable)
        ));
        assert!(files.file_key.is_none(), "must not mint a replacement key");
    }

    #[test]
    fn missing_wrapped_entry_heals_from_the_file_key() {
        let backend = FakeBackend::available();
        let mut files = FakeFiles::with_file_key(key(19));
        files.wrapped_ref = Some(WrappedKeyRef::new("fake-os-store", "id-9".into()));
        let resolved = load_existing_key(&mut files, &backend).unwrap();
        assert_eq!(&*resolved, &key(19));
        assert!(files.file_key.is_none());
        assert_eq!(backend.entry("id-9").unwrap(), key(19));
    }

    #[test]
    fn foreign_backend_reference_uses_the_file_and_rewraps_locally() {
        let backend = FakeBackend::available();
        let mut files = FakeFiles::with_file_key(key(23));
        files.wrapped_ref = Some(WrappedKeyRef::new("macos-keychain", "elsewhere".into()));
        let resolved = load_existing_key(&mut files, &backend).unwrap();
        assert_eq!(&*resolved, &key(23));
        assert!(files.file_key.is_none());
        let wrapped_ref = files.wrapped_ref.expect("reference persisted");
        assert_eq!(wrapped_ref.backend, "fake-os-store");
        assert_eq!(backend.entry(&wrapped_ref.id).unwrap(), key(23));

        let mut files = FakeFiles {
            wrapped_ref: Some(WrappedKeyRef::new("macos-keychain", "elsewhere".into())),
            ..FakeFiles::default()
        };
        assert!(matches!(
            load_existing_key(&mut files, &backend),
            Err(ResolveError::Unavailable)
        ));
    }

    #[test]
    fn get_or_create_wraps_a_new_key_when_the_backend_verifies() {
        let backend = FakeBackend::available();
        let mut files = FakeFiles::default();
        let created = get_or_create_key(&mut files, &backend).unwrap();
        assert_eq!(created.len(), KEY_BYTES);
        assert!(files.file_key.is_none());
        let wrapped_ref = files.wrapped_ref.expect("reference persisted");
        assert_eq!(
            backend.entry(&wrapped_ref.id).unwrap().as_slice(),
            &*created
        );
    }

    #[test]
    fn get_or_create_falls_back_to_a_file_key_when_the_backend_is_unavailable() {
        let backend = FakeBackend::unavailable();
        let mut files = FakeFiles::default();
        let created = get_or_create_key(&mut files, &backend).unwrap();
        assert_eq!(created.len(), KEY_BYTES);
        assert_eq!(files.file_key.as_deref(), Some(&*created));
        assert!(files.wrapped_ref.is_none());
        // And the file key resolves again under the unavailable backend.
        assert_eq!(
            &*load_existing_key(&mut files, &backend).unwrap(),
            &*created
        );
    }
}
