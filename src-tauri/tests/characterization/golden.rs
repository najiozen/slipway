use super::support::golden;
use super::{issue, prompts, rules, *};
use std::fmt::Write;

fn report() -> ClaudeReport {
    ClaudeReport {
        status: "done".into(),
        mr: MrSections {
            what: "  Boş katalog açılırken kullanıcıya açıklayıcı hata gösterilir.\n`open_catalog` boş veriyi denetler.  ".into(),
            tests_run: vec![TestRun {
                command: "cd frontend && npx vitest run src/features/catalog".into(),
                result: "Test Files  1 passed (1) · Tests  4 passed (4)".into(),
            }],
            red_evidence: Some("  `empty_catalog` düzeltme kapalıyken düştü; geri açılınca 4 test geçti.  ".into()),
            notes: "  Boş veri davranışı API sözleşmesiyle eşitlendi.  ".into(),
            ..MrSections::default()
        },
        criteria: vec![CriterionCheck {
            criterion: "Boş veri | açıklayıcı hata verir".into(),
            status: "met".into(),
            evidence: "`empty_catalog` testi geçti.\nYetkisiz istek de denetlendi.".into(),
        }],
        ..ClaudeReport::default()
    }
}

fn evidence() -> Vec<EvidenceRun> {
    let step = |name: &str, summary: &str, ok| CheckStep {
        name: name.into(),
        summary: summary.into(),
        ok,
        ..CheckStep::default()
    };
    vec![EvidenceRun {
        round: "local-1".into(),
        at: "2026-11-20T09:05:00Z".into(),
        summary: CheckSummary {
            ok: true,
            finished_at: "2026-11-20T09:04:00Z".into(),
            steps: vec![
                step("compose-up", "healthy", true),
                step("frontend-types", "tsc: 0 errors", true),
                step("frontend-test", "4 passed", true),
                step("backend-unit", "24 passed, 1 skipped in 2.40s", true),
                step("frontend-lint", "0 errors", true),
            ],
            ..CheckSummary::default()
        },
    }]
}

#[test]
fn mr_bug_full_text() {
    golden(
        "mr-bug.txt",
        rules::mr_description(
            &issue("ABC-101", "Bug", "Boş katalog açıldığında hata gösterilir"),
            &report(),
            &evidence(),
            "main",
            87,
            &[],
            &[],
            400,
        ),
    );
}

#[test]
fn mr_feature_without_application_run_full_text() {
    let mut report = report();
    report.mr.what = "Ürün bağlantısı seçilen grupla paylaşılır.".into();
    report.mr.red_evidence = None;
    report.mr.notes.clear();
    report.mr.out_of_scope = vec!["E-posta bildirimi".into(), "Toplu paylaşım".into()];
    report.roadmap_item = Some("  G42  ".into());
    report.criteria.push(CriterionCheck {
        criterion: "Canlı bildirim teslim edilir".into(),
        status: "deferred".into(),
        evidence: "Canlı servis bu kapsamda yok; yerelde sözleşme testi geçti.".into(),
    });
    golden(
        "mr-feature.txt",
        rules::mr_description(
            &issue("ABC-102", "Feature", "Ürün bağlantısı grupla paylaşılır"),
            &report,
            &[],
            "release/demo",
            120,
            &[],
            &[],
            400,
        ),
    );
}

#[test]
fn mr_migration_and_sensitive_fields_full_text() {
    let mut report = report();
    report.mr.what =
        "Paylaşım izinleri kalıcılaştırılır; `sharing_guard` isteme izin bilgisini ekler.".into();
    report.migration_added = true;
    report.prompt_text_touched = true;
    report.new_env_vars = vec!["SHARING_ENABLED".into(), "SHARING_TTL".into()];
    report.mr.notes = "service.py: izin bilgisi geçirilir.\nprompts.py: izin açıklaması eklenir.\nMigration 042; Settings ve .env.example güncellendi.".into();
    report.rule_evidence = Some(RuleEvidence {
        case: Some("sharing_denied".into()),
        before_after: Some("recall@10 0.64 → 0.69".into()),
        exempt: None,
    });
    let mut evidence = evidence();
    evidence[0].summary.failed_tests.push(FailedTest {
        file: "tests/unit/legacy/test_clock.py".into(),
        name: "test_tick".into(),
        classification: "pre-existing".into(),
        related: Some(false),
        ..FailedTest::default()
    });
    golden(
        "mr-migration-sensitive.txt",
        rules::mr_description(
            &issue(
                "ABC-103",
                "Feature",
                "Paylaşım izinleri migration ile saklanır",
            ),
            &report,
            &evidence,
            "main",
            451,
            &[
                "backend/app/modules/payments/service.py".into(),
                "backend/app/modules/payments/prompts.py".into(),
            ],
            &["backend/alembic/versions/042_sharing.py".into()],
            400,
        ),
    );
}

