# Project instructions

- See [native/README.md](native/README.md) for the code map and checks. Stay windowless unless asked.
- Use the owner's GitHub noreply address for commits. Keep secrets and private data out of commits and PRs; check the staged diff and identities before submitting.
- Open PRs with explicit head and base; wait for CI before merging, and rerun against updated `main` if it advanced after CI passed (unless the head is unchanged, the intervening changes are unrelated, and GitHub permits merging).
- Releases default to a patch bump; never reuse a `-pre-release-N` number. RF- IDs, the diff secret scan, release gating, and installer verification are enforced in CI (`scripts/repo_checks.py`, `scripts/release_gate.py`, the workflows).
- For prereleases only, publish each platform's installer as soon as it passes verification. If the macOS runner is slow or canceled, continue publishing the other platforms. Rerun a canceled macOS job and upload the verified macOS installer to the same prerelease as soon as it is ready.
- Bundle the latest BloodTex version in every Refract installer. Check the upstream version before packaging and update any stale bundled copy for both prereleases and stable releases.
