use super::{Library, Navigation};

/// Which write-lane participants gate an operation. One `busy` query over the
/// task/draft fields replaces the former per-lane hand-enumerated predicates
/// (`*_writes_ready`, `*_writes_idle`) and their inline guards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WriteLane(u16);

impl WriteLane {
    const SAVE_TASK: Self = Self(1 << 0);
    const BUILD_TASK: Self = Self(1 << 1);
    const SNAPSHOT_TASK: Self = Self(1 << 2);
    const RESTORE_TASK: Self = Self(1 << 3);
    const COMMENT_WRITE_TASK: Self = Self(1 << 4);
    const ENTRY_WRITE_TASK: Self = Self(1 << 5);
    const PROJECT_RENAME_TASK: Self = Self(1 << 6);
    const SYNC_TASK: Self = Self(1 << 7);
    const SAVE_QUEUE: Self = Self(1 << 8);
    const DISCARD_PROMPT: Self = Self(1 << 9);
    /// Drafts and dialogs that start a new user-confirmed write.
    const DRAFTS: Self = Self(1 << 10);

    /// Entry writes may start: nothing is saving, restoring, syncing,
    /// renaming, snapshotting, or awaiting a discard decision.
    pub(crate) const ENTRY_READY: Self = Self(
        Self::SAVE_TASK.0
            | Self::SYNC_TASK.0
            | Self::RESTORE_TASK.0
            | Self::COMMENT_WRITE_TASK.0
            | Self::PROJECT_RENAME_TASK.0
            | Self::ENTRY_WRITE_TASK.0
            | Self::SAVE_QUEUE.0
            | Self::SNAPSHOT_TASK.0
            | Self::DISCARD_PROMPT.0,
    );
    /// Entry writes are idle: the entry lane is ready and no draft or dialog
    /// that would begin a new entry write is open.
    pub(crate) const ENTRY_IDLE: Self = Self(Self::ENTRY_READY.0 | Self::DRAFTS.0);
    /// Project writes may start or be read consistently.
    pub(crate) const PROJECT_READY: Self = Self(Self::ENTRY_READY.0 | Self::BUILD_TASK.0);
    pub(crate) const PROJECT_IDLE: Self = Self(Self::ENTRY_IDLE.0 | Self::BUILD_TASK.0);
    /// Gates the single save and snapshot executors against each other and
    /// against the other file-content writers.
    pub(crate) const SAVE_SNAPSHOT: Self = Self(
        Self::SAVE_TASK.0
            | Self::BUILD_TASK.0
            | Self::SNAPSHOT_TASK.0
            | Self::RESTORE_TASK.0
            | Self::COMMENT_WRITE_TASK.0
            | Self::ENTRY_WRITE_TASK.0,
    );
    /// Gates queued navigation: every in-flight writer must settle first.
    pub(crate) const NAVIGATION: Self = Self(
        Self::SAVE_TASK.0
            | Self::BUILD_TASK.0
            | Self::SYNC_TASK.0
            | Self::SNAPSHOT_TASK.0
            | Self::RESTORE_TASK.0
            | Self::COMMENT_WRITE_TASK.0
            | Self::PROJECT_RENAME_TASK.0
            | Self::ENTRY_WRITE_TASK.0,
    );
    /// The `request_navigation` queue branch (the sync/build branch and the
    /// snapshot branch are checked separately because they act differently).
    pub(crate) const NAVIGATION_QUEUE: Self = Self(
        Self::SAVE_TASK.0
            | Self::SAVE_QUEUE.0
            | Self::RESTORE_TASK.0
            | Self::COMMENT_WRITE_TASK.0
            | Self::PROJECT_RENAME_TASK.0
            | Self::ENTRY_WRITE_TASK.0,
    );
    /// Only the draft/dialog participants (used by navigation guards).
    pub(crate) const DRAFTS_ONLY: Self = Self::DRAFTS;

    const fn contains(self, flag: Self) -> bool {
        self.0 & flag.0 != 0
    }
}

impl Library {
    /// Whether any participant in `lane` is currently running or queued.
    pub(crate) fn busy(&self, lane: WriteLane) -> bool {
        (lane.contains(WriteLane::SAVE_TASK) && self.save_task.is_some())
            || (lane.contains(WriteLane::BUILD_TASK) && self.build_task.is_some())
            || (lane.contains(WriteLane::SNAPSHOT_TASK) && self.snapshot_task.is_some())
            || (lane.contains(WriteLane::RESTORE_TASK) && self.restore_task.is_some())
            || (lane.contains(WriteLane::COMMENT_WRITE_TASK) && self.comment_write_task.is_some())
            || (lane.contains(WriteLane::ENTRY_WRITE_TASK) && self.entry_write_task.is_some())
            || (lane.contains(WriteLane::PROJECT_RENAME_TASK) && self.project_rename_task.is_some())
            || (lane.contains(WriteLane::SYNC_TASK) && self.sync_task.is_some())
            || (lane.contains(WriteLane::SAVE_QUEUE) && !self.save_queue.is_empty())
            || (lane.contains(WriteLane::DISCARD_PROMPT) && self.discard_prompt.is_some())
            || (lane.contains(WriteLane::DRAFTS)
                && (self.rename_draft.is_some()
                    || self.entry_draft.is_some()
                    || self.move_draft.is_some()
                    || self.entry_delete_prompt.is_some()
                    || self.deleted_files_dialog.is_some()))
    }

    /// Queue a navigation behind any already-pending ones. Later requests
    /// never overwrite an earlier pending navigation.
    pub(crate) fn queue_navigation(&mut self, navigation: Navigation) {
        self.pending_navigations.push_back(navigation);
    }

    pub(crate) fn has_pending_navigation(&self) -> bool {
        !self.pending_navigations.is_empty()
    }

    pub(crate) fn preparing_exit(&self) -> bool {
        // An exit already popped from the queue and draining persistence
        // in `exit_task` is still an exit in progress: guards keyed on
        // this (settings saves, imports, account actions) must keep
        // holding until teardown actually happens.
        self.exit_task.is_some() || self.pending_navigations.iter().any(Navigation::exits)
    }
}
