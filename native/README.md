# Refract native desktop

The Rust and GPUI app opens the existing Refract project library in list or grid view. Create a project with **New project**, or select its name in the workspace to rename it. The workspace opens the root LaTeX document first and lets you browse nested folders and edit UTF-8 text files up to 32 MiB in separate tabs. Edits save automatically and update existing comment anchors. Use Save or Ctrl+S (Cmd+S on macOS) to retry a failed save. Closing a tab or leaving the workspace waits for pending saves and asks before discarding edits that could not be saved.

Use **Search** to filter project names in either library view. **Sort** offers newest first, oldest first, name, and recently edited. Refract remembers the selected order and library view across native launches. Use **Duplicate** in a project’s library menu to open a copy with its files, comments, version history, and LaTeX settings. **Delete** moves the project to **Deleted projects**, where it can be restored for up to 30 days.

The library shows a first-page thumbnail after a project compiles. It reuses cached images when the PDF is unchanged. Documents over 64 MiB keep their existing thumbnail or use the TeX icon.

Use **+** in Files to create a file at the project root or in a selected folder. Open **More file options** to create a folder. A folder’s **Add items** menu preselects that destination.

Right-click a file or folder or focus its row and press `Shift+F10` to open its actions. Open tabs, the root document, and comment references follow a renamed or moved path. Use **Deleted files** in the sidebar to restore files and folders to their original paths.

Use **Search files** above the project tree to search saved files. Select a result to open the file and select the matching text. Press Escape in the search field to clear it.

Use **Find** or Ctrl+F (Cmd+F on macOS) to find and replace text in the active file. Enter and Shift+Enter move between matches. Match case, Whole word, and Wrap control which matches are selected. Escape closes the bar and returns focus to the source.

Use **Commands** or Ctrl+Space (Cmd+Space on macOS) for LaTeX command suggestions. Use the arrow keys to choose a command and Enter or Tab to insert it.

The source editor highlights LaTeX commands, comments, math delimiters, and brackets in the Refract light and dark palettes.

**Outline** follows the active file as you edit LaTeX section headings. Select a heading to jump to the source. Drag the divider above Outline or focus it and use the arrow keys to resize the list.

Inline math in outline titles uses KaTeX fonts under the [SIL Open Font License](licenses/KaTeX-OFL.txt).

Use **Download file** to save a copy of a project file or **Export project ZIP** to save the visible project files and folders, including empty folders.

Open an image from the file tree to view it in its tab. Open a project PDF in a tab and use **Previous** and **Next** to browse its pages. Oversized or unsupported files show a preview message.

Use **More file options** in the New file dialog to upload files or a folder into the selected project folder. Existing files at the destination are preserved.

Use **Import** in the project library to open a ZIP archive. Select a root document when the archive has multiple candidates. **Import all** creates a separate project for each root in its own top-level folder.

Open Comments to search discussions, add a file comment or comment on selected source, write replies, and resolve or reopen threads. Selecting a reference opens the file and moves the caret to the quoted source when the anchor can be located.

Versions lists existing and newly captured snapshots. Refract captures a snapshot when you open a project and after saved edits settle, using the same manifest and ZIP format as the Electron app. Compare with current shows file, folder, and root document changes. Open a changed file to see its previous and current lines side by side. Restore file replaces the active file. Restore project restores files, folders, and the root document. Both save the current project as a snapshot first. An interrupted project restore recovers the previous version on startup.

When opening a project, the preview retries cleanup of temporary restore data recorded by Electron. It shows a notice if a stage still contains data that could not be verified or removed.

From the repository root, use stable Rust and the platform’s GPUI build dependencies. On Windows, use the MSVC toolchain. On macOS, use an Apple Silicon Mac and the arm64 toolchain. Running the binary opens a desktop window.

```sh
cargo build --locked --manifest-path native/Cargo.toml
cargo run --locked --manifest-path native/Cargo.toml
```

Refract uses its existing configuration profile. On Windows, the default is `%APPDATA%\Refract`. On macOS and Linux, Refract uses the existing `refract` directory and also recognizes the `Refract` directory used by early native builds. If both contain projects, Refract opens the Electron profile by default. Set `REFRACT_DATA_DIR` to the folder containing `projects` to choose a profile explicitly.

