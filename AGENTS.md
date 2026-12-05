# Project instructions

- Write application code and tests under `native/` in Rust. Keep development and verification windowless unless requested.
- Assign unique `RF-` IDs from the `TODO.md` counter. Advance it on the latest `main` serially for parallel work. Keep assigned IDs permanent.
- Use the owner's GitHub noreply address for commit authors and committers. Keep private data and secrets out of commits (including messages and metadata) and PRs. Check staged changes, identities, and PR content before submission.
- Open PRs with explicit head and base. Wait for CI to pass before merging. If `main` advances after CI passes, rerun CI against the updated base unless the PR head is unchanged, the intervening changes are unrelated, and GitHub permits merging.

## Releases

- Fetch `origin/main` and merge all release changes there before building installers or tagging. Set `VERSION`. Default to a patch bump unless requested otherwise.
- Publish betas and prereleases with GitHub's prerelease flag as `<next-stable>-pre-release-N`. Check tags and releases and increment from 1 without reusing numbers for the same target. Keep release notes to the version and a short change summary.
- Ship installers for Windows, Apple Silicon macOS, Debian and Ubuntu (`.deb`), and Arch (`.pkg.tar.zst`). Verify each installer before publishing. Run the full lifecycle suite for stable releases and targeted tests for prereleases.
- Install TeX and SyncTeX automatically from verified upstream sources or system packages. Keep Codex and OpenCode optional.
- On Windows, including updater installs, use checksum-verified per-user TeX and SyncTeX. Discover the toolchain automatically, reuse complete installs, preserve dependencies and user data on uninstall, and return a nonzero exit code with a useful log on setup failure.