#[test]
fn mr_empty_catalog_full_text() {
    golden(
        "mr-empty-catalog.txt",
        rules::mr_description(
            &issue("ABC-104", "Bug", "Eski kayıt"),
            &ClaudeReport::default(),
            &[],
            "main",
            0,
            &[],
            &[],
            0,
        ),
    );
}

#[test]
fn rules_with_checks_full_text() {
    golden(
        "rules-with-checks.txt",
        prompts::rules_block("ABC-102", "/opt/slipway/checks"),
    );
}

#[test]
fn rules_without_checks_full_text() {
    golden(
        "rules-without-checks.txt",
        prompts::rules_block("ABC-102", ""),
    );
}

#[test]
fn orchestrator_full_text() {
    golden("role-orchestrator.txt", prompts::role_prompt(&crate::profile::ProjectProfile::sample(), "orchestrator"));
}

#[test]
fn implementer_full_text() {
    golden("role-implementer.txt", prompts::role_prompt(&crate::profile::ProjectProfile::sample(), "implementer"));
}

#[test]
fn helper_full_text() {
    golden("role-helper.txt", prompts::role_prompt(&crate::profile::ProjectProfile::sample(), "helper"));
}

#[test]
fn verifier_full_text() {
    golden("role-verifier.txt", prompts::role_prompt(&crate::profile::ProjectProfile::sample(), "verifier"));
}

#[test]
fn coding_configured_full_text() {
    golden(
        "coding-configured.txt",
        prompts::coding(
            &issue("ABC-102", "Feature", "Ürün bağlantısı grupla paylaşılır"),
            "feature/ABC-102-urun-baglantisi-grupla-paylasilir",
            "main",
            "/opt/slipway/checks",
            Some(24),
            Some(42),
            400,
        ),
    );
}

#[test]
fn coding_minimal_full_text() {
    let mut issue = issue("ABC-101", "Bug", "Boş katalog açıldığında hata gösterilir");
    issue.description = " \n\t".into();
    golden(
        "coding-minimal.txt",
        prompts::coding(
            &issue,
            "fix/ABC-101-bos-katalog",
            "release/demo",
            "",
            None,
            None,
            0,
        ),
    );
}

#[test]
fn commit_title_validation_table() {
    let mut cases: Vec<(String, bool, bool)> = vec![
        (
            "feat(catalog): ürün paylaşılır (ABC-102)".into(),
            true,
            true,
        ),
        (
            "fix(payments): boş veri işlenir (ABC-102)".into(),
            true,
            true,
        ),
        (
            "perf(cart): sorgu hızlanır (ABC-102)".into(),
            true,
            true,
        ),
        (
            "refactor(api2): izinler ayrılır (ABC-102)".into(),
            true,
            true,
        ),
        (
            "test(catalog): erişim sınanır (ABC-102)".into(),
            true,
            true,
        ),
        (
            "docs(catalog): sözleşme açıklanır (ABC-102)".into(),
            true,
            true,
        ),
        (
            " feat(catalog): ürün paylaşılır (ABC-102) \n".into(),
            false,
            true,
        ),
        (
            "feat(catalog): ürün paylaşılır (ABC-101)".into(),
            true,
            false,
        ),
        (
            "feat(catalog): ürün paylaşılır (abc-102)".into(),
            false,
            false,
        ),
        ("feat(catalog): ürün paylaşılır".into(), false, false),
        (
            "chore(catalog): paket güncellenir (ABC-102)".into(),
            false,
            false,
        ),
        ("fix(a): hata çözülür (ABC-102)".into(), false, false),
        (
            "fix(Catalog): hata çözülür (ABC-102)".into(),
            false,
            false,
        ),
        (
            "fix(ürün alanı): hata çözülür (ABC-102)".into(),
            false,
            false,
        ),
        ("fix(catalog): ab (ABC-102)".into(), false, false),
        ("fix(catalog): abc (ABC-102)".into(), true, true),
        (
            "fix(catalog): ürün 🛠 düzelir (ABC-102)".into(),
            true,
            false,
        ),
        (
            "fix(catalog): Claude çıktısı korunur (ABC-102)".into(),
            true,
            false,
        ),
        (
            "fix(catalog): ANTHROPIC çıktısı korunur (ABC-102)".into(),
            true,
            false,
        ),
        (
            "fix(catalog): co-authored-by işareti (ABC-102)".into(),
            true,
            false,
        ),
        (
            "fix(catalog): ürün\npaylaşılır (ABC-102)".into(),
            false,
            false,
        ),
    ];
    for len in [120, 130, 131] {
        let prefix = "fix(catalog): ";
        let suffix = " (ABC-102)";
        let title = format!(
            "{prefix}{}{suffix}",
            "ş".repeat(len - prefix.chars().count() - suffix.chars().count())
        );
        assert_eq!(title.chars().count(), len);
        cases.push((title, true, len <= 130));
    }
    for scope_len in [31, 32] {
        cases.push((
            format!("fix({}): hata çözülür (ABC-102)", "a".repeat(scope_len)),
            scope_len == 31,
            scope_len == 31,
        ));
    }
    let mut output = String::from("regex\tvalid\tcharacters\ttitle (JSON escaped)\n");
    for (title, regex, valid) in cases {
        assert_eq!(
            rules::title_regex().is_match(&title),
            regex,
            "regex: {title:?}"
        );
        assert_eq!(
            rules::commit_title_valid(&title, "ABC-102"),
            valid,
            "valid: {title:?}"
        );
        writeln!(
            output,
            "{regex}\t{valid}\t{}\t{}",
            title.chars().count(),
            json!(title)
        )
        .unwrap();
    }
    golden("commit-title-table.txt", output);
}

