<p align="center">
  <img src="resources/logo.png" width="128" height="128" alt="Refract app logo">
</p>

<h1 align="center">Refract</h1>

<p align="center">
  A local-first desktop LaTeX workspace with live PDF preview, SyncTeX navigation, and optional AI assistant integration.
</p>

<p align="center">
  <a href="https://github.com/Savage1001/refract/releases"><img src="https://img.shields.io/github/v/release/Savage1001/refract?include_prereleases&amp;label=release" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT License"></a>
  <img src="https://img.shields.io/badge/platforms-Windows%20%7C%20macOS%20(arm64)%20%7C%20Linux-lightgrey" alt="Windows, macOS arm64, and Linux">
</p>

Refract is a native desktop application built in Rust and GPUI. Your projects, edits, TeX builds, and displayed chat history stay on your machine. Connect a ChatGPT account or a separately installed Codex, OpenCode, or Google Antigravity CLI for optional AI-assisted editing and build diagnosis.

> [!IMPORTANT]
> **Local execution and security.** Projects can compile and invoke assistants immediately, including imported and duplicated projects. Review unfamiliar content before opening it. TeX and assistants run with your user account's permissions, including access to files outside the project. The `-no-shell-escape` flag does not sandbox filesystem access. See [SECURITY.md](SECURITY.md#local-execution) for details.

## Features

- **LaTeX editor.** Syntax highlighting, section outline, find and replace, and automatic saving. Open command suggestions with **Commands** or `Ctrl+Space` (`Cmd+Space` on macOS), then select with the arrow keys and insert with `Enter` or `Tab`.
- **Compilation.** pdfLaTeX is the default, with XeLaTeX and LuaLaTeX selectable per project under **Tools → Project Info**. Enable **Draft mode** there for faster previews with `graphicx` placeholders, and turn it off for final output.
- **PDF preview and SyncTeX.** With a current build, use **Show in PDF** to jump from source to preview, or double-click the preview or press `Enter` on a focused page to jump back. Preview project PDFs and SVGs up to 32 MiB.
- **Project management.** Create projects or import and export ZIPs, with empty folders preserved and a choice of root document on import. Use automatic snapshots to diff and restore versions, leave inline comments, and recover items from trash for 30 days.
- **Optional AI assistants.** Diagnose build errors, look up TeX packages, and edit project files through a scoped local MCP server with supported providers.

See [TODO.md](TODO.md) for planned improvements and verification work.

## Installation

