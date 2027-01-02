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

Under **Upload existing** in **Add to project**, choose **Upload file** or **Upload folder** to add items to the selected destination. Existing files at the destination are preserved. You can also drag files from your file manager onto the sidebar's **Files** view to copy supported files (LaTeX sources and styles, bibliography files, figures, PDFs, and text/data files) into the project root; unsupported files are reported in a notification instead of copied.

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

Open **Tools** for **Project Info**, **Versions**, **Comments**, and **Logs**. Use **Expand panel** for more room or **Tools** to return to the PDF. In Project Info, select the root file to open it or choose the LaTeX engine. Use the Draft mode button in the PDF preview toolbar, to the left of the **Width** / **Page** fit controls, to compile with image placeholders for faster compilation.

While working in a project, use **Agent**, **Editor**, and **Preview** in the tab row to switch panes. Refract remembers the choice for each project. At widths up to 1,200 pixels, the PDF and writing panes share the same space. On wider windows, drag the divider between them or focus it and press the arrow keys. The sidebar has its own divider and collapse control.

On Windows x64, select **BloodTex (Experimental)** in Project Info to compile with the bundled v0.0.14 editor build with [PDF streaming](../resources/bloodtex/README.md). To update the compiler independently, open **Settings → General → BloodTex**, select **Check for updates**, then **Install update** when a verified GitHub release is ready. The next compile uses the new version and a build already running can finish on its original version. Refract stores the update in your profile and falls back to the bundled compiler if the update is missing or fails verification. BloodTex runs a single pass with compressed SyncTeX and no external bibliography tools. Refract's draft setting falls back to a normal PDF build.

BloodTex updates the PDF preview from unsaved edits as you type. With pdfLaTeX, XeLaTeX, and LuaLaTeX, Refract updates the preview after autosaving and compiling when typing has stopped for 500 ms. **Compile** is available for every engine.

Logs shows build errors and warnings and links file diagnostics to the reported source line. Open **Full build output** to filter the compiler messages or change line wrapping.

Select **Chats** in the sidebar to open saved conversations. The three-dot menu offers **Rename** and **Regenerate title**. Refract uses Codex or OpenCode to generate a title after the first turn. In homepage **Settings**, use **Chat title model** to choose the model and reasoning effort for titles. Use **New chat** in the Conversation pane to create a conversation. Drag its top border or use **Expand chat** and **Show editor** to resize it. Draft text and attachments are saved per conversation in Refract. Drag files onto the agent sheet to attach them like the paperclip button (images, PDF, TeX, BibTeX, Markdown, text, CSV, and DOCX; up to 10 files of 20 MiB each); unsupported files explain why in a notification instead of attaching. Select the model name to search models, manage favorites, and change reasoning, an OpenCode variant, or an Antigravity thinking level.

**Codex connection** in Settings lets you choose ChatGPT account mode or the separately installed Codex CLI. Account mode downloads a checksum-verified managed runtime on Windows, Linux, and macOS (x64 and ARM64). Windows protects credentials with DPAPI. On macOS, the Codex account encryption key is stored in the macOS Keychain, and on Linux in the Secret Service (`org.freedesktop.secrets`), when available; the credentials themselves stay AES-256-GCM encrypted in a private profile directory with owner-only permissions. If no OS credential store is reachable (headless or locked session), Linux and macOS fall back to a separate owner-only (0600) key file in that private directory — credentials are never stored in plaintext — and the key migrates into the OS store on a later launch once the wrapped copy verifies there.

**Settings** reads and writes the existing Stable or Pre-release update track. Installed Windows x64 and Apple Silicon macOS builds check for native Refract releases every ten minutes and verify the installer size and SHA-256 from GitHub. Windows offers **Restart to update**. macOS offers **Install update** and opens macOS Installer.

On first launch from an existing Refract profile, the native app imports the saved project view and sort order, workspace pane visibility, outline height, and chat drafts. It reads a bounded copy of the earlier profile’s local storage and preserves preferences and drafts already saved by the native app.

The package workflows use the release version in `../VERSION`. They build Windows x64, Apple Silicon macOS (arm64), Debian and Ubuntu, and Arch installers as pull request artifacts. Verification installs packages in disposable runners or containers. Publish the verified `Refract-native-<version>-mac-arm64.pkg` alongside the macOS disk image on GitHub Releases so installed macOS clients can download it. Windows and macOS packages bundle the dependency setup helper. Linux packages declare TeX and SyncTeX dependencies for the system package manager.

