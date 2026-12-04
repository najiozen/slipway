#!/usr/bin/env bash
# Local macOS developer build (output: Slipway.app). Adds three things to the generic build (scripts/build.sh):
#   - an optional Node.js 20 folder prepended to PATH (SLIPWAY_NODE_BIN; when unset, the node on PATH is used),
#   - an hdiutil wrapper for DMG creation (scripts/shims/hdiutil retries `detach`),
#   - a local code signing identity from the keychain (SLIPWAY_SIGN_IDENTITY; when unset, the build is not signed).
# Usage: scripts/local-macos-build.sh                   (.app + .dmg)
#        scripts/local-macos-build.sh --bundles app
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ "$(uname -s)" != "Darwin" ]]; then echo "This script is for macOS only; use scripts/build.sh." >&2; exit 1; fi
NODE_PATH_PREFIX=""
if [[ -n "${SLIPWAY_NODE_BIN:-}" ]]; then NODE_PATH_PREFIX="$SLIPWAY_NODE_BIN:"; fi
export PATH="$PWD/scripts/shims:${NODE_PATH_PREFIX}$HOME/.cargo/bin:$PATH"
# The Tauri CLI reads the signing identity from this variable (tauri.conf.json has no fixed identity).
if [[ -n "${SLIPWAY_SIGN_IDENTITY:-}" ]]; then export APPLE_SIGNING_IDENTITY="$SLIPWAY_SIGN_IDENTITY"; fi
exec scripts/build.sh "$@"
