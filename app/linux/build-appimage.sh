#!/bin/bash
# Builds the Linux AppImage. On the Steam Deck, run it inside an Ubuntu 22.04 distrobox, so the result
# runs on newer distributions too. On Arch, run it directly (steps: docs/features/linux-app.md). The
# core library must already sit in app/native/x86_64-unknown-linux-gnu/.
#
# linuxdeploy's own strip cannot read the libraries of a current Arch system and stops the bundle;
# NO_STRIP=true skips that step.
#
# Tauri's bundle carries Ubuntu's libwayland-*; next to a newer system's graphics driver they break
# WebKit's EGL setup ("Could not create default EGL display: EGL_BAD_PARAMETER", seen on SteamOS
# 3.9). The repack drops them, so the system's own copies load.
set -euo pipefail
export NO_STRIP="${NO_STRIP:-true}"
export PATH="$HOME/.local/node/bin:$HOME/.cargo/bin:$PATH"
app="$(cd "$(dirname "$0")/.." && pwd)"
cd "$app"
[ -d node_modules ] || npm ci --no-audit --no-fund
npx tauri build
bundle="$app/src-tauri/target/release/bundle/appimage"
image="$(ls -t "$bundle"/*.AppImage | head -1)"
tools="$HOME/.cache/reeflect-appimagetool"
if [ ! -x "$tools/squashfs-root/usr/bin/appimagetool" ]; then
  mkdir -p "$tools" && cd "$tools"
  "$HOME/.cache/tauri/linuxdeploy-plugin-appimage.AppImage" --appimage-extract >/dev/null
fi
work="$(mktemp -d)"
cd "$work"
"$image" --appimage-extract >/dev/null
rm -f squashfs-root/usr/lib/libwayland-{client,cursor,egl,server}.so*
ARCH=x86_64 "$tools/squashfs-root/usr/bin/appimagetool" --no-appstream squashfs-root "$image" >/dev/null
rm -rf "$work"
echo "built $image"