## Code map

Paths below are relative to `native/src/`. The library in `lib.rs` handles project data and services. The desktop binary in `main.rs` owns the GPUI views. Start with the module that owns the behavior.

| Change | Where to start |
| --- | --- |
| App startup, project switching, closing | `main.rs` creates each `Library`. `project_tabs.rs` coordinates the home view and project views. `startup_tabs.rs` owns the saved session. |
| Editing and saving | `source_writes.rs` queues edits and snapshots. `write_lane.rs` decides what can run. Clear the completed task before calling `resume_after_write` so pending saves, snapshots and navigation see current state. |
| Project files and history | `project_file_path.rs` validates names. `project_store.rs` opens local files. `project_entries/` handles file operations. `versions.rs` and `versions/` handle snapshots, restore and recovery. |
| Build and preview | `tex.rs` drives the compiler. `tex/build_cache.rs` and `versions.rs` use separate hash caches with shared file identity rules in `file_hash.rs`. `pdf_raster/` handles PDF content and `pdf_view/` handles interaction. |
| Library display | `library_list_view.rs` builds the project list. `project_folders_view.rs` handles nesting and drag destinations. `project_thumbnails.rs` bounds background rendering and cache updates. |
| Assistant | `assistant_launch.rs` discovers providers. `assistant_runtime/` runs turns. `assistant_protocol.rs` parses messages. `conversation.rs` stores history. `conversation_view/` owns the composer, sidebar and reply rendering. |
| Settings | `settings_view.rs` manages state and actions. `settings_view/dialog.rs` renders controls. `async_persistence.rs` schedules writes. `preferences.rs` handles atomic JSON replacement. |

For a change that crosses modules, follow callers with `rg` and check the feature gates in `lib.rs`, `main.rs` and `Cargo.toml`. If you move a file, check the path patterns in `scripts/ci_scope.py` at the repository root.

## Verification

Run these commands from the repository root. The GPUI tests use simulated windows and temporary profiles. A plain `cargo test` skips tests gated on `ui-tests`.

| Scope | Command |
| --- | --- |
| Core library without GPUI | `cargo test --locked --manifest-path native/Cargo.toml --no-default-features --lib` |
| One desktop module | `cargo test --locked --manifest-path native/Cargo.toml --features ui-tests --bin refract-native -- settings_view::` |
| All workspace crates including desktop, installer and LaTeX syntax | `cargo test --locked --manifest-path native/Cargo.toml --workspace --features ui-tests` |
| Formatting | `cargo fmt --manifest-path native/Cargo.toml --all --check` |
| Desktop and workspace lint | `cargo clippy --locked --manifest-path native/Cargo.toml --workspace --all-targets --features ui-tests -- -D warnings` |
| Repository checks and script tests | `python scripts/repo_checks.py all` and `python -m unittest discover -s scripts` |

For a single-view test, initialize GPUI with `initialize_app`, then use `test_support::mount_library`. Keep the temporary profile alive through the last assertion. Tests using the shared Windows PDF worker take `pdf_worker_test_lock` before setup. For interactions between projects, use the tab fixtures in `project_tabs/tests.rs`.

Keep tests that exercise a distinct failure or user action. Prefer a table of inputs when only the data varies. Test the actual code path and assert an independent result. An ignored test can require an installed toolchain, network access or an isolated account. Check its prerequisites before running it.

On macOS and Linux, add `--features portable-pdf` to exercise PDF rasterization without opening a window.

The Windows job runs the native dependency helper on a fresh CI profile and verifies that the compiler finds the checksum-verified TinyTeX and SyncTeX install automatically. It runs the helper again to check reuse of the existing installation. The macOS job builds the helper and runs its fixture tests.

### Measuring document builds

To measure Windows PDF preview work independently of TeX, set `REFRACT_PDF_BEFORE` and `REFRACT_PDF_AFTER` to two PDF paths with a single edit on page `floor(page_count / 2) + 1`. Run the windowless benchmark from the repository root.

```sh
cargo test --locked --manifest-path native/Cargo.toml --features ui-tests --bin refract-native benchmark_preview -- --ignored --nocapture
```

