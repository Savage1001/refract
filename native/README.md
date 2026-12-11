# Refract native desktop

Use the Refract **Home** button to return to the project library while keeping your projects open. Each project opens in its own tab. The row scrolls when the tabs outgrow the window. The **+** button beside the project tabs opens a new project. Closing it untouched leaves the library as it was. If you make changes, Refract keeps the project when you close it.

Use **New project** in the library to create a project immediately. To rename a project, double-click its project tab or right-click the tab and choose **Rename**. You can also press `F2` while the tab has focus. The workspace opens the root LaTeX document first and lets you browse nested folders and edit UTF-8 text files up to 32 MiB in separate file tabs. Edits save automatically and update existing comment anchors. Use Save or Ctrl+S (Cmd+S on macOS) to retry a failed save. Closing a tab waits for pending saves and asks before discarding edits that could not be saved.

Use **Search** to filter project names in either library view. **Sort** offers newest first, oldest first, name, and recently edited. Refract remembers the selected order and library view across native launches. Use **Duplicate** in a project’s library menu to open a copy with its files, comments, version history, and LaTeX settings. **Delete** moves the project to **Deleted projects**, where it can be restored for up to 30 days.

The library shows a first-page thumbnail after a project compiles. It reuses cached images when the PDF is unchanged. Documents over 64 MiB keep their existing thumbnail or use the TeX icon.

Use **+** in Files to open **Add to project**. Choose a destination, select **File** or **Folder**, and enter a name. A folder's **Add items** menu preselects that destination.

Right-click a file or folder or focus its row and press `Shift+F10` to open its actions. Open tabs, the root document, and comment references follow a renamed or moved path. Use **Deleted files** in the sidebar to restore files and folders to their original paths. Deleted files and folders are removed permanently after 30 days, like deleted projects; the view shows how many expired and how long each item remains.

Use **Search files** above the project tree to search saved files. Select a result to open the file and select the matching text. Press Escape in the search field to clear it.

Use **Find** or Ctrl+F (Cmd+F on macOS) to find and replace text in the active file. Enter and Shift+Enter move between matches. Match case, Whole word, and Wrap control which matches are selected. Escape closes the bar and returns focus to the source.

Use **Commands** or Ctrl+Space (Cmd+Space on macOS) for LaTeX command suggestions. Use the arrow keys to choose a command and Enter or Tab to insert it.

The source editor highlights LaTeX commands, comments, math delimiters, and brackets in the Refract light and dark palettes.

**Outline** follows the active file as you edit LaTeX section headings. Select a heading to jump to the source. Drag the divider above Outline or focus it and use the arrow keys to resize the list.

Inline math in outline titles uses KaTeX fonts under the [SIL Open Font License](licenses/KaTeX-OFL.txt).

Use **Download file** to save a copy of a project file or **Export project ZIP** to save the visible project files and folders, including empty folders.

Open an image from the file tree to view it in its tab. Open a project PDF in a tab and use **Previous** and **Next** to browse its pages. Oversized or unsupported files show a preview message.

Under **Upload existing** in **Add to project**, choose **Upload file** or **Upload folder** to add items to the selected destination. Existing files at the destination are preserved.

Use **Import** in the project library to open a ZIP archive. When the archive contains independent top-level project folders, selecting a root imports its folder and includes shared files from outside those folders. **Import all** creates a project for each root. If a shared path conflicts with a project path, Refract preserves the project path and places the shared copy in **Shared archive files**.

An import can extract up to 1,000 MiB and 20,000 archive entries, including shared copies. If **Import all** exceeds either limit, import the roots individually.

Open Comments to search discussions, add a file comment or comment on selected source, write replies, and resolve or reopen threads. Selecting a reference opens the file and moves the caret to the quoted source when the anchor can be located.

Versions lists existing and newly captured snapshots. Refract captures a snapshot when you open a project and after saved edits settle, using the existing manifest and ZIP format. Each project keeps its newest 50 versions: when a new snapshot is saved, older versions are pruned, except the latest version and any version an interrupted restore still references; pruning pauses while a restore is in progress, and the Versions view reports what retention removed. Snapshot archives left without a manifest by an interrupted save are cleaned up once they are older than the newest manifest. Compare with current shows file, folder, and root document changes. Open a changed file to see its previous and current lines side by side. Restore file replaces the active file. Restore project restores files, folders, and the root document. Both save the current project as a snapshot first. An interrupted project restore recovers the previous version on startup.

When opening a project, the preview retries cleanup of temporary restore data recorded by earlier releases. It shows a notice if a stage still contains data that could not be verified or removed.

From the repository root, use the pinned Rust toolchain in `../rust-toolchain.toml` and the platform’s GPUI build dependencies. rustup selects that toolchain automatically for commands run from the repository root or below, so plain `cargo` is correct — do not add `+stable`. On Windows, use the MSVC toolchain. On macOS, use an Apple Silicon Mac and the arm64 toolchain. Running the binary opens a desktop window.

```sh
cargo build --locked --manifest-path native/Cargo.toml
cargo run --locked --manifest-path native/Cargo.toml
```

Refract uses its existing configuration profile. On Windows, the default is `%APPDATA%\Refract`. On macOS and Linux, Refract uses the existing `refract` directory and also recognizes the `Refract` directory used by early native builds. If both contain projects, Refract opens the lowercase profile by default. Set `REFRACT_DATA_DIR` to the folder containing `projects` to choose a profile explicitly.

