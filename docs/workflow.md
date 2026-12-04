# Slipway workflow

This document describes what Slipway does with a job from start to finish, which states a job goes through, when
it stops for a human, and how local checks are wired in. Repository-specific policy (commit format, merge request
template, review roles, stop globs) comes from the project profile; see
[profile.example.toml](profile.example.toml).

## Flow

```
issue -> worktree + branch -> coding agent (code + tests) -> local checks
      -> independent completeness review -> stage only the reported files -> commit
      -> sync with base branch -> push -> ready merge request / pull request
      -> watch CI -> on failure: agent fix round, new commit -> green -> done
```

### Agent report

Every agent round ends with a structured JSON report: `files`, `commit_title`, `commit_body`, merge request
sections, and flags for added migrations, sensitive ("magnet") files, new environment variables and prompt text
changes. Only files listed in `files` are staged. A change in the worktree that the report does not list opens a
fix round instead of being committed.

### Local checks

Slipway runs the configured check script with bash:

```
bash <check_script> <worktree> origin/<base_branch> <run_dir>/out.json
```

with `SLIPWAY_BASE_BRANCH`, `SLIPWAY_ISSUE`, `SLIPWAY_NODE_BIN` (when a Node folder is set) and
`SLIPWAY_CONTRACT_DRIFT` in the environment. The script writes a summary (`out.json`, step logs, JUnit files) into its own run folder, so
concurrent jobs do not overwrite each other. Without a check script, a fallback test command runs with `sh -c`
(Git Bash on Windows).

Optional scripts next to the check script:

- `deps.sh <worktree>`: installs dependencies for a fresh worktree.
- `preflight.sh --fix <worktree>`: repairs the environment (Docker reachability, VM memory, images, disk) before a
  check run. Only one preflight runs at a time.
- A baseline script that re-runs failing tests on the base branch.

Failing tests are classified as **related**, **already failing on the base branch** or **flaky**. Only related
failures go back to the agent; the others are listed in the merge request's testing section.

### Visual verification (optional)

For changes that can affect appearance (CSS, theme, shared components, layout), the agent can run a visual check
script that serves the worktree's UI, signs in with a test account, captures light and dark screenshots of the
routes and compares them pixel by pixel with the base branch. Regressions are fixed; intentional differences are
noted in the merge request. The test account comes from a `visual.env` file (`A11Y_USER`, `A11Y_PASSWORD`) next to
the checks folder or from the `visual_env_file` setting.

### Base branch freshness

A job branches from the current tip of `origin/<base_branch>`. Before pushing, Slipway fetches again. If the base
moved, the branch is rebased (not yet pushed) or merged (already pushed); the agent resolves conflicts. If the
update changed the tree, local checks run again on the new base.

### Broken base branch

If the jobs that fail on the merge request also fail in the latest pipeline of the base branch, Slipway does not
retry and does not open an agent round. The job waits in `base_broken` and the merge request description gets a
note. When those jobs turn green on the base, Slipway syncs the branch and continues on its own. "Sync base now" is
a manual retry and counts towards `retries`. If the merge request is merged, the job closes; if it is closed
without merging, the wait ends. Jobs that report test names are compared test by test; jobs without test names
(contract checks, builds) match by job name only when neither side reports test names.

### Broken pipeline

The first time CI fails on a commit, the pipeline is retried once (flaky test suspicion). If it fails again, a CI
fix round opens. In a CI fix round the agent may fix an unrelated flaky test only with the smallest change in the
test file, noted in the merge request. If the agent reports a failure that needs no code change, the pipeline is
retried (at most 3 times per commit). If the pipeline of a finished job's open merge request breaks later, the job
reopens automatically.

### Completeness review

A separate, read-only agent session checks that every request in the issue description has a counterpart in the
diff. Missing items open a fix round.

### Commit and merge request

The commit title is also the merge request title. Its format, the branch prefixes per issue type and the merge
request template come from the project profile. No AI signature or co-author trailer is added.

### Eligible issues

Startable issue types are configurable (default Bug, Feature, Task). Issues in done, review, testing or closed
states are not picked up. The tracker gets two writes: the configured "in progress" state when a job starts and a
comment with the merge request link when it is opened. Later transitions are left to CI or the team.

## Job states

| State | Meaning |
|---|---|
| `coding` / `fixing` / `ci_fixing` | The agent is implementing, fixing local check failures or fixing CI |
| `checking_local` | The check script is running |
| `reviewing` | Independent completeness review |
| `staging` / `committing` / `syncing_base` / `pushing` | Git steps |
| `awaiting_approval` | "Ask before push" is on; the commit is ready and waits for "Send push and MR" |
| `creating_mr` / `watching_ci` | The merge request is being opened or CI is being watched (other jobs can start meanwhile) |
| `done` | CI is green, the merge request is ready for review |
| `needs_attention` | Stopped; the reason is shown in the job panel |

A job that is waiting, stopped or finished can be sent back to the agent with a free-form instruction ("Send back to
agent"); from the command line: `--rework <ISSUE> "instruction"`.

### Stop reasons

- `migration_added`, `magnet_files`, `diff_too_large`: need human approval by policy. "Approve and continue"
  resumes the job where it stopped.
- `secret_files`, `claude_blocked`, `unlisted_changes`, `max_*_rounds`, `merge_conflict`, `pipeline_timeout`:
  need manual review. "Continue" resumes the agent session.
- `infra_error`: Docker, Node.js or runner image problem. Not a code problem; no agent round is spent.

## Agent permissions

The agent works only inside the worktree. For Claude Code this means `--permission-mode dontAsk` and
`--setting-sources project`. Shell access is allowed, but commit, push, stash, checkout, reset, rebase, merge,
package installation, direct docker use, curl, wget, ssh and sudo are denied. The agent runs tests itself through
the commands named in the profile (for example `npx tsc --noEmit`, `npx vitest run <dir>`, or a containerised
backend test wrapper).

## Defaults

Ask before push and merge request: on (turn off for fully automatic runs). Fix rounds 3, completeness reviews 2,
CI fix rounds 3, diff limit 400 lines (warning), agent turn limit 120, agent time limit 60 min, check time limit
45 min, pipeline wait 90 min, squash and delete source branch on.

## Command-line flags

`--rework <ISSUE> "<instruction or file>"`, `--close`, `--approve`, `--after`, `--start`, `--retry`. Interrupted
jobs resume on the next start when `auto_resume` is on.
