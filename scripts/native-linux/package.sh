#!/usr/bin/env bash
set -euo pipefail

if [[ $# -lt 2 || $# -gt 3 || ${3---release-assets} != --release-assets ]]; then
    echo 'Pass an x86-64 Refract executable, an output directory, and optionally --release-assets.' >&2
    exit 2
fi
binary=$(realpath "$1")
mkdir -p "$2"
destination=$(realpath "$2")
version=$(cat VERSION)
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-pre-release-[1-9][0-9]*)?$ ]]
header=$(od -An -tx1 -N20 "$binary" | tr -d '[:space:]')
if [[ ! "$header" =~ ^7f454c460201[0-9a-f]{20}0[23]003e00$ ]]; then
    echo 'Expected a Linux x86-64 Refract executable.' >&2
    exit 2
fi

stage=$(mktemp -d "$destination/.refract-linux.XXXXXX")
trap 'rm -rf -- "$stage"' EXIT
payload="$stage/payload"
homepage=https://github.com/Savage1001/refract
maintainer='Savage1001 <105253079+Savage1001@users.noreply.github.com>'
description='LaTeX editor with a live PDF preview'
prefix="Refract-$version"
if [[ $# == 2 ]]; then prefix+=-native; fi

install -Dm755 "$binary" "$payload/opt/Refract/refract"
install -Dm644 resources/bloodtex/bloodtex-refract.exe "$payload/opt/Refract/bloodtex/bloodtex-refract.exe"
install -m644 resources/bloodtex/BloodTex-{MIT,OFL}.txt "$payload/opt/Refract/bloodtex/"
install -d "$payload/usr/share/applications" "$payload/usr/share/icons/hicolor/256x256/apps" "$payload/usr/share/doc/refract"
cat > "$payload/usr/share/applications/refract.desktop" <<'DESKTOP'
[Desktop Entry]
Type=Application
Name=Refract
Exec=/opt/Refract/refract %U
Icon=refract
StartupWMClass=refract
Terminal=false
Categories=Office;
DESKTOP
convert resources/logo.png -resize 256x256 "$payload/usr/share/icons/hicolor/256x256/apps/refract.png"
install -m644 LICENSE "$payload/usr/share/doc/refract/copyright"
# THIRD-PARTY-NOTICES.txt (cargo-about generated, RF-044) ships here via
# the glob; fail loudly instead of silently omitting it if it is missing.
test -f native/licenses/THIRD-PARTY-NOTICES.txt
install -m644 resources/fonts/Inter-OFL.txt native/licenses/*.txt "$payload/usr/share/doc/refract"
size=$(find "$payload" -type f -printf '%s\n' | awk '{ size += $1 } END { printf "%.0f\n", size }')

# Derive ABI dependencies from the executable. GPUI also loads libraries at runtime.
mkdir "$stage/debian" "$payload/DEBIAN"
cat > "$stage/debian/control" <<CONTROL
Source: refract
Maintainer: $maintainer

Package: refract
Architecture: amd64
Description: $description
CONTROL
depends=$(cd "$stage" && dpkg-shlibdeps -O "$payload/opt/Refract/refract" | sed -n 's/^shlibs:Depends=//p')
: "${depends:?Could not determine the shared library dependencies}"
for library in libfontconfig1 libwayland-client0 libvulkan1; do
    if ! [[ ", $depends," == *", $library,"* || ", $depends," == *", $library ("* ]]; then
        depends+=", $library"
    fi
done
cat > "$payload/DEBIAN/control" <<CONTROL
Package: refract
Version: ${version//-/"~"}
Architecture: amd64
Maintainer: $maintainer
Section: editors
Priority: optional
Installed-Size: $(((size + 1023) / 1024))
Homepage: $homepage
Depends: $depends, mesa-vulkan-drivers | vulkan-icd, fonts-liberation, xdg-utils, xdg-desktop-portal-gtk, texlive-binaries, texlive-latex-base, texlive-latex-recommended, texlive-xetex, texlive-luatex, lmodern, biber
Description: $description
CONTROL
cat > "$payload/DEBIAN/postinst" <<'POSTINST'
#!/bin/sh
set -e
if [ "$1" = configure ]; then
    update-alternatives --install /usr/bin/refract refract /opt/Refract/refract 100
fi
POSTINST
cat > "$payload/DEBIAN/prerm" <<'PRERM'
#!/bin/sh
set -e
if [ "$1" = remove ]; then
    update-alternatives --remove refract /opt/Refract/refract
fi
PRERM
chmod 755 "$payload/DEBIAN/postinst" "$payload/DEBIAN/prerm"
deb="$prefix-linux-amd64.deb"
dpkg-deb --root-owner-group --build "$payload" "$stage/$deb"

# Keep the launcher in the package hooks to upgrade installations with an unowned link.
cat > "$payload/.INSTALL" <<'HOOK'
post_install() {
    if [ ! -e /usr/bin/refract ] && [ ! -L /usr/bin/refract ]; then
        ln -s /opt/Refract/refract /usr/bin/refract
    fi
}

post_upgrade() {
    post_install
}

post_remove() {
    if [ "$(readlink /usr/bin/refract)" = /opt/Refract/refract ]; then
        rm /usr/bin/refract
    fi
}
HOOK
cat > "$payload/.PKGINFO" <<INFO
pkgname = refract
pkgbase = refract
xdata = pkgtype=pkg
pkgver = ${version//-/_}-1
pkgdesc = $description
url = $homepage
builddate = $(date +%s)
packager = $maintainer
size = $size
arch = x86_64
license = MIT
INFO
for dependency in glibc libgcc libstdc++ fontconfig libx11 libxcb libxkbcommon libxkbcommon-x11 wayland \
    vulkan-icd-loader vulkan-driver ttf-liberation xdg-utils xdg-desktop-portal-gtk \
    texlive-bin texlive-latex texlive-latexrecommended texlive-xetex texlive-luatex \
    texlive-fontsrecommended otf-latin-modern texlive-bibtexextra biber; do
    printf 'depend = %s\n' "$dependency"
done >> "$payload/.PKGINFO"
arch="$prefix-archlinux-x64.pkg.tar.zst"
(
    cd "$payload"
    owner=(--uid 0 --gid 0 --uname root --gname root)
    bsdtar -cf - --format=mtree --options=mtree:sha256 "${owner[@]}" .PKGINFO .INSTALL opt usr | gzip > .MTREE
    bsdtar -cf "$stage/$arch" --zstd --format=pax "${owner[@]}" .PKGINFO .INSTALL .MTREE opt usr
)
mv -- "$stage/$deb" "$stage/$arch" "$destination/"
printf '%s\n' "$destination/$deb" "$destination/$arch"
