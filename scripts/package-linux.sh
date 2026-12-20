#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)"
ARCH="$(uname -m)"
DIST="$ROOT/dist"
APPDIR="$DIST/AppDir"
TOOLS="$DIST/tools"

cd "$ROOT"
cargo build --release

rm -rf "$APPDIR"
mkdir -p "$APPDIR/usr/bin" "$APPDIR/usr/share/applications" "$APPDIR/usr/share/icons/hicolor/256x256/apps" "$TOOLS"
cp target/release/blk-airserver "$APPDIR/usr/bin/"
cp packaging/linux/blk-airserver.desktop "$APPDIR/usr/share/applications/"
rsvg-convert -w 256 -h 256 assets/icon.svg -o "$APPDIR/usr/share/icons/hicolor/256x256/apps/blk-airserver.png"

LINUXDEPLOY="$TOOLS/linuxdeploy-$ARCH.AppImage"
if [ ! -x "$LINUXDEPLOY" ]; then
  curl -fsSL -o "$LINUXDEPLOY" "https://github.com/linuxdeploy/linuxdeploy/releases/download/continuous/linuxdeploy-$ARCH.AppImage"
  chmod +x "$LINUXDEPLOY"
fi

cd "$DIST"
export APPIMAGE_EXTRACT_AND_RUN=1
export LDAI_OUTPUT="BLK-AirServer-$VERSION-$ARCH.AppImage"
"$LINUXDEPLOY" --appdir "$APPDIR" \
  --desktop-file "$APPDIR/usr/share/applications/blk-airserver.desktop" \
  --icon-file "$APPDIR/usr/share/icons/hicolor/256x256/apps/blk-airserver.png" \
  --output appimage
echo "$DIST/$LDAI_OUTPUT"
