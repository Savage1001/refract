# Refract v0.4.0

Refract 0.4.0 rebuilds the desktop application in Rust and GPUI, adding nested project and file folders, drag-and-drop organization across projects, files, and pinned chats, ChatGPT account sign-in, configurable chat title generation, automatic updates for Windows and Apple Silicon macOS, and faster LaTeX recompilation.

## Changes

- Nested project and file folders with drag-and-drop organization in the library and Files sidebar, including folder nesting, reordering, inline drop previews, and drag landings (#232, #234, #252, #253, #256).
- Pinned chats in the project sidebar, with drag reordering and a Delete chat action (#208, #217, #222, #231).
- Configurable chat titles: generation with a selectable model, dialog and Settings polish, and bounded title context (#189, #194, #201, #246).
- ChatGPT account sign-in on Windows, Linux, and macOS, including managed Unix account support.
- Automatic updates for installed Windows x64 and Apple Silicon macOS builds, with Stable/Pre-release track selection (desktop auto-updates, #165).
- Faster LaTeX recompilation through verified-reference reuse and bounded cache fingerprinting (#181, #203).
- Library, dialog, PDF toolbar/preview, and animation polish across Home, Files, Settings, and the workspace (#255, #257).

## Release assets

The v0.4.0 GitHub release publishes the Windows setup executable with its SHA-256 marker and `latest.yml`, the Apple Silicon macOS disk image and `.pkg`, the Linux `.deb`, and the Arch package. For the earlier 0.3.5 pre-release history, see [GitHub Releases](https://github.com/Savage1001/refract/releases).