#[test]
fn fallback_commit_title_table() {
    let cases = [
        ("Bug", "Boş katalog açılır.", "catalog"),
        ("Feature", "  Ürün   bağlantısı paylaşılır.  ", "catalog"),
        ("bug", "Küçük harfli tür", ""),
        ("Task", "Ürün bağlantısı seçilen grupla paylaşılır, yetkisiz erişim engellenir; ayrıntılar ayrıca açıklanır", "cart"),
        ("Feature", "Bu başlık tek bir cümlede yetmiş karakteri aşarak kelime sınırında ve bağlaç bırakmadan kısaltılır", "payments"),
        ("Bug", "", ""),
        ("Feature", "Ş" , ""),
    ];
    let mut output = String::new();
    for (kind, summary, scope) in cases {
        let result = rules::fallback_commit_title(&issue("ABC-102", kind, summary), scope);
        writeln!(
            output,
            "{} => {}",
            json!([kind, summary, scope]),
            json!(result)
        )
        .unwrap();
    }
    golden("fallback-commit-titles.txt", output);
}

#[test]
fn scope_guess_table() {
    let cases: &[&[&str]] = &[
        &[],
        &[
            "backend/app/modules/catalog/service.py",
            "docs/plan/sharing.md",
            "backend/tests/test_share.py",
        ],
        &[
            "frontend/src/features/cart/Share.tsx",
            "frontend/src/App.tsx",
        ],
        &[
            ".gitlab-ci.yml",
            "docker-compose.test.yml",
            "backend/docker/Dockerfile",
        ],
        &["docs/plan/sharing.md", "docs/api.md"],
        &["backend/app/core/settings.py"],
        &["frontend/src/components/Button.tsx"],
        &["tools/check.py"],
        &["README.md"],
        &[
            "backend/app/modules/payments/service.py",
            "backend/app/modules/payments/prompts.py",
            "frontend/src/features/account/index.ts",
        ],
    ];
    let mut output = String::new();
    for paths in cases {
        let paths: Vec<String> = paths.iter().map(|s| s.to_string()).collect();
        writeln!(
            output,
            "{} => {}",
            json!(paths),
            json!(rules::scope_guess(&paths))
        )
        .unwrap();
    }
    golden("scope-guesses.txt", output);
}

#[test]
fn scope_ties_have_no_stable_winner() {
    // HashMap iteration is randomized today. Do not promise a byte-stable tie.
    let paths = vec![
        "backend/app/modules/catalog/a.py".into(),
        "frontend/src/features/account/a.ts".into(),
    ];
    assert!(["catalog", "account"].contains(&rules::scope_guess(&paths).as_str()));
}

#[test]
fn branch_slug_table() {
    let cases = [
        ("ÇĞİÖŞÜ ı ç ğ ö ş ü", "cgi-osu-i-c-g-o-s-u"),
        ("  Ürün / paylaşımı: yeni!  ", "urun-paylasimi-yeni"),
        ("fix___many---separators...42", "fix-many-separators-42"),
        ("📊 123 ABC", "123-abc"),
        ("東京", ""),
        ("---", ""),
        ("", ""),
        (
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaXYZ",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ),
        (
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa XYZ",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ),
    ];
    let mut output = String::new();
    for (input, expected) in cases {
        let actual = crate::slug(input);
        assert_eq!(actual, expected, "{input:?}");
        writeln!(output, "{} => {}", json!(input), json!(actual)).unwrap();
    }
    golden("branch-slugs.txt", output);
}
