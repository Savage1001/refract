#!/usr/bin/env bash
set -euo pipefail

if [[ $(uname -s) != Darwin || $(uname -m) != arm64 || $# -gt 1 || ${1---release-assets} != --release-assets ]]; then
    echo 'Run on Apple Silicon macOS with optional --release-assets.' >&2
    exit 2
fi
cd "$(dirname "$0")/../.."
version=$(cat VERSION)
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-pre-release-[1-9][0-9]*)?$ ]]
short_version=${version%%-*}
bundle_version=$short_version
if [[ "$version" != "$short_version" ]]; then bundle_version="${short_version}b${version##*-}"; fi

app_id=app.refract.desktop
helper=refract-install-dependencies
binaries=native/target/release
app_binary="$binaries/refract-native"
helper_binary="$binaries/$helper"

minimum_macos() {
    lipo "$1" -verify_arch arm64
    xcrun vtool -arch arm64 -show-build "$1" | awk '
        /^[[:space:]]*(minos|version)[[:space:]]+[0-9]+\.[0-9]+(\.[0-9]+)?[[:space:]]*$/ && !found++ { print $2 }
        END { if (!found) exit 1 }
    '
}
app_minimum=$(minimum_macos "$app_binary")
helper_minimum=$(minimum_macos "$helper_binary")
minimum=$(printf '%s\n' "$app_minimum" "$helper_minimum" | sort -t. -k1,1n -k2,2n -k3,3n | tail -1)

mkdir -p dist/native-macos
stage=$(mktemp -d "$PWD/dist/native-macos/stage.XXXXXX")
trap 'rm -rf -- "$stage"' EXIT
app="$stage/application/Refract.app"
contents="$app/Contents"
resources="$contents/Resources"
mkdir -p "$contents/MacOS" "$resources/licenses" "$stage/scripts" "$stage/Refract.iconset"
install -m755 "$app_binary" "$contents/MacOS/Refract"
install -m755 "$helper_binary" "$contents/MacOS/$helper"
install -m644 LICENSE "$resources/LICENSE"
mkdir -p "$resources/bloodtex"
install -m644 resources/bloodtex/bloodtex-refract.exe resources/bloodtex/BloodTex-{MIT,OFL}.txt "$resources/bloodtex/"
# THIRD-PARTY-NOTICES.txt (cargo-about generated, RF-044) ships here via
# the glob; fail loudly instead of silently omitting it if it is missing.
test -f native/licenses/THIRD-PARTY-NOTICES.txt
install -m644 native/licenses/*.txt resources/fonts/Inter-OFL.txt "$resources/licenses"
install -m755 scripts/native-macos/postinstall "$stage/scripts/postinstall"
for size in 16 32 128 256 512; do
    sips -z "$size" "$size" resources/logo.png --out "$stage/Refract.iconset/icon_${size}x${size}.png"
    doubled=$((size * 2))
    sips -z "$doubled" "$doubled" resources/logo.png --out "$stage/Refract.iconset/icon_${size}x${size}@2x.png"
done
iconutil -c icns "$stage/Refract.iconset" -o "$resources/Refract.icns"
cat > "$contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>$app_id</string>
  <key>CFBundleName</key><string>Refract</string>
  <key>CFBundleDisplayName</key><string>Refract</string>
  <key>CFBundleExecutable</key><string>Refract</string>
  <key>CFBundleIconFile</key><string>Refract.icns</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$short_version</string>
  <key>CFBundleVersion</key><string>$bundle_version</string>
  <key>LSMinimumSystemVersion</key><string>$minimum</string>
  <key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST
plutil -lint "$contents/Info.plist"
codesign --force --sign - --timestamp=none "$contents/MacOS/$helper"
codesign --force --sign - --timestamp=none "$app"
codesign --verify --deep --strict "$app"

cat > "$stage/Component.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><array><dict>
  <key>RootRelativeBundlePath</key><string>Refract.app</string>
  <key>BundleIsRelocatable</key><false/>
  <key>BundleHasStrictIdentifier</key><true/>
  <key>BundleIsVersionChecked</key><true/>
  <key>BundleOverwriteAction</key><string>upgrade</string>
</dict></array></plist>
PLIST
plutil -lint "$stage/Component.plist"
pkgbuild --root "$stage/application" --identifier "$app_id" --component-plist "$stage/Component.plist" \
    --install-location /Applications --version "$version" --scripts "$stage/scripts" "$stage/Refract-component.pkg"
cat > "$stage/Distribution.xml" <<XML
<?xml version="1.0" encoding="UTF-8"?>
<installer-gui-script minSpecVersion="2">
  <title>Refract</title>
  <options customize="never" require-scripts="false" rootVolumeOnly="true" hostArchitectures="arm64"/>
  <domains enable_anywhere="false" enable_currentUserHome="false" enable_localSystem="true"/>
  <volume-check script="true">
    <allowed-os-versions><os-version min="$minimum"/></allowed-os-versions>
  </volume-check>
  <choices-outline><line choice="refract"/></choices-outline>
  <choice id="refract" visible="false"><pkg-ref id="$app_id"/></choice>
  <pkg-ref id="$app_id" version="$version">Refract-component.pkg</pkg-ref>
  <pkg-ref id="$app_id"><must-close><app id="$app_id"/></must-close></pkg-ref>
</installer-gui-script>
XML
pkg="Refract-native-$version-mac-arm64.pkg"
productbuild --distribution "$stage/Distribution.xml" --package-path "$stage" "$stage/$pkg"

if [[ $# == 1 ]]; then
    stem="Refract-$version-mac-arm64"
    mkdir "$stage/image"
    cp "$stage/$pkg" "$stage/image/$stem.pkg"
    for attempt in 1 2 3 4 5; do
        if details=$(hdiutil create -volname 'Refract Installer' -srcfolder "$stage/image" -format UDZO "$stage/$stem.dmg" 2>&1); then
            printf '%s\n' "$details"
            break
        fi
        printf '%s\n' "$details" >&2
        rm -f -- "$stage/$stem.dmg"
        if [[ $attempt == 5 || ( "$details" != *'Resource busy'* && "$details" != *'Resource temporarily unavailable'* ) ]]; then exit 1; fi
        sleep "$((attempt * 2))"
    done
    for attempt in 1 2 3 4 5; do
        if details=$(hdiutil verify "$stage/$stem.dmg" 2>&1); then
            printf '%s\n' "$details"
            break
        fi
        printf '%s\n' "$details" >&2
        if [[ $attempt == 5 || ( "$details" != *'Resource busy'* && "$details" != *'Resource temporarily unavailable'* ) ]]; then exit 1; fi
        sleep "$((attempt * 2))"
    done
    mv "$stage/$stem.dmg" dist/
fi
mv "$stage/$pkg" dist/native-macos/
