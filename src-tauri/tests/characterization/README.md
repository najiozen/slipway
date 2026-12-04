# A0 characterization tests

These are library unit tests, loaded by the `#[cfg(test)]` module in `src/lib.rs`.
They are kept in a subdirectory of `tests/` to avoid Cargo discovering them as
integration crates. No new dependency, HTTP server, Git command, credentials,
Tauri application, or agent executable is needed by these tests.

Run from `src-tauri`:

```sh
cargo test --lib --offline characterization
```

Golden files are compared as bytes, including all whitespace and the presence or
absence of a final newline. Missing files are generated automatically. After
reviewing an intentional behavior change, regenerate existing files with:

```sh
SLIPWAY_BLESS=1 cargo test --lib --offline characterization
```

Run again without `SLIPWAY_BLESS` to verify comparison. Committed golden files must
be present when checking behavior across a refactor; a missing file bootstraps
rather than detecting a regression.

Inputs use reserved `example.test` URLs, an imaginary ABC project, and synthetic
account names. JSON fixtures cover MR state/head/pipeline variants, unsorted
pipeline IDs, required/allowed failures, runner failure reasons, comments, custom
fields, and directional dependencies. `gitlab-job-traces.json` is a **test
envelope** containing job IDs and trace text: GitLab's trace endpoint returns raw
text, not this JSON shape. The `infra` fields in the envelope are expected test
results, not GitLab response fields.

The coding snapshots deliberately use issues without comments. Rendering comment
timestamps uses `chrono::Local`; omitting them keeps these snapshots independent
of the machine's time zone. Comment parsing (timestamps, trimming, filtering,
stable ordering) is asserted separately against JSON, without rendering dates.

Two production blocks cannot be called in isolation under A0's restriction that
only visibility may change:

- Full YouTrack `Value -> Issue` conversion lives inside the HTTP pagination loop
  in `fetch_issues`. The existing callable pieces (`field`, `valid_issue_id`,
  `issue_comments`, `open_dependencies`) are tested directly. No copied converter
  is presented as coverage of the production conversion.
- The `Bug -> fix/`, other types `-> feature/` branch expression is inline in
  `enqueue_after`, which publishes state and launches a workflow. The actual
  `slug` function is tested, including Turkish characters and the 50-byte limit;
  the complete branch expression is not independently executed. Coding snapshots
  contain explicit branch inputs and do not claim to test their generation.

`scope_guess` breaks equal weighted votes by randomized `HashMap` iteration.
Golden examples avoid ties; a separate test allows the two current possible
winners rather than asserting deterministic behavior that does not exist.

The original suite contains one Git-using test
(`agent::tests::fallback_warns_about_uncommitted_codex_changes`), which must be
filtered out when Git is forbidden. In the managed sandbox, the baseline also
has 12 failures from local TCP binding or process inspection being denied.
Those existing tests are not modified or marked ignored by A0.

The widest passing run in this sandbox, excluding those 12 environment failures
and the Git-using test, is:

```sh
cargo test --lib --offline -- \
  --skip agent::tests::fallback_warns_about_uncommitted_codex_changes \
  --skip claude::tests::close_kills_claude_tree_and_spares_neighbours \
  --skip claude::tests::without_group_identity_only_the_child_is_killed \
  --skip tests::ci_slot_refresh \
  --skip tests::latest_pipeline_permission_denial_stops_job_at_once \
  --skip tests::latest_pipeline_transient_error_and_missing_pipeline_are_distinct \
  --skip tests::undecodable_gitlab_body_is_a_transient_read
```

A0 adds 37 tests to the original 300. The filtered run has 323 passing tests,
1 previously ignored live-data test, and 13 filtered tests; it does not claim the
unfiltered suite is green in this sandbox.