The workspace builds LaTeX from saved project files using the installed TeX toolchain. Use **Compile** to rebuild and **Download PDF** to save the result. Scroll through the compiled pages or use the page navigation and zoom controls. The preview renders the pages in view and releases their bitmaps as they scroll away. Use **Show in PDF** to jump from the current source line. Double-click a PDF page or focus it and press Enter to jump back to the source.

Open **Tools** for **Project Info**, **Versions**, **Comments**, and **Logs**. Use **Expand panel** for more room or **Tools** to return to the PDF. In Project Info, select the root file to open it, choose the LaTeX engine, or turn on draft mode to compile with image placeholders.

While working in a project, use **Agent**, **Editor**, and **Preview** in the tab row to switch panes. Refract remembers the choice for each project. At widths up to 1,200 pixels, the PDF and writing panes share the same space. On wider windows, drag the divider between them or focus it and press the arrow keys. The sidebar has its own divider and collapse control.

Logs shows build errors and warnings and links file diagnostics to the reported source line. Open **Full build output** to filter the compiler messages or change line wrapping.

Select **Chats** in the sidebar to open saved conversations. The three-dot menu offers **Rename** and **Regenerate title**. Refract uses Codex or OpenCode to generate a title after the first turn. In homepage **Settings**, use **Chat title model** to choose the model and reasoning effort for titles. Use **New chat** in the Conversation pane to create a conversation. Drag its top border or use **Expand chat** and **Show editor** to resize it. Draft text and attachments are saved per conversation in Refract. Select the model name to search models, manage favorites, and change reasoning, an OpenCode variant, or an Antigravity thinking level.

**Codex connection** in Settings lets you choose ChatGPT account mode or the separately installed Codex CLI. Account mode downloads a checksum-verified managed runtime on Windows, Linux, and macOS (x64 and ARM64). Windows protects credentials with DPAPI. On macOS, the Codex account encryption key is stored in the macOS Keychain, and on Linux in the Secret Service (`org.freedesktop.secrets`), when available; the credentials themselves stay AES-256-GCM encrypted in a private profile directory with owner-only permissions. If no OS credential store is reachable (headless or locked session), Linux and macOS fall back to a separate owner-only (0600) key file in that private directory — credentials are never stored in plaintext — and the key migrates into the OS store on a later launch once the wrapped copy verifies there.

**Settings** reads and writes the existing Stable or Pre-release update track. Installed Windows x64 and Apple Silicon macOS builds check for native Refract releases every ten minutes and verify the installer size and SHA-256 from GitHub. Windows offers **Restart to update**. macOS offers **Install update** and opens macOS Installer.

On first launch from an existing Refract profile, the native app imports the saved project view and sort order, workspace pane visibility, outline height, and chat drafts. It reads a bounded copy of the earlier profile’s local storage and preserves preferences and drafts already saved by the native app.

The package workflows use the release version in `../VERSION`. They build Windows x64, Apple Silicon macOS (arm64), Debian and Ubuntu, and Arch installers as pull request artifacts. Verification installs packages in disposable runners or containers. Publish the verified `Refract-native-<version>-mac-arm64.pkg` alongside the macOS disk image on GitHub Releases so installed macOS clients can download it. Windows and macOS packages bundle the dependency setup helper. Linux packages declare TeX and SyncTeX dependencies for the system package manager.

## Verification

The desktop workflows exercise the library, Settings, and workspace in both themes. Linux uses private Xvfb displays, macOS captures offscreen views, and Windows verifies keyboard navigation and UI Automation on hosted runners.

Run the project-library tests without building GPUI or opening a window.

```sh
cargo test --locked --no-default-features --manifest-path native/Cargo.toml
```

Add `--features latex-syntax` to enable the `refract_native::latex_syntax` re-export in the main crate. The lexer itself now lives in the `refract-latex-syntax` workspace crate (`crates/refract-latex-syntax`), whose tests are not run by that feature-gated invocation, so run them explicitly with `cargo test --locked -p refract-latex-syntax --manifest-path native/Cargo.toml`. To regenerate the lexer, run `tree-sitter generate --abi 14 --output generated grammar.json` from `native/latex-syntax` with Tree-sitter 0.25.10. Keep `generated/parser.c` and `generated/tree_sitter/parser.h` in sync with `grammar.json`; the supply-chain CI job regenerates the parser with that pinned version and fails on any diff.

On macOS and Linux, add `--features portable-pdf` to exercise PDF rasterization without opening a window.

The Windows job runs the native dependency helper on a fresh CI profile and verifies that the compiler finds the checksum-verified TinyTeX and SyncTeX install automatically. It runs the helper again to check reuse of the existing installation. The macOS job builds the helper and runs its fixture tests.

The Windows CI job also exercises keyboard navigation through GPUI's simulated platform, using a temporary profile. The GPUI tests live in the binary crate behind the `ui-tests` feature, and a plain `cargo test` silently skips all of them (the binary has 31 tests without the feature and 102 with it, at the time of writing) while still reporting success — the feature is required to run them:

```sh
cargo test --locked --bin refract-native --features ui-tests --manifest-path native/Cargo.toml
```

CI also lints every feature set above with Clippy (`-D warnings`; see `../.github/workflows/native-windows.yml`) and checks the crate graph with the pinned `cargo-deny`/`cargo-about` tools in `../.github/workflows/supply-chain.yml`. Regenerate `licenses/THIRD-PARTY-NOTICES.txt` with the command in its header whenever `Cargo.lock` changes. Repo invariants (RF- id allocation, diff secret scan, docs links, `AGENTS.md` budget) run locally and in CI via `../scripts/repo_checks.py` (see `../.github/workflows/repo-checks.yml`).
