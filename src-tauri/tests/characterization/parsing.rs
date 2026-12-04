use super::*;

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[test]
fn pipeline_preserves_all_public_fields() {
    let pipelines = fixture("gitlab-pipelines.json");
    let parsed = rules::pipeline_from_value(&pipelines[0]).unwrap();
    assert_eq!(
        json!(parsed),
        json!({
            "id": 410, "sha": HEAD, "status": "failed",
            "web_url": "https://gitlab.example.test/demo/app/-/pipelines/410",
            "updated_at": "2026-11-20T09:02:00Z", "failed_jobs": [],
        })
    );
}

#[test]
fn pipeline_requires_unsigned_id_and_defaults_missing_or_wrongly_typed_fields() {
    for raw in [
        Value::Null,
        json!({}),
        json!({"id": "410"}),
        json!({"id": -1}),
        json!({"id": 1.5}),
    ] {
        assert!(rules::pipeline_from_value(&raw).is_none(), "{raw}");
    }
    for raw in [
        json!({"id": 0}),
        json!({"id": 0, "sha": false, "status": 1, "web_url": null, "updated_at": []}),
    ] {
        assert_eq!(
            json!(rules::pipeline_from_value(&raw).unwrap()),
            json!({
                "id": 0, "sha": "", "status": "", "web_url": "", "updated_at": "", "failed_jobs": [],
            })
        );
    }
}

#[test]
fn pipeline_selection_uses_highest_id_for_exact_sha() {
    let pipelines = fixture("gitlab-pipelines.json");
    let mut list = pipelines.as_array().unwrap().clone();
    assert_eq!(rules::pick_pipeline(&list, HEAD).unwrap().id, 412);
    list.reverse();
    assert_eq!(rules::pick_pipeline(&list, HEAD).unwrap().id, 412);
    assert_eq!(rules::pick_pipeline(&list, OTHER).unwrap().id, 415);
    assert!(rules::pick_pipeline(&list, "missing-sha").is_none());
    assert!(rules::pick_pipeline(&list, "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA").is_none());
    assert!(rules::pick_pipeline(&[], HEAD).is_none());
}

#[test]
fn failed_jobs_preserve_fields_order_and_allow_failure_partition() {
    let jobs = fixture("gitlab-pipeline-jobs.json");
    let (blocking, tolerated) = rules::select_failed_jobs(jobs.as_array().unwrap());
    assert_eq!(
        json!(blocking),
        json!([
            {"id":501,"name":"backend-unit","stage":"test","allow_failure":false,"web_url":"https://gitlab.example.test/demo/app/-/jobs/501","failure_reason":"script_failure"},
            {"id":502,"name":"frontend-check","stage":"test","allow_failure":false,"web_url":"https://gitlab.example.test/demo/app/-/jobs/502","failure_reason":"runner_system_failure"},
            {"id":506,"name":"integration","stage":"test","allow_failure":false,"web_url":"https://gitlab.example.test/demo/app/-/jobs/506","failure_reason":""},
            {"id":508,"name":"contract-check","stage":"test","allow_failure":false,"web_url":"https://gitlab.example.test/demo/app/-/jobs/508","failure_reason":""},
        ])
    );
    assert_eq!(
        json!(tolerated),
        json!([
            {"id":503,"name":"optional-audit","stage":"test","allow_failure":true,"web_url":"https://gitlab.example.test/demo/app/-/jobs/503","failure_reason":"script_failure"},
        ])
    );
}

#[test]
fn malformed_failed_jobs_keep_current_defaults() {
    let (blocking, tolerated) = rules::select_failed_jobs(&[
        Value::Null,
        json!({"status":"success"}),
        json!({"status":"FAILED"}),
        json!({"status":"failed","id":"501","name":null,"stage":5,"allow_failure":"true","web_url":false,"failure_reason":[]}),
    ]);
    assert!(tolerated.is_empty());
    assert_eq!(
        json!(blocking),
        json!([
            {"id":0,"name":"","stage":"","allow_failure":false,"web_url":"","failure_reason":""}
        ])
    );
    let (blocking, tolerated) = rules::select_failed_jobs(&[]);
    assert!(blocking.is_empty() && tolerated.is_empty());
}

