#!/usr/bin/env bash
# Portable build: runs `tauri build` with the node/npm and cargo found on PATH (output name comes from
# tauri.conf.json productName). No fixed paths or signing identity. Release signing is configured through
# environment variables in CI (.github/workflows/release.yml). Local macOS shortcut: scripts/local-macos-build.sh
# Usage: scripts/build.sh                 (default bundles for the current platform)
#        scripts/build.sh --bundles app
set -euo pipefail
cd "$(dirname "$0")/.."
exec npm run tauri build -- "$@"