The first row measures the original layout-first worker sequence. The second checks for reusable pages, renders the middle page if needed, then reads the layout and refreshes the remaining cache. Each row reports cumulative median milliseconds over ten runs after two warmups. The cache covers up to three pages on either side. Timings start with in-memory snapshots and exclude compilation, UI scheduling, GPU upload and screen presentation. Use the same build profile for comparisons.

With a local TeX toolchain installed, run the windowless benchmark from the repository root. It creates fresh temporary projects and prints CSV timings through the retained PDF snapshot. The four requests measure a first build, a saved text edit, another edit with **Compile** forced, and an unchanged preview. Project creation, source writes and page rendering are outside the timer.

```sh
cargo run --release --locked --manifest-path native/Cargo.toml --no-default-features --example compile_benchmark -- 3 pdflatex
```

The first two positional arguments select the sample count and engine (`pdflatex`, `xelatex` or `lualatex`). To limit the run to one case, append `article`, `references`, `bibtex` or `biber`. For multi-section cases you can then specify a section count and a directory of test images. For example, `3 pdflatex bibtex 512 figures` uses 512 section files and copies the directory's `.jpg`, `.jpeg` and `.png` files in filename order, one per section. Keep the images within the project and preview size limits.

Put optional flags before the sample count. `--book` uses separate `\include` chapters, and `--prose` fills each section with text. For a single-pass workload, `--prose 3 pdflatex article 512` puts 512 groups of prose and math in the root file with no references. The CSV reports the group count in the sections column. The plain `article` case remains a short control.

`--edit=heading` changes the outline. For the `bibtex` and `biber` cases, `--edit=citation` adds citations and `--edit=database` changes only the publisher in the `.bib` file. For example, `--book --prose --edit=citation 3 pdflatex bibtex 512 figures` measures three illustrated books with 512 chapters each.

Use `--databases=32 5 pdflatex bibtex 48` or `--databases=32 5 pdflatex biber 48` to measure a bibliography split across folders. The count includes the main database. Each additional database lives in its own folder, and the benchmark checks its entry in the generated bibliography after each request. Omit the option for the single-database control.

Use `--prose --edit=interrupted 3 pdflatex bibtex 96` to measure typing during a build. Before each timed edit, the benchmark saves an intermediate revision, waits for TeX to write page positions, then cancels it. With `--book` it temporarily changes chapter numbering and waits until TeX has rewritten the first chapter's labels. The CSV excludes the abandoned build. The time from requesting cancellation until the build returns is printed separately on stderr. Use enough sections for the interruption to happen before TeX finishes.

During an edit, Refract keeps a temporary copy of the verified main references, contents lists, chapter references and Biber request. If the edit interrupts a build, Refract can restore those files under the build lock. For chapters it only restores files directly in the build directory. The next request checks the references again, including nested chapter files, bibliography inputs and generated bibliography. Changed or incomplete data still requires a fresh build.

Use `--prose --edit=corrected 3 pdflatex biber 96` to time fixes after two consecutive undefined commands. The benchmark reports each failed attempt on stderr and the successful correction in the CSV. For documents with a verified bibliography or a preliminary layout pass, Refract can restore references after a failed clean retry. This can add a retry on a subsequent typo in a short bibliography project. Include the time for both errors when comparing the whole sequence.

Compare the same request and image set across revisions. A first build starts with an empty project build directory, though TeX's system caches can already be warm. Report unchanged cache hits separately from edits. The pass count comes from a marker emitted near the end of the document in each retained LaTeX pass. It includes reference-only passes. A forced compile always runs the engine.

For a correctness check with generated images, run the large book test with pdfLaTeX, graphicx, BibTeX and at least 1 GiB of free temporary space. It compares an edit in a 1,024-section book with 256 image placements against a fresh build, including the PDF, references and decompressed SyncTeX data.

```sh
cargo test --locked --manifest-path native/Cargo.toml --no-default-features --lib large_illustrated_book -- --ignored --nocapture
```

Use `large_numbered_book` in the same command for the illustrated book with a reference to its last page (requires lastpage), or `large_prose_book` for the book without images or a bibliography. Each test prints elapsed time for each tool, checks the first build and a saved edit, and compares each with a fresh build using full PDF output on every pass.