Download the installer or package for your platform from [GitHub Releases](https://github.com/Savage1001/refract/releases).

| Platform | Package | TeX toolchain |
| --- | --- | --- |
| Windows (x64) | `Refract-Setup-<version>.exe` | Installer downloads checksum-verified TinyTeX and SyncTeX |
| macOS (Apple Silicon) | `Refract-<version>-mac-arm64.dmg` | Installer downloads checksum-verified TinyTeX and SyncTeX |
| Debian / Ubuntu (x64) | `Refract-<version>-linux-amd64.deb` | Installed from distribution repositories via `apt` |
| Arch Linux (x64) | `Refract-<version>-archlinux-x64.pkg.tar.zst` | Installed from distribution repositories via `pacman` |

<details>
<summary><strong>Windows setup and updates</strong></summary>

1. Close Refract before installing or upgrading. Setup stops if any process named `Refract.exe` is running and leaves that process alone.
2. Run the installer. Windows may display a security warning because the installer is unsigned.
3. Setup downloads checksum-verified TinyTeX and SyncTeX to `%LOCALAPPDATA%\Refract\dependencies` on first install. This requires internet access. Setup reuses a complete toolchain, and Refract discovers it automatically.
4. If Setup fails, it returns a nonzero exit code and writes `setup-error.log` in the dependencies directory. Rerun the installer to retry.

Uninstalling preserves projects and settings under `%APPDATA%\Refract` and the managed TeX installation. See the [updates guide](docs/updates/README.md) for Windows and macOS update tracks and release assets.

</details>

<details>
<summary><strong>macOS setup and updates</strong></summary>

1. Open the Apple Silicon disk image and run the installer package inside.
2. The installer requires administrator access and installs Refract in `/Applications`. On first install it downloads checksum-verified TinyTeX and SyncTeX to `/Library/Refract/dependencies` over the internet. It reuses a complete toolchain. Refract discovers it automatically and can fall back to an existing MacTeX installation.
3. macOS may block Refract initially. The app uses ad hoc signing and the installer lacks Apple notarization.
4. Refract checks for and downloads updates automatically on Apple Silicon. Choose **Install update** in **Settings**, complete the macOS Installer prompts, then reopen Refract.

</details>

<details>
<summary><strong>Linux setup and packaging</strong></summary>

Use the same command to install or upgrade. Both package managers pull TeX Live, SyncTeX, and required desktop libraries from the distribution repositories.

```bash
# Debian / Ubuntu
sudo apt install ./Refract-*-linux-amd64.deb

# Arch Linux (on an up-to-date system)
sudo pacman -U ./Refract-*-archlinux-x64.pkg.tar.zst
```

These commands remove Refract and preserve projects and the TeX toolchain.

```bash
# Debian / Ubuntu
sudo apt remove refract

# Arch Linux
sudo pacman -R refract
```

Both packages install the executable at `/opt/Refract/refract`, use `resources/logo.png` for the icon, and register a launcher in the `Office` category. The [Linux packaging script](scripts/native-linux/package.sh) defines package construction and dependencies. The [Linux package workflow](.github/workflows/native-linux-packages.yml) verifies fresh installation, LaTeX compilation, SyncTeX output, upgrades from a previous release, and preservation of projects and TeX on removal in Debian, Ubuntu, and Arch containers.

</details>

## AI Assistants

AI integration is optional. Conversations keep their saved messages and attachment paths when you switch providers or Codex connections. Choose **New chat** to start a separate conversation. Image support depends on the model. Voice conversations are currently unavailable.

| Provider | How to connect | What to expect |
| --- | --- | --- |
| ChatGPT account (default Codex connection) | On Windows, macOS, or Linux, open **Settings**, choose **Download Codex** if needed, then choose **Continue with ChatGPT**. | Refract verifies and reuses the managed runtime. Approve access to your plan in your browser. ChatGPT manages [plan usage and limits](https://chatgpt.com/settings/usage). |
| Codex CLI | Set **Codex connection** to **Codex CLI** in **Settings** | Uses a separately installed and authenticated Codex CLI. |
| OpenCode | Install and configure OpenCode separately | Uses OpenCode's own CLI, default model, and credentials. |
| Google Antigravity | In **Settings**, choose **Sign in with Google** under **Antigravity connection**, then select **Antigravity** in the project model picker. | Refract installs the official CLI if needed and displays tool permission prompts in chat. [Agent Client Protocol interface](https://antigravity.google/docs/cli/acp/) and [Google Antigravity terms](https://antigravity.google/terms/). |

See the [assistant reference](docs/assistant/README.md) for provider connection details, attachment previews, LaTeX diagnosis, project-scoped MCP tools, process lifecycle, and reasoning-effort shortcuts.

Google Antigravity and its icon are trademarks of Google LLC.

## Configuration & Environment Variables

Standard setups need no environment changes. On Linux, Refract looks for `pdflatex` on `PATH` and uses other TeX tools from the same directory. Compilation works offline with installed packages. Install additional document-specific packages separately.

| Variable | Description |
| --- | --- |
| `REFRACT_TEX_BIN` | Absolute path to a custom TeX Live or TinyTeX executable directory. Set it at launch to override the managed toolchain and `PATH`. Restart Refract after changing it. |
| `REFRACT_DATA_DIR` | Custom profile directory set at launch. Defaults to `%APPDATA%\Refract` on Windows or the `refract` profile on macOS and Linux. See the [native app guide](native/README.md) for legacy profiles. |

Refract release packages contain no TeX distribution or replacement SyncTeX binary. See the [third-party review](docs/third-party-review.md) for the distribution boundary and third-party notices.

## Building from Source

Plain `cargo` selects the pinned Rust toolchain in [rust-toolchain.toml](rust-toolchain.toml). Use MSVC on Windows and an Apple Silicon (`arm64`) toolchain on macOS.

```sh
cargo run --locked --manifest-path native/Cargo.toml --bin refract-native
```

See the [native build guide](native/README.md) and [contribution guide](CONTRIBUTING.md) for prerequisites, tests, and verification. The [release installers workflow](.github/workflows/release-installers.yml) builds the Windows, macOS, Debian and Ubuntu, and Arch packages from GitHub `main` and saves them as artifacts.

## Documentation & License

- [Native app guide and build instructions](native/README.md)
- [Assistant architecture and MCP tools](docs/assistant/README.md)
- [Updates and release channels](docs/updates/README.md)
- [Security model](SECURITY.md)
- [Roadmap](TODO.md)
- [Contributing](CONTRIBUTING.md)

Refract is licensed under the [MIT License](LICENSE). Third-party components retain their own licenses and notices.
