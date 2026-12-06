//! Retention policies for data that would otherwise grow without bound
//! (RF-043). Every policy constant lives here so the library, the views
//! that surface counts to the user, and the tests all agree on the numbers.
//!
//! - Version history: each project keeps its newest
//!   [`VERSION_HISTORY_LIMIT`] snapshots. Older versions are pruned when a
//!   new snapshot is published, except the latest version (always kept)
//!   and any version still referenced by an interrupted-restore journal
//!   or a retained cleanup stage. Retention work pauses entirely while a
//!   restore journal is active, and is best-effort: it never fails the
//!   snapshot that triggered it.
//! - Orphan snapshot archives: a `{id}.zip` with no `{id}.json` manifest
//!   is garbage-collected only when it is strictly older than the newest
//!   manifest in the same folder *and* at least
//!   [`ORPHAN_ARCHIVE_MIN_AGE`] old. The age grace covers a concurrent
//!   publisher that wrote its archive before another publisher's
//!   manifest landed but has not persisted its own manifest yet; a
//!   project with no manifests at all preserves everything.
//! - Deleted entries: files and folders in `.refract-trash` expire after
//!   [`DELETED_RETENTION`], the same rule deleted projects already used.
//!   Records without a deletion timestamp (legacy) never expire.

use chrono::TimeDelta;

/// Newest snapshots kept per project. Referenced recovery versions are
/// kept in addition to this count; see `versions.rs`.
pub const VERSION_HISTORY_LIMIT: usize = 50;

/// How long deleted projects and deleted files/folders are restorable.
pub const DELETED_RETENTION: TimeDelta = TimeDelta::days(30);

/// Minimum age before a manifestless snapshot archive may be collected,
/// on top of the older-than-newest-manifest guard. Publish windows are
/// milliseconds; a minute of grace makes collection safe against
/// concurrent publishers while still cleaning crash leaks promptly.
pub const ORPHAN_ARCHIVE_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(60);