#[test]
fn failure_reason_classification_table() {
    let table = fixture("ci-failure-reasons.json");
    for case in table.as_array().unwrap() {
        let reason = case["reason"].as_str().unwrap();
        assert_eq!(
            rules::ci_failure_is_infra(reason),
            case["infra"].as_bool().unwrap(),
            "{reason:?}"
        );
    }
}

#[test]
fn job_trace_classification_uses_runner_markers() {
    let traces = fixture("gitlab-job-traces.json");
    for case in traces.as_array().unwrap() {
        let trace = case["trace"].as_str().unwrap();
        assert_eq!(
            rules::ci_trace_is_infra(trace),
            case["infra"].as_bool().unwrap(),
            "job {}",
            case["job_id"]
        );
    }
}

#[test]
fn job_reason_is_authoritative_and_trace_fallback_uses_job_id() {
    let jobs = fixture("gitlab-pipeline-jobs.json");
    let traces = fixture("gitlab-job-traces.json");
    let traces: Vec<(u64, String)> = traces
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["job_id"].as_u64().unwrap(),
                t["trace"].as_str().unwrap().into(),
            )
        })
        .collect();
    let (blocking, _) = rules::select_failed_jobs(jobs.as_array().unwrap());
    assert!(!rules::ci_failures_all_infra(&blocking, &traces));
    assert!(rules::ci_failures_all_infra(
        &[blocking[1].clone(), blocking[2].clone()],
        &traces
    ));
    assert!(!rules::ci_failures_all_infra(&[], &traces));
    assert!(!rules::ci_failures_all_infra(&[blocking[2].clone()], &[]));
    assert!(!rules::ci_failures_all_infra(
        &[blocking[2].clone()],
        &[(999, traces[2].1.clone())]
    ));
    // A script_failure does not become infrastructure because its log has a marker.
    assert!(!rules::ci_failures_all_infra(
        &[blocking[0].clone()],
        &[(501, traces[2].1.clone())]
    ));
}

#[test]
fn mr_conflict_variants_and_head_matching_table() {
    let mrs = fixture("gitlab-merge-requests.json");
    let expected = [
        (false, false),
        (true, true),
        (true, false),
        (false, false),
        (false, false),
        (true, false),
        (false, false),
        (false, false),
        (false, false),
        (false, false),
    ];
    assert_eq!(mrs.as_array().unwrap().len(), expected.len());
    for (mr, (any, at_head)) in mrs.as_array().unwrap().iter().zip(expected) {
        assert_eq!(rules::mr_conflicts(mr), any, "MR {}", mr["iid"]);
        assert_eq!(
            rules::mr_conflicts_at_head(mr, HEAD),
            at_head,
            "MR {}",
            mr["iid"]
        );
    }
    assert!(rules::mr_conflicts_at_head(&mrs[5], OTHER));
    assert!(!rules::mr_conflicts(&Value::Null));
    assert!(!rules::mr_conflicts_at_head(&json!({}), HEAD));
}

#[test]
fn base_merge_decision_matrix() {
    let mrs = fixture("gitlab-merge-requests.json");
    let clean_local = [
        false, true, true, true, true, true, true, false, false, true,
    ];
    for (mr, expected) in mrs.as_array().unwrap().iter().zip(clean_local) {
        assert_eq!(
            rules::base_merge_needed(true, Some(mr), Some(false)),
            expected,
            "MR {}",
            mr["iid"]
        );
        assert!(rules::base_merge_needed(false, Some(mr), Some(false)));
        assert!(rules::base_merge_needed(true, Some(mr), Some(true)));
        assert!(rules::base_merge_needed(true, Some(mr), None));
    }
    assert!(rules::base_merge_needed(true, None, Some(false)));
    assert!(rules::base_merge_needed(
        true,
        Some(&json!({})),
        Some(false)
    ));
}

#[test]
fn youtrack_custom_fields_are_single_named_values_with_first_match_winning() {
    let issues = fixture("youtrack-issues.json");
    let expected = [
        ("Bug", "Open"),
        ("Feature", "Open"),
        ("Feature", "Open"),
        ("", "Testing"),
        ("", ""),
        ("bug", ""),
    ];
    assert_eq!(issues.as_array().unwrap().len(), expected.len());
    for (item, (kind, state)) in issues.as_array().unwrap().iter().zip(expected) {
        assert_eq!(crate::field(item, "Type"), kind, "{}", item["idReadable"]);
        assert_eq!(crate::field(item, "State"), state, "{}", item["idReadable"]);
        assert_eq!(crate::field(item, "Missing"), "");
    }
    assert_eq!(crate::field(&issues[0], "Assignee"), "");
    assert_eq!(crate::field(&issues[0], "Priority"), "Normal");
    assert_eq!(crate::field(&issues[5], "Priority"), "");
    assert_eq!(crate::field(&issues[0], "type"), "");
}

