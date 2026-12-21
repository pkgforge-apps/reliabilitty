#!/bin/sh
# Wraps the static release binary in an AppImage in dist/.
#
# Usage: scripts/package-appimage.sh <platform> <version>
#   scripts/package-appimage.sh x86_64-linux 0.1.0
#
# Requires fake-appimage in PATH or FAKE_APPIMAGE pointing at it. When
# GITHUB_REPOSITORY is set, also generates the .zsync control file.
set -eu
cd "$(dirname "$0")/.."

platform=$1
version=$2
app=$(sed -n 's/^name = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
case $platform in
    x86_64-linux)
        target=x86_64-unknown-linux-musl
        arch=x86_64
        ;;
    aarch64-linux)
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
work=$(mktemp -d)
trap 'rm -rf "$work"' 0
cp packaging/linux/app.desktop "$work/$app.desktop"

export OUTPATH="$PWD/dist"
export OUTNAME="$app-$platform.AppImage"
export APPNAME=Reliabilitty
export VERSION="$version"
export APPIMAGE_ARCH="$arch"
export ARCH="$arch"
export DESKTOP="$work/$app.desktop"
export ICON="$PWD/assets/icons/256.png"
if [ -n "${GITHUB_REPOSITORY:-}" ]; then
    export UPINFO="gh-releases-zsync|${GITHUB_REPOSITORY%/*}|${GITHUB_REPOSITORY#*/}|latest|*$platform.AppImage.zsync"
fi

mkdir -p "$OUTPATH"
"$fake_appimage" "$binary" --quiet
output=$OUTPATH/$OUTNAME
"$fake_appimage" --inspect "$output" >/dev/null
if [ -n "${UPINFO:-}" ]; then
    test -f "$output.zsync"
fi