The workspace builds LaTeX from saved project files using the installed TeX toolchain. Use **Compile** to rebuild and **Download PDF** to save the result. Scroll through the compiled pages or use the page navigation and zoom controls. The preview renders the pages in view and releases their bitmaps as they scroll away. Use **Show in PDF** to jump from the current source line. Double-click a PDF page or focus it and press Enter to jump back to the source.

Open **Tools** for **Project Info**, **Versions**, **Comments**, and **Logs**. Use **Expand panel** for more room or **Tools** to return to the PDF. In Project Info, select the root file to open it, choose the LaTeX engine, or turn on draft mode to compile with image placeholders.

Use **Agent**, **Editor**, and **Preview** in the workspace header to switch panes. At widths up to 1,200 pixels, the PDF and writing panes share the same space. On wider windows, drag the divider between them or focus it and press the arrow keys. The sidebar has its own divider and collapse control.

Logs shows build errors and warnings and links file diagnostics to the reported source line. Open **Full build output** to filter the compiler messages or change line wrapping.

Select **Chats** in the sidebar to open or rename conversations saved by Electron. Use **New chat** in the Conversation pane to create a conversation. Drag its top border or use **Expand chat** and **Show editor** to resize it. Draft text and attachments are saved per conversation in the native preview. Select the model name to search models, manage favorites, and change reasoning or the OpenCode variant.

**Codex connection** in Settings lets you choose ChatGPT account mode or the separately installed Codex CLI. Account mode uses the managed runtime on Windows x64 and ARM64. The Windows CI job tests protected account storage with a disposable Electron profile and synthetic connection data.

**Settings** reads and writes the existing Stable or Pre-release update track. Installed Windows x64 packages check for native Refract releases every ten minutes and verify the installer size and SHA-256 from GitHub before offering **Restart to update**.

On first launch from an existing Refract profile, the native app imports the saved project view and sort order, workspace pane visibility, outline height, and chat drafts. It reads a bounded copy of Electron’s local storage and preserves preferences and drafts already saved by the native app.

The native package workflows build Windows x64, Apple Silicon macOS (arm64), Debian and Ubuntu, and Arch installers as pull request artifacts. Verification installs packages in disposable runners or containers. Windows and macOS packages bundle the dependency setup helper. Linux packages declare TeX and SyncTeX dependencies for the system package manager.

## Verification against Electron

The current Electron app is the reference for appearance and behavior. The Native preview workflow runs the existing renderer's interaction tests and uploads fixture screenshots of the library, settings, and workspace in light and dark themes, including the compact workspace layout. Run `node build/scripts/capture-electron-parity.cjs <output-folder>` after `npm run build` to capture the same reference on a machine with Microsoft Edge.

The Linux job captures the native library, Settings, and workspace in both themes in private Xvfb displays. Compare `refract-native-reference` with `refract-electron-reference-linux` from the same run to keep the operating system and its available fonts consistent. The reference artifacts include the computed font settings and bounds for key labels. Both runs capture the 1440 × 900 library and workspace views and the 900 × 650 compact workspace.

Compare views at the same viewport, scale, and theme. Include app chrome, keyboard and pointer interaction, focus, accessibility, and responsive layouts. Verify project and file management, editing, PDF preview and SyncTeX in both directions, versions and comments, chats and settings, and installation and updates. Confirm that existing projects and settings open in place on Windows, macOS, and Linux.

Run the project-library tests without building GPUI or opening a window.

```sh
cargo test --locked --no-default-features --manifest-path native/Cargo.toml
```

Add `--features latex-syntax` to include the native lexer tests. To regenerate the lexer, run `tree-sitter generate --abi 14 --output generated grammar.json` from `native/latex-syntax` with Tree-sitter 0.25.10. Keep `generated/parser.c` and `generated/tree_sitter/parser.h` in sync with `grammar.json`.

On macOS and Linux, add `--features portable-pdf` to exercise PDF rasterization without opening a window.

The Windows job runs the native dependency helper on a fresh CI profile and verifies that the compiler finds the checksum-verified TinyTeX and SyncTeX install automatically. It runs the helper again to check reuse of the existing installation. The macOS job builds the helper and runs its fixture tests.

The Windows CI job also exercises keyboard navigation through GPUI's simulated platform, using a temporary profile.

```sh
cargo test --locked --bin refract-native --features ui-tests --manifest-path native/Cargo.toml
```
