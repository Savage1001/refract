# Application updates

## Windows

Installed x64 builds check GitHub Releases at startup and every ten minutes. Refract verifies the downloaded installer against its GitHub asset size and SHA-256. When it is ready, use **Restart to update** in Settings to run the installer and reopen Refract. Closing the app normally leaves updates pending.

## macOS

Installed Apple Silicon builds check for native Refract releases every ten minutes and verify the installer size and SHA-256 from GitHub. When an update is ready, use **Install update**, which opens macOS Installer with the downloaded `Refract-native-<version>-mac-arm64.pkg`. The `.pkg` is published alongside the macOS disk image on GitHub Releases so installed macOS clients can download it.

## Update tracks

Settings reads and writes the Stable or Pre-release update track, and Refract saves the track in the local profile. Use **Check for updates** in Settings to check the selected track. Stable excludes pre-releases. Pre-release accepts newer stable builds and supported pre-release tags.

## Release artifacts

Set the release version in `VERSION` and run [Release installers](../../.github/workflows/release-installers.yml) against the latest main commit. Publish the installer `Refract-Setup-<version>.exe`, its versioned SHA-256 marker, and the generated `latest.yml` or `beta.yml` together. Earlier installed clients use the channel file and can download the full installer. The workflow verifies update assets and tests installation, upgrades, and uninstall on a disposable Windows runner. For macOS, publish the verified `Refract-native-<version>-mac-arm64.pkg` alongside the macOS disk image.
