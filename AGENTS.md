# Project instructions

- See [native/README.md](native/README.md) for code and checks. Stay windowless unless asked.
- Use the owner's GitHub noreply address. Check commit identities and the staged diff. Keep secrets and private data out of commits and PRs.
- Set PR head and base. Wait for CI. If `main` advances after CI passes, rerun unless the head is unchanged, changes are unrelated, and GitHub allows merging.
- Default to patch bumps. Never reuse a `-pre-release-N` number. CI enforces RF- IDs, secret scans, release gates, and installer verification.
- Prereleases only: publish each verified installer as soon as ready. Rerun canceled macOS jobs and add verified macOS assets to the same prerelease when ready.
- Bundle the latest upstream BloodTex in every installer.
