# Windows application updates

Installed x64 builds check GitHub Releases at startup and every ten minutes. Refract verifies the downloaded installer against its GitHub asset size and SHA-256. When it is ready, use **Restart to update** in Settings to run the installer and reopen Refract. Closing the app normally leaves updates pending.

Use **Check for updates** in Settings to check the selected track. Stable excludes pre-releases. Pre-release accepts newer stable builds and supported pre-release tags. Refract saves the track in the local profile.

## Release artifacts

Set the release version in `VERSION` and run [Release installers](../../.github/workflows/release-installers.yml) against the latest main commit. Publish the installer `Refract-Setup-<version>.exe`, its versioned SHA-256 marker, and the generated `latest.yml` or `beta.yml` together. Earlier installed clients use the channel file and can download the full installer. The workflow verifies update assets and tests installation, upgrades, and uninstall on a disposable Windows runner.
