# Project instructions

Use Rust for all Refract application and application test code under `native/`. Keep development and verification processes in the background without opening windows unless the user explicitly requests them.

Every task in TODO.md must have a unique `RF-` ID. Allocate new IDs using and advancing the counter in TODO.md. For parallel work, reserve IDs through a serialized update to the latest main branch before assigning them; do not allocate independently from stale counters. Never reuse an allocated ID, even if its task is removed, and do not change an existing task's ID when editing, moving, or completing it.

Base every release, including stable releases, pre-releases, and betas, on the latest GitHub `main` branch. Fetch `origin/main` before preparing the release and merge all changes intended for that release into GitHub `main` before building the installer and tagging the release.

When asked for a new release, increment the patch (third) version number by default. Increment the minor (second) or major (first) number only when the user explicitly asks for that increment. Honor an explicitly requested version. For pre-releases and betas, use the next stable version as the base and append `-pre-release-N`, where `N` starts at 1 and increases by one for each subsequent pre-release of that same target stable version. For example, if the latest stable release is `0.3.0`, the default next stable version is `0.3.1`, and its pre-releases are `0.3.1-pre-release-1`, `0.3.1-pre-release-2`, `0.3.1-pre-release-3`, and so on. Check existing releases and tags for that target version before allocating the next number; never reuse a published pre-release number. Reset the counter to 1 for a new target stable version. Pre-releases and betas are the same release type for this app and use this same naming scheme. Publish them on GitHub with the pre-release flag enabled; users must select the Pre-release update track in the app to receive them. Stable releases retain their existing version naming and increment rules. Set the release version in `VERSION`.

Keep descriptions for stable releases, pre-releases, and betas brief: include only the version name and a concise summary of the changes made in that version.

Every stable release, pre-release, and beta must include installers for Windows, Apple Silicon macOS (arm64), Debian and Ubuntu (`.deb`), and Arch Linux (`.pkg.tar.zst`). Build, test, and publish macOS packages for Apple Silicon only. Verify each installer before publishing.

Every Windows, macOS, and Linux installer must set up TeX and SyncTeX automatically as part of the same installation. Installers may retrieve dependencies online from verified upstream sources or through the system package manager. Keep Codex and OpenCode CLIs optional.

Every future Windows installer, including stable releases, prereleases, and updater-delivered installers, must automatically install the TeX and SyncTeX dependencies required for document compilation. Download checksum-verified upstream distributions into per-user application data, discover the managed toolchain automatically, reuse complete installations, preserve dependencies and user data on uninstall, and report setup failures with a nonzero exit code and a useful log. Do not require manual TeX installation or environment-variable configuration. Codex and OpenCode CLIs remain optional, separately installed and authenticated integrations.

Run the full lifecycle test suite for stable releases. Prereleases require targeted tests covering their new functionality and included changes; the full lifecycle suite is not required.

Open pull requests from the pushed feature branch by specifying it as the head and the intended target as the base. The active thread can stay in its current checkout. If the PR tool requires a thread-bound branch, use the GitHub pull request API with an explicit head and base.

If all CI checks for a PR have passed and another PR subsequently merges into GitHub `main`, review the intervening changes before merging. Reuse the passing CI results if the PR head is unchanged, the intervening changes are unrelated, and GitHub permits the merge. Rerun CI against the updated base if an intervening PR affects the same code or behavior, changes shared dependencies or test infrastructure relevant to the PR, could resolve an issue the PR addresses, or has an uncertain impact. Wait for CI to pass before merging.

Do not include private email addresses, other nonpublic personal information, credentials, or secrets in commits or pull requests, including commit author and committer metadata, messages, file contents, titles, and descriptions. Use the owner's GitHub-provided noreply address for commit metadata. Check the staged changes and author identity before committing, and check pull request content before submission.
