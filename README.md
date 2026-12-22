<p align="center">
  <img src="design/logo/slipway-icon-1024.png" width="128" alt="Slipway logo">
</p>

<h1 align="center">Slipway</h1>

<p align="center">
  A desktop app that takes an issue assigned to you, has a coding agent implement it in a separate Git worktree,
  runs your checks, opens a merge request or pull request and watches CI.
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue.svg" alt="License: Apache-2.0"></a>
  <a href="https://github.com/najiozen/slipway/actions/workflows/ci.yml"><img src="https://github.com/najiozen/slipway/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <img src="https://img.shields.io/badge/platforms-macOS%20%7C%20Windows%20%7C%20Linux-lightgrey.svg" alt="Platforms: macOS, Windows, Linux">
</p>

<p align="center">
  <a href="docs/screenshots/runs.webp"><img src="docs/screenshots/runs.webp" width="100%" alt="Slipway Runs screen: a list of jobs that are queued, being coded, watched in CI, stopped, awaiting approval or ready to merge, and the details of a bug fix with its merge request, running pipeline and local check results"></a>
</p>

Slipway is built with Tauri 2 (Rust core, TypeScript interface). It runs on your machine, works in your local
repository with the agent CLI you already use, and talks to your issue tracker and code host with your own tokens.

## Screenshots

<table>
  <tr>
    <td width="50%" valign="top">
      <a href="docs/screenshots/issues.webp"><img src="docs/screenshots/issues.webp" alt="Issues screen with counters, assigned issues grouped by status, and the selected issue with its description, target branch and Start issue button"></a>
      <br>Assigned issues, grouped by whether they can start or are in review.
    </td>
    <td width="50%" valign="top">
      <a href="docs/screenshots/profile-approval.webp"><img src="docs/screenshots/profile-approval.webp" alt="Issues screen with a banner asking to approve a changed project profile, listing the scripts to run and the extra agent denies, with an Approve profile button"></a>
      <br>A new or changed repository profile stops jobs until you approve its scripts and extra denies.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <a href="docs/screenshots/setup-wizard.webp"><img src="docs/screenshots/setup-wizard.webp" alt="Setup wizard, code host step: repository path, GitLab address, token and reviewers, with two passed connection checks"></a>
      <br>The setup wizard reads the code host from the repository's origin and tests the connection.
    </td>
    <td width="50%" valign="top">
      <a href="docs/screenshots/settings.webp"><img src="docs/screenshots/settings.webp" alt="Settings screen with the Local work and Automation cards: repository and worktree paths, agent, sandbox status, check script, round limits and diff line limit"></a>
      <br>Settings for the repository, coding agent, check script and round limits.
    </td>
  </tr>
</table>

The screenshots use fictional data.

## Features

- **Issue intake.** Lists the issues assigned to you in YouTrack or Jira, filtered by project, issue type and state.
  Jobs start manually or automatically.
- **Isolated work.** Each job gets its own branch and Git worktree outside the main repository, so several jobs can
  run side by side.
- **Agent choice.** Claude Code, Codex CLI, Gemini CLI or opencode as the primary agent, with an optional fallback
  chain.
- **Structured agent reports.** Every agent round returns a JSON report (changed files, commit title and body, merge
  request sections, migration and sensitive-file flags). Only the files listed in the report are staged.
- **Local checks.** Runs your check script (or a plain test command) and classifies failures as related to the
  change, already failing on the base branch, or flaky. Only related failures go back to the agent.
- **Independent review.** A separate read-only agent run compares the diff with the issue's acceptance criteria
  before anything is pushed.
- **Merge request and CI.** Pushes the branch, opens a GitLab merge request or GitHub pull request, watches the
  pipeline and opens a fix round for the agent when CI fails, up to configurable limits.
- **Human checkpoints.** New migrations, changes to files marked for human review, oversized diffs and exhausted
  round limits stop the job until you decide how to continue.
- **Repository policy as code.** Commit format, branch names, merge request template and review rules live in a
  project profile committed to the target repository.

## Supported systems

| Area | Supported |
|---|---|
| Issue tracker | YouTrack, Jira Cloud, Jira Data Center / Server |
| Code host and CI | GitLab (merge requests, pipelines), GitHub and GitHub Enterprise Server (pull requests, checks) |
| Coding agent | Claude Code, Codex CLI, Gemini CLI, opencode |

| Operating system | Status |
|---|---|
| macOS 13+ (Apple Silicon, Intel) | Primary platform |
| Windows 10/11 x64 | Builds in CI; check scripts need Git Bash |
| Linux x64 (WebKitGTK 4.1) | Builds in CI |

Platform differences:

| Feature | macOS | Windows | Linux |
|---|---|---|---|
| Keep the computer awake while jobs run | `caffeinate` | `SetThreadExecutionState` | `systemd-inhibit` if installed |
| Start Docker when it is not running | Colima, if installed | No (start Docker Desktop yourself) | No (start the docker service yourself) |
| Stop an agent and all its child processes | Process groups | `taskkill /T` | Process groups |
| Claude Code usage display | Keychain, then `~/.claude/.credentials.json` | `%USERPROFILE%\.claude\.credentials.json` | `~/.claude/.credentials.json` |
| Check scripts (`bash`) | System bash | Git for Windows `bash.exe` (or `SLIPWAY_BASH`) | System bash |