`very_long_illustrated_book` uses 1,024 sections with 44 repetitions of the observations per section, a last-page reference and 256 distinct images. Each chapter includes fifteen 640 × 480 RGB images and one 2,048 × 1,536 transparent chart. The build checks up to 16 MiB of project text, independently of the 8 MiB allowance for installed packages. The test checks navigation near the end and compares the PDF, references and full position map with a clean build. Refract streams up to 256 MiB of plain pdfTeX map data through the compressor. The in-memory index still stops at 64 MiB and uses the SyncTeX command for larger maps.

Use `switching_project_tabs` to compile five projects, return to the first and edit it. The test checks for a cache hit on return and one verified pass on the edit, then compares the result with a clean build.

With Beamer, listings, algorithm and hyperref installed, use `illustrated_slides_and_listings` to compare ordinary slides, slides with verbatim code and papers with lists of source code or algorithms. The test checks a text edit and the addition of a slide, listing or algorithm. For fragile frames it also checks a repeated labelled slide and the temporary files Beamer writes and reads during each pass.

Use `illustrated_page_numbers` with graphicx, hyperref and lastpage to test a document with a contents page and “Page X of Y” references. The test replaces an image without changing its size or modification time, then switches to a taller image that moves the last section to a different page.

Use `linked_reports` with graphicx and hyperref to check hyperlinks with and without PDF bookmarks. For a paper with captions but no index, use `captions_without_an_index` with graphicx, algorithm and listings. Use `chapters_without_lists` with graphicx for a six-chapter report and a 512-chapter book with 512 figure placements. Neither prints a list of figures or tables. These tests compare PDF contents and editor navigation against two full passes.

Use `transparent_charts` with pdfLaTeX, LuaLaTeX, graphicx and BibTeX to test reports with 12 PNGs occupying less than 8 MiB on disk. While hashing inputs, Refract checks the first buffer for indexed color, alpha channels and transparent color keys. At 4,194,304 pixels or more across those images, both engines can defer embedding until the final pass. The reports cover initial compilation, a text edit and a new section. The BibTeX reports also cite a new source in the added section.

On large illustrated documents, Refract can ask the selected engine to typeset preliminary passes without embedding all the figures in a disposable PDF. On long pdfLaTeX documents, it can also skip writing temporary SyncTeX files. This is independent of the editor's draft setting, which still requests graphic placeholders.

XeLaTeX uses a separate PDF converter. Refract can skip the conversion on preliminary passes even in a short paper. On Windows the project font cache also falls back to the installed TinyTeX index when available. New entries go into the project's own cache. Run the ignored `xelatex_converts` test with XeLaTeX and xdvipdfmx installed to compare a first build and an edit against clean builds.

LuaLaTeX can read several MiB of Unicode tables and font code even for a short document. When checking for sources that read the previous page count, Refract scans up to 8 MiB of project inputs and up to 8 MiB of external inputs. An unreadable input or either group exceeding its limit disables the shortcut. Use `lualatex_verifies_large_sources` in the test command above to check a project with a 2 MiB input against full builds before and after editing.

On long pdfLaTeX documents, including single-pass articles, the engine can write an uncompressed SyncTeX map alongside the PDF. Refract compresses it while checking the recorded sources. For maps of at least 2 MiB, up to eight CPU workers can compress blocks in parallel. Refract writes them in order as one gzip stream for the editor and the SyncTeX tool. The layout scan skips this optimization for sources that use the SyncTeX setting, output mode or previous page count. If the recorder check finds an incompatible input, the map exceeds 64 MiB, or compression fails, Refract retries with the engine's normal settings.

### Generated sources and CI

To regenerate the lexer, run `tree-sitter generate --abi 14 --output generated grammar.json` from `native/latex-syntax` with Tree-sitter 0.25.10. Keep `generated/parser.c` and `generated/tree_sitter/parser.h` in sync with `grammar.json`; the supply-chain CI job regenerates the parser with that pinned version and fails on any diff.

CI also lints every feature set above with Clippy (`-D warnings`; see `../.github/workflows/native-windows.yml`) and checks the crate graph with the pinned `cargo-deny`/`cargo-about` tools in `../.github/workflows/supply-chain.yml`. Regenerate `licenses/THIRD-PARTY-NOTICES.txt` with the command in its header whenever `Cargo.lock` changes. Repo invariants (RF- id allocation, diff secret scan, docs links, `AGENTS.md` budget) run locally and in CI via `../scripts/repo_checks.py` (see `../.github/workflows/repo-checks.yml`).
