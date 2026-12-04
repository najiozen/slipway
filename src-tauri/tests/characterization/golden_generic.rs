//! Generic (built-in) profile snapshots. Snapshots of the fully configured sample profile live in golden.rs.
use super::support::golden;
use super::{issue, prompts, rules, *};
use crate::profile::ProjectProfile;
use std::fmt::Write;

fn generic() -> ProjectProfile { ProjectProfile::generic() }

fn report() -> ClaudeReport {
    ClaudeReport {
        status: "done".into(),
        mr: MrSections {
            what: "Opening an empty catalog shows a descriptive error.".into(),
            tests_run: vec![TestRun { command: "npm test -- catalog".into(), result: "4 passed".into() }],
            red_evidence: Some("`empty_catalog` failed with the fix disabled.".into()),
            notes: "Empty-data behaviour now matches the API contract.".into(),
            out_of_scope: vec!["Email notification".into()],
            ..MrSections::default()
        },
        criteria: vec![CriterionCheck { criterion: "Empty data returns an error".into(), status: "met".into(), evidence: "`empty_catalog` test".into() }],
        ..ClaudeReport::default()
    }
}

#[test]
fn generic_mr_full_text() {
    let mut out = rules::mr_description_profile(&generic(), &issue("ABC-201", "Bug", "Empty catalog shows an error"), &report(), &[], "main", 87, &[], &[], 400);
    out.push_str("\n=== empty catalog ===\n");
    out.push_str(&rules::mr_description_profile(&generic(), &issue("ABC-202", "Feature", "Old record"), &ClaudeReport::default(), &[], "main", 0, &[], &[], 0));
    golden("generic-mr.txt", out);
}

#[test]
fn generic_coding_full_text() {
    let issue = issue("ABC-201", "Bug", "Empty catalog shows an error");
    // Decision/migration numbers are ignored: those sections are disabled in the generic profile.
    golden("generic-coding.txt", prompts::coding_profile(&generic(), &issue, "fix/ABC-201-empty-catalog", "main", "/opt/slipway/checks", Some(24), Some(42), 0));
}

#[test]
fn generic_roles_full_text() {
    let mut out = String::new();
    for role in ["orchestrator", "implementer", "helper", "verifier"] {
        writeln!(out, "=== {role} ===\n{}", prompts::role_prompt(&generic(), role)).unwrap();
    }
    golden("generic-roles.txt", out);
}

#[test]
fn generic_commit_and_branch_table() {
    let p = generic();
    let mut out = String::from("# commit_title_valid\n");
    for title in ["feat(catalog): share product link", "fix: handle empty data", "feat(api)!: drop v1 endpoint",
        "chore(deps): bump regex", "feat(catalog): share product link (ABC-201)", "Feat(catalog): share", "feat(Catalog): x share",
        "feat(catalog): ab", "fix(catalog): Claude output kept", "update stuff"] {
        writeln!(out, "{}\t{}", rules::commit_title_valid_profile(&p, title, "ABC-201"), json!(title)).unwrap();
    }
    out.push_str("# fallback_commit_title\n");
    for (kind, summary, scope) in [("Bug", "Empty catalog opens.", "catalog"), ("Feature", "Share product link", ""), ("Task", "Tidy imports", "core")] {
        writeln!(out, "{} => {}", json!([kind, summary, scope]), json!(rules::fallback_commit_title_profile(&p, &issue("ABC-201", kind, summary), scope))).unwrap();
    }
    out.push_str("# scope_guess\n");
    let cases: &[&[&str]] = &[&[], &["src/catalog/view.ts", "src/catalog/model.ts", "README.md"], &["backend/app/modules/catalog/service.py"], &["docs/a.md"]];
    for paths in cases {
        let paths: Vec<String> = paths.iter().map(|s| s.to_string()).collect();
        writeln!(out, "{} => {}", json!(paths), json!(rules::scope_guess_profile(&p, &paths))).unwrap();
    }
    out.push_str("# commit_message\n");
    let mut r = report();
    r.commit_title = "fix(catalog): show error for empty catalog".into();
    r.commit_body = "Empty catalogs crashed the viewer.".into();
    writeln!(out, "{}", rules::commit_message_profile(&p, &r, &issue("ABC-201", "Bug", "Empty catalog"), "catalog", 1)).unwrap();
    out.push_str("# branch_prefix\n");
    for kind in ["Bug", "Feature", "Task"] { writeln!(out, "{kind} => {}", p.branch_prefix(kind)).unwrap(); }
    out.push_str("# disabled features\n");
    writeln!(out, "migration={} decisions={} bench={} checks={} magnet_stop={:?} deny_extra={:?}", p.migrations.is_some(), p.decisions.is_some(),
        p.bench.is_some(), p.checks.is_some(), p.magnet_stop_globs, p.deny_extra).unwrap();
    writeln!(out, "is_new_migration(backend/alembic/versions/100_x.py)={}", rules::is_new_migration_profile(&p, "backend/alembic/versions/100_x.py", "??")).unwrap();
    writeln!(out, "bench_needed(backend/app/x.py)={}", rules::bench_needed_profile(&p, &["backend/app/x.py".into()])).unwrap();
    golden("generic-commit-branch.txt", out);
}