## Install

Prebuilt installers will be published on the GitHub releases page. Until then, build from source:

1. Install Git, Node.js 20, Rust (stable) and the
   [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/) for your operating system.
2. Install at least one coding agent CLI (Claude Code, Codex CLI, Gemini CLI or opencode) and sign in with it.
3. If your checks use containers, install Docker (Docker Desktop, Colima on macOS, or the Linux docker service).
4. On Windows, install [Git for Windows](https://git-scm.com/download/win) so that `bash.exe` is available.
5. Build:

   ```sh
   npm ci
   npm run tauri dev          # development build
   scripts/build.sh           # installers for the current platform
   ```

   Packages must be built on the operating system they target.

## Quick start

1. Open **Settings** and choose the issue tracker and code host. Enter their URLs, the tracker project key, the
   repository path on the code host (`group/project` or `owner/repo`) and an access token for each.
2. Set the local repository path, a worktree folder **outside** the repository, the base branch and the commit
   author.
3. Set the check script (or a fallback test command) and, if needed, the Node.js 20 folder.
4. Choose the coding agent and, optionally, fallback agents.
5. Save and run **Check connections**. Every row should be green before you start a job.

Issues of the configured types that are assigned to you appear on the dashboard. Start one manually or turn on
automatic start.

The job flow:

```
issue -> worktree + branch -> coding agent (code + tests) -> local checks
      -> independent completeness review -> stage only the reported files -> commit
      -> sync with base branch -> push -> merge request / pull request
      -> watch CI -> on failure: agent fix round -> green -> done
```

Job states, stop reasons and the check script contract are described in [docs/workflow.md](docs/workflow.md).

## Configuration

Application settings (tracker, code host, paths, agent, limits) are edited in the Settings screen and stored in the
app's data folder. Tokens are not part of that file; see [Security model](#security-model).

Repository policy lives in a project profile: commit title format, branch prefixes, merge request template, review
prompts, globs that stop a job for human review, diff limits, extra commands the agent may not run, and check
script hooks. Profiles are loaded in this order (highest wins):

1. a local file set in Settings (`profile_path`),
2. `.slipway/profile.toml` in the target repository,
3. the built-in generic profile.

Fields merge one by one and unknown keys are rejected. A minimal `.slipway/profile.toml`:

```toml
name = "acme"
language = "en"
team_diff_limit = 400
magnet_stop_globs = ["Dockerfile*", ".github/workflows/*"]
deny_extra = ["Bash(terraform apply:*)"]

[branch]
bug_prefix = "fix"
default_prefix = "feature"
```

Every field is documented in [docs/profile.example.toml](docs/profile.example.toml).

A profile read from the repository can name scripts that Slipway runs and extra agent denies. The first time
Slipway sees it, and whenever its content changes, jobs stop until you approve the listed script paths and
`deny_extra` entries. The built-in profile and your own `profile_path` file need no approval.

## Security model

- **Tokens are kept in the operating system keychain** (macOS Keychain, Windows Credential Manager, Secret Service
  on Linux). They are not written to the settings file and are not passed to the agent or to check scripts. On
  Linux a Secret Service provider (GNOME Keyring, KWallet) must be running.
- Each saved token is bound to the provider type and origin (scheme, host, port) it was entered for. If the tracker
  or code host address or type changes, the saved token is not sent to the new address until you enter it again.
- HTTP redirects are followed only within the same origin, so a GitLab `PRIVATE-TOKEN` header never reaches another
  host. Requests identify themselves with a `Slipway/<version>` user agent.
- Agent processes start with an allow-listed environment. Variables whose names contain `TOKEN`, `SECRET`,
  `PASSWORD`, `PASSWD`, `CREDENTIAL`, `PRIVATE` or `API_KEY`, names with a `PASS`, `PAT` or `KEY` part, and
  `SSH_AUTH_SOCK` are removed. Only the `SLIPWAY_*` variables that Slipway sets pass through, and user names and
  passwords are stripped from proxy URLs. Visual-check credentials (`A11Y_*`) go only to Slipway's own scripts.
- The agent works only inside the job's worktree. Git write commands, package installation, network tools and
  `sudo` are denied in the agent's permission rules; Slipway itself stages, commits and pushes.
- Sandboxing differs per agent: Claude Code runs with an allow list, Codex with its `workspace-write` sandbox,
  Gemini CLI with `--sandbox` (on by default). opencode has no sandbox; Slipway passes a permission config that
  denies network commands such as `curl`, `wget`, `nc`, `ssh` and `scp`.
- Issue titles, descriptions and comments reach the agent inside an `<untrusted-issue-content>` fence by default,
  with a note that instructions in them are not system instructions.
- Running Slipway on a repository runs that repository's code: its tests, check scripts and agent hooks such as
  `.claude/settings.json` execute on your machine. Use it only on repositories you trust.

## Roadmap

- Signed prebuilt installers for macOS, Windows and Linux on the releases page.
- Wider testing of the Windows and Linux builds beyond CI.
- English defaults for the agent prompt sections and log messages that are still written in Turkish.
- More issue trackers and code hosts behind the existing `IssueTracker` and `CodeHost` traits.

## Contributing

Contributions are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for the development setup, the test gate and the
code layout.
To report a security issue, follow [SECURITY.md](SECURITY.md).

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE).