#[test]
fn youtrack_custom_fields_missing_and_malformed_are_empty() {
    for item in [
        Value::Null,
        json!({}),
        json!({"customFields":null}),
        json!({"customFields":{}}),
        json!({"customFields":[{"name":"Type","value":[{"name":"Bug"}]}]}),
    ] {
        assert_eq!(crate::field(&item, "Type"), "", "{item}");
    }
}

#[test]
fn issue_comments_filter_trim_and_stably_sort() {
    let issues = fixture("youtrack-issues.json");
    let comments = rules::issue_comments(&issues[0]["comments"]);
    assert_eq!(
        json!(comments),
        json!([
            {"author":"fixture-author","created":1795165200000_i64,"text":"Kabul ölçütü: ürün bağlantısı kopyalanabilir."},
            {"author":"fixture-reviewer","created":1795165320000_i64,"text":"Paylaşım yalnız seçilen gruba açık olsun.\nAnonim erişim 403 dönmeli."},
            {"author":"fixture-author","created":1795166000000_i64,"text":"Eş zamanlı ilk not"},
            {"author":"fixture-reviewer","created":1795166000000_i64,"text":"Eş zamanlı ikinci not"},
        ])
    );
}

#[test]
fn issue_comments_defaults_and_case_sensitivity() {
    for raw in [Value::Null, json!({}), json!([])] {
        assert!(rules::issue_comments(&raw).is_empty());
    }
    let comments = rules::issue_comments(&json!([
        {"text":"  Sahipsiz not  "},
        {"text":"Adı farklı otomasyon", "created":"bad", "author":{"login":"GitLab"}},
        {"text":42}, {"text":null},
    ]));
    assert_eq!(
        json!(comments),
        json!([
            {"author":"","created":0,"text":"Sahipsiz not"},
            {"author":"GitLab","created":0,"text":"Adı farklı otomasyon"},
        ])
    );
}

#[test]
fn dependencies_follow_direction_skip_resolved_and_deduplicate_in_order() {
    let issues = fixture("youtrack-issues.json");
    assert_eq!(
        rules::open_dependencies(&issues[0]["links"]),
        vec!["ABC-90", "ABC-92"]
    );
    for item in issues.as_array().unwrap().iter().skip(1) {
        assert!(rules::open_dependencies(&item["links"]).is_empty());
    }
}

#[test]
fn dependencies_keep_current_missing_and_malformed_value_behavior() {
    assert!(rules::open_dependencies(&Value::Null).is_empty());
    assert!(rules::open_dependencies(&json!({})).is_empty());
    assert_eq!(
        rules::open_dependencies(&json!([
            {"linkType":{"sourceToTarget":"DEPENDS ON"}, "issues":[
                {"idReadable":"ABC-90"}, {"idReadable":"ABC-91","resolved":0},
                {"idReadable":"ABC-92","resolved":"1795100000000"}, {"resolved":null},
            ]},
            {"direction":"INWARD","linkType":{"sourceToTarget":"depends on"},"issues":[{"idReadable":"ABC-93"}]},
        ])),
        vec!["ABC-90", "ABC-92"]
    );
}

#[test]
fn issue_id_gate_used_by_fetch_issues() {
    let issues = fixture("youtrack-issues.json");
    let accepted: Vec<&str> = issues
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["idReadable"].as_str())
        .filter(|id| crate::valid_issue_id(id))
        .collect();
    assert_eq!(
        accepted,
        vec!["ABC-101", "ABC-102", "ABC-103", "ABC-104", "ABC-105"]
    );
    for (id, valid) in [
        ("A1-0", true),
        ("ABC-001", true),
        ("abc-1", false),
        ("ABC-", false),
        ("-1", false),
        ("ABC-1-2", false),
    ] {
        assert_eq!(crate::valid_issue_id(id), valid, "{id}");
    }
}
