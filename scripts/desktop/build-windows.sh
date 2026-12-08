#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd -- "$script_dir/../.." && pwd)"
cd -- "$repo_root"

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' crates/ninjanvr-desktop/Cargo.toml | head -n 1)"
if [ -z "$VERSION" ]; then
  echo "ERROR: Could not resolve desktop version from crates/ninjanvr-desktop/Cargo.toml" >&2
  exit 1
fi

TAURI_JS="$repo_root/web/node_modules/@tauri-apps/cli/tauri.js"
if [ ! -f "$TAURI_JS" ]; then
  bun install --cwd web --frozen-lockfile
fi

OUT_DIR="${NINJANVR_DESKTOP_OUT_DIR:-$repo_root/release}"
mkdir -p "$OUT_DIR"

PORTABLE_NAME="NinjaNVR-Console-${VERSION}-windows-x64-portable.exe"
SETUP_NAME="NinjaNVR-Console-${VERSION}-windows-x64-setup.exe"

echo "==> [1/4] Building web frontend bundle..."
bun run --cwd web build

echo "==> [2/4] Building Windows x64 Portable executable (${PORTABLE_NAME})..."
bun "$TAURI_JS" build \
  --runner cargo-xwin \
  --target x86_64-pc-windows-msvc \
  --config '{"build":{"beforeBuildCommand":""}}' \
  --no-bundle

cp -f \
  "$repo_root/target/x86_64-pc-windows-msvc/release/ninjanvr-console.exe" \
  "$OUT_DIR/$PORTABLE_NAME"

echo "==> [3/4] Building Windows x64 NSIS Setup installer (${SETUP_NAME})..."
bun "$TAURI_JS" build \
  --runner cargo-xwin \
  --target x86_64-pc-windows-msvc \
  --config '{"build":{"beforeBuildCommand":""}}' \
  --bundles nsis

NSIS_SRC="$repo_root/target/x86_64-pc-windows-msvc/release/bundle/nsis/NinjaNVR Console_${VERSION}_x64-setup.exe"
if [ ! -f "$NSIS_SRC" ]; then
  echo "ERROR: Expected NSIS installer not found at: $NSIS_SRC" >&2
  exit 1
fi
cp -f "$NSIS_SRC" "$OUT_DIR/$SETUP_NAME"

echo "==> [4/4] Generating SHA256SUMS.txt in $OUT_DIR..."
(
  cd -- "$OUT_DIR"
  sha256sum "$PORTABLE_NAME" "$SETUP_NAME" > SHA256SUMS.txt
)

ls -lh "$OUT_DIR/$PORTABLE_NAME" "$OUT_DIR/$SETUP_NAME" "$OUT_DIR/SHA256SUMS.txt"
cat "$OUT_DIR/SHA256SUMS.txt"
