# Contributing to Slipway

## Development setup

Requirements: Git, Node.js 20, Rust stable and the
[Tauri 2 prerequisites](https://v2.tauri.app/start/prerequisites/) for your operating system. On Linux that means
the WebKitGTK 4.1 development packages, for example on Debian/Ubuntu:

```sh
sudo apt-get install libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev libxdo-dev libssl-dev build-essential file
```

Then:

```sh
npm ci
npm run tauri dev
```

Layout:

- `src/`: user interface (TypeScript, Vite).
- `src-tauri/src/`: Rust core. `lib.rs` holds the job flow and Tauri commands; `providers.rs` defines the
  `IssueTracker` and `CodeHost` traits with `youtrack.rs`, `jira.rs`, `gitlab.rs` and `github.rs` as
  implementations; `agent/` holds the agent backends (Claude Code, Codex, Gemini CLI, opencode), the registry and
  the fallback chain; `rules.rs` holds pure decision functions; `platform.rs` holds operating system differences;
  `profile.rs` the project profile; `model.rs` the settings schema and its migrations.
- `docs/`: workflow description and the profile example.

## Test gate

Every change must pass, from the repository root:

```sh
npx tsc --noEmit
cd src-tauri
cargo check --lib        # no warnings
cargo test --lib         # all green
```

CI (`.github/workflows/ci.yml`) runs the same on macOS, Windows and Linux, plus `cargo clippy` as a report.

Testing conventions:

- Put decisions in pure functions (mostly `rules.rs`) and test them directly.
- HTTP providers are tested against an in-process fake API (see `fake_api` in the `youtrack.rs` tests and the
  same pattern in `jira.rs` and `github.rs`). Tests never call real servers.
- Golden fixtures in `src-tauri/tests/fixtures/golden` pin prompts and merge request output. A change that alters them must
  be intentional and explained in the pull request. Refresh them with
  `SLIPWAY_BLESS=1 cargo test --lib --offline characterization` and review the diff.
- `src-tauri/tests/fixtures/profiles/sample-tr.toml` is a fully configured, Turkish-language team profile used by
  tests that need every optional profile section.
- Tests that need Unix tools (`/bin/sh`, `ps`) are marked `#[cfg(unix)]`.
- Tests must not write outside a temporary directory.

## Profile system

Repository policy is not hard-coded. It lives in a `ProjectProfile` (`src-tauri/src/profile.rs`) that is loaded
from, highest priority first: the user's local `profile_path` file, `.slipway/profile.toml` in the target
repository, and the built-in generic profile. Fields merge one by one; unknown keys are rejected so typos show up
in the connection check. When you add policy, add a profile field with a generic default instead of a constant,
document it in `docs/profile.example.toml` and cover the merge in `profile.rs` tests.

## Platform code

Operating system differences go through `src-tauri/src/platform.rs` (home directory, PATH separator, bash lookup,
sleep inhibitor, Colima, Claude credentials file). Use `#[cfg(unix)]` / `#[cfg(windows)]` for code that does not
compile everywhere and keep the macOS behaviour unchanged when adding a Windows or Linux path.

## Building packages

`scripts/build.sh` runs `tauri build` with whatever Node.js and Rust are on `PATH`. Packages must be built on their
target operating system. Signed release builds come from `.github/workflows/release.yml`. On macOS,
`scripts/local-macos-build.sh` adds an optional Node.js folder (`SLIPWAY_NODE_BIN`), a `hdiutil` retry shim for DMG
creation and an optional local signing identity from your keychain (`SLIPWAY_SIGN_IDENTITY`, for example
`SLIPWAY_SIGN_IDENTITY="My Local Cert" scripts/local-macos-build.sh`). Without it the build is unsigned.

## Pull requests

- Keep changes focused; one topic per pull request.
- Describe what changed, how it was tested, and any behaviour change for existing setups.
- Keep user-facing interface text short and functional; route it through the interface's translation files.

By contributing you agree that your contributions are licensed under the Apache License, Version 2.0.
