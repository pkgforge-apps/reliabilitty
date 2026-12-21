#!/bin/sh
# Wraps the static release binary in an AppImage in dist/.
#
# Usage: scripts/package-appimage.sh <platform> <version>
#   scripts/package-appimage.sh anylinux-x86_64 0.1.0
#
# Requires fake-appimage in PATH or FAKE_APPIMAGE pointing at it. When
# GITHUB_REPOSITORY is set, also generates the .zsync control file.
set -eu
cd "$(dirname "$0")/.."

platform=$1
version=$2
app=$(sed -n 's/^name = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
case $platform in
    anylinux-x86_64)
        target=x86_64-unknown-linux-musl
        arch=x86_64
        ;;
    anylinux-aarch64)
        target=aarch64-unknown-linux-musl
        arch=aarch64
        ;;
    *)
        echo "unsupported platform: $platform" >&2
        exit 1
        ;;
esac

fake_appimage=${FAKE_APPIMAGE:-fake-appimage}
binary=target/$target/release/rtty
output=dist/$app-$platform.AppImage
work=$(mktemp -d)
trap 'rm -rf "$work"' 0
cp packaging/linux/app.desktop "$work/$app.desktop"

if [ -n "${GITHUB_REPOSITORY:-}" ]; then
    export UPINFO="gh-releases-zsync|${GITHUB_REPOSITORY%/*}|${GITHUB_REPOSITORY#*/}|latest|*$platform.AppImage.zsync"
fi

mkdir -p dist
"$fake_appimage" "$binary" \
    --output dist \
    --name "$app-$platform.AppImage" \
    --app-name Reliabilitty \
    --app-version "$version" \
    --appimage-arch "$arch" \
    --arch "$arch" \
    --desktop "$work/$app.desktop" \
    --icon "$PWD/assets/icons/256.png" \
    --quiet
"$fake_appimage" --inspect "$output" >/dev/null
if [ -n "${GITHUB_REPOSITORY:-}" ]; then
    test -f "$output.zsync"
fi
