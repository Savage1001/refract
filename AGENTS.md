# Project instructions

- Rust application code and tests under `native/`. Keep development and verification windowless unless requested.
- Use the owner's GitHub noreply address for commits. Keep secrets and private data out of commits and PRs; check the staged diff and identities before submitting.
- Open PRs with explicit head and base; wait for CI before merging, and rerun against updated `main` if it advanced after CI passed (unless the head is unchanged, the intervening changes are unrelated, and GitHub permits merging).
- Releases default to a patch bump; never reuse a `-pre-release-N` number. RF- IDs, the diff secret scan, release gating, and installer verification are enforced in CI (`scripts/repo_checks.py`, `scripts/release_gate.py`, the workflows).
