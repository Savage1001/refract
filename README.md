<p align="center">
  <img src="resources/logo.png" width="128" height="128" alt="Refract app logo">
</p>

# Refract

Refract is a desktop workspace for local LaTeX writing. Projects, editing, compilation, and displayed chat history are local. Connect a ChatGPT account or use a separately installed Codex, OpenCode, or Google Antigravity CLI.

## Local execution

Projects can compile and use assistants immediately, including imported and duplicated projects. Review unfamiliar content before opening it: TeX and assistants run with your user account's access, including files outside the project. `-no-shell-escape` is not a filesystem sandbox. See [Security](SECURITY.md#local-execution) for the execution boundary and limitations.

## Current status

Refract supports local project creation, file editing, project ZIP import/export, PDF compilation and preview, and saved Codex chats. Project PDFs and SVGs can be previewed, while unsupported binary files are kept out of the text editor. Individual file previews are limited to 32 MiB. ZIP import preserves empty folders and lets you choose a root when an archive contains multiple LaTeX documents. See [TODO.md](TODO.md) for planned improvements and verification work.

**ChatGPT account** is the default Codex connection. On the home screen, open **Settings** and choose **Download Codex** to download and verify the runtime. Once the download finishes, choose **Continue with ChatGPT** and approve Refract’s access to your ChatGPT plan in your browser. Refract reuses the installed runtime. ChatGPT manages [plan usage and limits](https://chatgpt.com/settings/usage).

To use a separately installed and authenticated CLI, set **Codex connection** to **Codex CLI** in Settings. OpenCode uses its own separately configured CLI, default model, and credentials. Switch providers or Codex connections to continue a conversation with its saved messages and attachment paths. Use **New chat** to start a separate conversation. Image support depends on the selected model.

**Google Antigravity** uses the official Antigravity CLI. [Install or update the CLI](https://antigravity.google/docs/cli/getting-started/), open a project, and select **Antigravity** in the conversation model picker. Choose **Sign in with Google** under **Antigravity connection** in **Settings** or in the model picker and complete sign-in in your browser. If you already signed in through the CLI, Settings shows that connection and offers **Sign out** for the shared Antigravity account. The models and thinking levels come from your Antigravity account. Refract uses Google's [Agent Client Protocol interface](https://antigravity.google/docs/cli/acp/) and displays tool permission requests in the conversation. Google manages account credentials and plan usage. [Google Antigravity terms](https://antigravity.google/terms/).

Google Antigravity and its icon are trademarks of Google LLC.

Selected UTF-8 text attachments (`.txt`, `.md`, `.tex`, `.bib`, and `.csv`) include a quoted preview in the assistant request, up to 16 KiB per file and 32 KiB in total. This lets small text attachments work without starting a provider shell. Previews explicitly mark truncation; larger files, binary documents, and any remaining content require the provider's file tools. Full attachment copies and their paths remain available. Preview text is not added to Refract's displayed chat history; the provider receives it as part of the request.

Choose pdfLaTeX, XeLaTeX, or LuaLaTeX per project under Tools → Project Info. Existing projects default to pdfLaTeX. Enable Draft mode in the same panel to use graphicx image placeholders for faster compilation while retaining a PDF preview. Disable it for final output; documents that explicitly override graphicx draft settings may still render images.

In the editor, use **Commands** or Ctrl+Space to complete common LaTeX commands. Use the arrow keys and Enter or Tab to choose a suggestion.

After a successful compile, use **Show in PDF** to jump from the current source line to the preview. Double-click a position in the compiled PDF to open its source line. You can also focus a PDF page and press Enter: this uses its last synchronized position when available, or the page center otherwise. Navigation is unavailable while the preview is out of date.

Refract does not currently provide voice conversations. It uses Codex's app-server text-and-image interface; the interactive Codex CLI's [experimental voice mode](https://learn.chatgpt.com/docs/changelog?date=2026-09-10&index=2) is separate from that integration.

## macOS

Download the `arm64` DMG for Apple Silicon Macs from [GitHub Releases](https://github.com/Savage1001/refract/releases). Open the disk image and run the installer package inside it. The installer needs administrator access and downloads checksum-verified TinyTeX and SyncTeX over the internet during first installation. It reuses a complete toolchain and installs Refract in Applications. The app uses ad hoc signing and the installer lacks Apple notarization, so macOS may block it initially.

Refract discovers its toolchain under `/Library/Refract/dependencies`. Existing MacTeX remains available as a fallback. For a custom TeX installation, launch Refract with `REFRACT_TEX_BIN` set to the absolute path to its executable directory. On Apple Silicon, Refract checks for updates and downloads them automatically. Choose **Install update** in Settings, complete the macOS Installer prompts, then reopen Refract. The managed Codex download is available on Windows.

The [Release installers workflow](.github/workflows/release-installers.yml) builds the Rust and GPUI installers from the latest GitHub `main` commit and saves them as artifacts. It produces Windows x64, Apple Silicon macOS (arm64), Debian and Ubuntu, and Arch Linux packages.

## Linux

Download the x86-64 package for your distribution from [GitHub Releases](https://github.com/Savage1001/refract/releases).

- Debian and Ubuntu use `sudo apt install ./Refract-*-linux-amd64.deb`.
- Arch Linux uses `sudo pacman -U ./Refract-*-archlinux-x64.pkg.tar.zst` on an up-to-date system.

Both package managers install TeX Live, SyncTeX, and the required desktop libraries from your distribution’s repositories. Install a newer release with the same command. Remove Refract with `sudo apt remove refract` on Debian or Ubuntu, or `sudo pacman -R refract` on Arch. These removal commands leave the TeX tools installed.

Refract looks for `pdflatex` on `PATH` and uses the other TeX tools from the same directory. For a custom toolchain, launch Refract with `REFRACT_TEX_BIN` set to the absolute path to its executable directory. Codex and OpenCode CLIs are optional and are installed and authenticated separately.

### Linux package settings

Both packages install the `refract` executable at `/opt/Refract/refract`, use `resources/logo.png` for the icon, and register the launcher in the `Office` category. Package construction and dependencies are defined in the [Linux packaging script](scripts/native-linux/package.sh).

| Distribution | Release filename |
| --- | --- |
| Debian and Ubuntu | `Refract-<version>-linux-amd64.deb` |
| Arch Linux | `Refract-<version>-archlinux-x64.pkg.tar.zst` |

The [Linux package workflow](.github/workflows/native-linux-packages.yml) verifies fresh installation, LaTeX compilation, SyncTeX output, and upgrade from a previous release in Debian, Ubuntu, and Arch containers. It verifies that removing Refract preserves projects and the TeX toolchain.

## Development on Windows

See [CONTRIBUTING.md](CONTRIBUTING.md) for contribution and verification guidance. Refract is available under the [MIT License](LICENSE); third-party components have their own licenses.

Use the pinned Rust toolchain in `rust-toolchain.toml` (plain `cargo` selects it automatically) with the MSVC toolchain. See [native development and verification](native/README.md) for the build, tests, and platform setup.

```powershell
cargo run --locked --manifest-path native/Cargo.toml --bin refract-native
```

Starting with 0.3.1-pre-release-2, the Windows installer automatically downloads checksum-verified TinyTeX and SyncTeX into `%LOCALAPPDATA%\Refract\dependencies` (internet access required). Refract discovers the complete toolchain automatically; no separate TeX installation or environment changes are required. Existing complete installations are reused, and uninstall preserves them. Setup failures return a nonzero installer exit code and write `setup-error.log` in that directory; rerun the installer to retry. For a custom, separately installed TeX Live or TinyTeX distribution, set `REFRACT_TEX_BIN` to its absolute Windows executable directory and restart Refract. This override takes priority over managed TeX. Additional document-specific packages can be installed separately. The Codex CLI and OpenCode CLI remain optional, separately installed and authenticated integrations.

Refract packages contain no TeX distribution or replacement SyncTeX binary. Compilation remains local and can work offline with already installed packages. Third-party components retain their own notices. See [the distribution boundary and historical cleanup requirements](docs/third-party-review.md).

### Windows installation and updates

Download the x64 installer from [GitHub Releases](https://github.com/Savage1001/refract/releases). The installer is unsigned, so Windows may show a security warning. Close Refract before installing or upgrading. Setup refuses to proceed while any process named `Refract.exe` is running and leaves it alone.

Projects and settings are stored under `%APPDATA%\Refract` by default. Uninstall preserves them and the managed TeX installation. Set `REFRACT_DATA_DIR` at launch to use a different profile. See [application updates](docs/updates/README.md) for Windows and macOS update tracks and release assets.

### Assistant LaTeX diagnosis

During an assistant response, Refract gives either provider a temporary, project-scoped build and package lookup interface. The build uses the same configured root, engine, working directory, flags, externally configured TeX tools, bibliography passes, and environment as the editor build. Each response includes a unique ID, exit status, recent compiler output, and the PDF path when a PDF was produced. The build replaces `.refract-build/main.log`; earlier logs and PDFs are not evidence of a new build. Compiler output is capped, so inspect the current log for details. Cancellation also stops the assistant's compiler.

The package lookup uses the configured `kpsewhich` with the project working directory and inherited TeX search environment. It answers whether a `.sty` file can be found, not whether the package is compatible or complete. Refract does not install packages automatically or update its external TeX installation. Builds remain offline. When a package is missing, use a properly licensed project-local copy where suitable, or report the dependency as a blocker; redistributing any TeX component with Refract requires a separate source, build, relinking, and licensing review. A successful build and PDF signature do not establish correct layout or references: inspect the PDF and warnings separately. Visual inspection depends on the assistant provider's available tools and must be reported accurately.

### Fast assistant tools

The assistant can use `project_set_engine` to select the fastest compiler that meets the document’s requirements. It checks the build after switching between pdfLaTeX, XeLaTeX and LuaLaTeX. The selection is saved in Project Info and used by subsequent editor and assistant builds.

Both providers receive a temporary authenticated MCP connection named `refract` for each response. `project_list`, `project_read`, and `project_edit` operate directly on the active project, avoiding a new shell process for each file operation. `project_read_many` and `project_edit_many` batch up to eight independent files into one call. `build` and `package_lookup` call the configured build interface directly. The connection expires when the response finishes, including cancellation; a resumed conversation receives a fresh connection. The token is supplied through the provider process environment or per-thread app-server configuration, and is not saved in Refract chat or project configuration.

`project_edit` requires exactly one matching passage, then atomically saves and reads back the result. When the request gives the path and exact old text, the assistant can edit directly. After a read, it supplies the returned SHA-256 to detect stale context. `additional` groups up to seven more disjoint replacements against the same file contents, all validated before any write. Stale hashes, ambiguous passages, invalid UTF-8, binary files, linked files, private paths, and files larger than 2 MiB return errors. Edits preserve UTF-8 BOMs and normalize pasted multiline text to CRLF in CRLF-only files. New files and other operations remain available through the provider's normal tools. Calls are serialized per response, including builds.

The Refract MCP server exposes only project operations and bounded conversation retrieval; it cannot execute arbitrary commands. Codex automatically approves this server's tools for the active response and still runs shell commands in `workspace-write`. Codex shells use `allow_login_shell=false` to avoid loading profiles for each command; tools that depend on a shell profile should initialize their environment explicitly. OpenCode retains its own command execution behavior. This requires providers with Streamable HTTP MCP support; Codex treats a failed Refract connection as a startup error rather than silently proceeding without its tools.

### Response speed and diagnostics

Each Codex response starts a fresh project-specific app-server process, runs one turn in it, and terminates that process tree when the response finishes or is cancelled; no app-server process is retained between responses. Conversations keep their thread IDs in Refract chat history, so the next response resumes the same thread in a new process, and every response receives a fresh tool connection. Cancellation sends a turn interrupt and waits up to five seconds for the turn to settle; if it does not, Refract terminates the process tree before taking the recovery snapshot. OpenCode likewise starts a fresh process per response; responses with Refract tools use a private standalone server so each response receives its current temporary connection. Before resuming a conversation, it clears that session's prior execution state so a stale OpenCode claim cannot indefinitely queue the next turn. Global OpenCode service settings are unchanged.

File reads return at most 16,000 characters by default, with `nextOffset` for more context and the full-file hash for editing. With `find`, a read returns up to 600 characters around the next exact match, and `nextOffset` continues the search. Batch reads return at most 8,000 characters per file. Batch edits report each file's result independently. A fresh or cross-provider conversation includes at most 32,000 characters of prior context. Full history remains stored, and `conversation_read` retrieves earlier messages in bounded pages. User requests are never shortened. Build logs default to the last 12,000 characters with an explicit truncation flag and an adjustable `logLimit`.

Automatic builds may reuse a verified successful result when inputs and outputs still agree. The toolbar Compile button and `build(force=true)` request a fresh compilation.

The model picker's **Faster replies** shortcut explicitly selects a supported low/minimal reasoning effort. It does not change your saved choice until clicked; difficult requests can still use higher effort.
