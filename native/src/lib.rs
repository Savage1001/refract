pub mod assistant_launch;
pub mod assistant_preferences;
pub mod assistant_protocol;
pub mod assistant_runtime;
pub mod assistant_tools;
#[cfg(all(
    any(windows, target_os = "linux", target_os = "macos"),
    feature = "codex-account"
))]
pub mod codex_account;
pub mod codex_connection;
pub mod comments;
pub mod conversation;
#[cfg(feature = "desktop")]
pub mod drive;
pub mod editor_find;
mod file_hash;
pub mod file_preview;
#[cfg(any(
    feature = "desktop",
    feature = "codex-account",
    feature = "windows-updater"
))]
pub(crate) mod http_client;
pub mod latex_commands;
#[cfg(feature = "latex-syntax")]
pub use refract_latex_syntax as latex_syntax;
#[cfg(feature = "legacy-profile")]
pub mod legacy_profile;
#[cfg(any(feature = "desktop", feature = "codex-account", test))]
pub mod managed_codex;
pub mod outline;
pub mod pdf_raster;
#[cfg(all(
    test,
    any(
        feature = "pdf-links",
        feature = "pdf-text",
        all(
            feature = "portable-pdf",
            any(target_os = "linux", target_os = "macos")
        )
    )
))]
mod pdf_test_fixture;
mod preferences;
mod process_output;
pub mod profile_path;
pub mod project_catalog;
mod project_entries;
pub mod project_file_path;
mod project_management;
pub mod project_search;
mod project_store;
pub mod projects_dir_migration;
pub mod provider_error;
pub mod retention;
pub mod startup_tabs;
pub mod tex;
pub mod theme_preference;
mod trash_cleanup;
pub mod updates;
pub mod versions;
pub mod workspace_layout;
pub use project_entries::{
    DeletedEntry, ProjectEntryKind, ProjectEntryMove, create_project_entry, download_project_file,
    export_project_zip, is_supported_project_drop_file, list_deleted_entries,
    list_deleted_entries_with_expiry, move_project_entry, move_project_entry_with_references,
    partition_supported_project_drop_files, restore_deleted_entry,
    supported_project_drop_extension, trash_project_entry, upload_project_files,
    upload_project_folder,
};
pub use project_file_path::{
    InvalidProjectFilePath, MAX_PROJECT_COMPONENT_BYTES, MAX_PROJECT_FILE_DEPTH, ProjectFilePath,
};
pub use project_management::{
    DeletedProject, ProjectArchive, ProjectSetting, create_project, create_tab_project,
    duplicate_project, finalize_tab_project, has_one_link, list_deleted_projects,
    migrate_legacy_projects, recover_tab_projects, rename_project, restore_deleted_project,
    trash_project, update_project_setting,
};
pub(crate) use project_store::{
    METADATA_LIMIT, SOURCE_LIMIT, project_directory, read_local_file, read_project_entries,
    source_path, stage_file, valid_project_component,
};
pub use project_store::{
    Project, ProjectEntry, is_project_id, list_projects, open_local_file, project_tree,
    read_source, save_source,
};
