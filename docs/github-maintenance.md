# GitHub maintenance setup

Review historical source and binary distribution obligations separately from current installer verification.

## CI

The native desktop workflows run relevant tests and captures for pull requests. The package workflows build and verify Windows, macOS, Debian and Ubuntu, and Arch installers. The [Release installers workflow](../.github/workflows/release-installers.yml) builds from the current GitHub main SHA and uploads verified installer artifacts for review before publication.

CI uses GitHub-hosted runners, SHA-pinned actions, read-only repository permissions, and disposable data. The workflows do not publish releases or run signed-in assistant probes.

## Repository settings

These settings require repository administrator permissions. Some controls are unavailable for a private repository on GitHub Free. Do not change repository visibility solely to enable them.

1. Enable Dependabot alerts under **Settings > Security and quality > Advanced Security**. Alerts identify vulnerable dependencies; they do not establish that a dependency update is compatible.
2. Keep **Settings > Actions > General > Workflow permissions** at **Read repository contents and packages permissions**, with **Allow GitHub Actions to create and approve pull requests** disabled. The workflow also restricts its token to `contents: read`.
3. When the repository is made public, enable **Private vulnerability reporting** under **Advanced Security** and verify the **Report a vulnerability** link on **Security > Advisories** works. `SECURITY.md` also provides the maintainer's approved public email fallback.
4. Under **Settings > Actions > General**, require approval for **all outside collaborators** before fork pull request workflows run.
5. Protect `main` under **Settings > Branches**. Require a pull request before merging, require conversation resolution, and apply the rules to administrators. Keep force pushes and branch deletions disabled. If requiring CI checks, account for path-filtered workflows. Review approval counts are a maintainer policy choice; do not require an unavailable second maintainer merely to protect the branch.

Private reporting can be enabled without a browser using `gh api --method PUT repos/Savage1001/refract/private-vulnerability-reporting`. Dependabot alerts can be enabled with `gh api --method PUT repos/Savage1001/refract/vulnerability-alerts`. Both commands should be followed by a GET of the same endpoint to verify the resulting state. A private-repository or plan restriction is a blocker to report, not a reason to silently skip verification or make the repository public.
